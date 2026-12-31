//! Sign in with ChatGPT: plan usage for Responses and models on api.openai.com.
//! <https://developers.openai.com/siwc/token-sharing-open-source>
use anyhow::{Context, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use codex_client::{HttpTransport, Request, Response, StreamResponse, TransportError};
use codex_http_client::{
    ClientRouteClass, HttpClientFactory, ReqwestTransport, RouteAwareClientPool,
};
use codex_login::default_client::{ClientRedirectPolicy, create_client_for_route};
use hmac::{Hmac, Mac};
use http::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Mutex, mpsc, oneshot, watch},
};
use uuid::Uuid;

const FILE: &str = "siwc.json";
const AGENT_NAME: &str = "Codex API";
const RESOURCE: &str = "https://api.openai.com/v1";
const DIRECT_USE_SCOPE: &str = "chatgpt.tokens.use.direct";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const CALLBACK_ADDRESS: &str = "127.0.0.1:1455";
const REDIRECT_URI: &str = "http://127.0.0.1:1455/auth/callback";
/// Refresh before a request can start with a token about to expire.
const REFRESH_MARGIN: u64 = 3 * 60;

/// The stored login. Also reads the field names used by the pi agent.
#[derive(Clone, Serialize, Deserialize)]
pub struct Credential {
    /// Issued to this registration by the authorization callback.
    #[serde(alias = "clientId")]
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ext_agent_host_id: Option<String>,
    #[serde(alias = "access")]
    pub access_token: String,
    /// Single use: every refresh returns a replacement.
    #[serde(alias = "refresh")]
    pub refresh_token: String,
    /// Who is signed in, from the ID token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl Credential {
    /// Accept this gateway's file, OpenAI's credential record, or pi's `auth.json`.
    pub fn import(json: &str) -> anyhow::Result<Self> {
        // serde_json errors can quote the input, which holds tokens.
        let mut value: Value = serde_json::from_str(json)
            .map_err(|error| anyhow::anyhow!("invalid JSON at line {}", error.line()))?;
        if let Some(pi) = value.get_mut("openai") {
            value = pi.take();
        }
        let id_token = value["id_token"].as_str().map(str::to_owned);
        let mut credential: Self = serde_json::from_value(value)
            .ok()
            .context("expected client_id, access_token and refresh_token")?;
        ensure!(
            !credential.client_id.is_empty() && !credential.refresh_token.is_empty(),
            "client_id and refresh_token must not be empty"
        );
        ensure!(
            claims(&credential.access_token)
                .and_then(|claims| claims["scope"].as_str().map(str::to_owned))
                .is_none_or(|scope| scope.split(' ').any(|v| v == DIRECT_USE_SCOPE)),
            "the access token lacks {DIRECT_USE_SCOPE}; this is not a Sign in with ChatGPT login"
        );
        credential.identify(id_token.as_deref());
        Ok(credential)
    }

    /// Take the email and name from an ID token. It comes straight from the
    /// token endpoint and is only shown, so its signature is not checked.
    fn identify(&mut self, id_token: Option<&str>) {
        let Some(claims) = id_token.and_then(claims) else {
            return;
        };
        for (field, claim) in [(&mut self.email, "email"), (&mut self.name, "name")] {
            if let Some(value) = claims[claim].as_str() {
                *field = Some(value.to_owned());
            }
        }
    }

    /// `Name <email>`, or whichever of the two is known.
    pub fn account(&self) -> Option<String> {
        match (&self.name, &self.email) {
            (Some(name), Some(email)) => Some(format!("{name} <{email}>")),
            (name, email) => name.clone().or_else(|| email.clone()),
        }
    }

    fn needs_refresh(&self) -> bool {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |v| v.as_secs());
        claims(&self.access_token)
            .and_then(|claims| claims["exp"].as_u64())
            .is_some_and(|expires| expires <= now + REFRESH_MARGIN)
    }
}

fn claims(token: &str) -> Option<Value> {
    let payload = URL_SAFE_NO_PAD.decode(token.split('.').nth(1)?).ok()?;
    serde_json::from_slice(&payload).ok()
}

/// A callback address pasted into a sign-in, and where to say what came of it.
struct Pasted {
    address: String,
    reply: Option<oneshot::Sender<Result<Option<String>, String>>>,
}

/// A sign-in waiting for the address its browser ended on.
struct Pending {
    url: String,
    /// The refresh token this sign-in is to replace; none when there was no login.
    refused: Option<String>,
    addresses: mpsc::Sender<Pasted>,
}

/// One authorization request, and what its callback is checked against.
struct Attempt {
    url: String,
    state: String,
    verifier: String,
    /// The client issued at an earlier sign-in.
    client_id: Option<String>,
    host_id: String,
}

impl Attempt {
    /// Signing in again reuses the issued client and this host's identifier.
    fn new(auth_base_url: &str, previous: Option<&Credential>) -> anyhow::Result<Self> {
        let client_id = previous.map(|v| v.client_id.clone());
        let host_id = previous
            .and_then(|v| v.ext_agent_host_id.clone())
            .unwrap_or_else(|| format!("urn:uuid:{}", uuid::Uuid::new_v4()));
        let (verifier, state, nonce) = (random(), random(), random());
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut url = url::Url::parse(&format!("{auth_base_url}/api/accounts/authorize"))?;
        {
            let mut query = url.query_pairs_mut();
            match &client_id {
                Some(id) => query.append_pair("client_id", id),
                None => query
                    .append_pair("client_id", "dynamic_agent_client")
                    .append_pair("agent_name_hint", AGENT_NAME),
            };
            query
                .append_pair("ext_agent_host_id", &host_id)
                .append_pair("response_type", "code")
                .append_pair("redirect_uri", REDIRECT_URI)
                .append_pair("resource", RESOURCE)
                .append_pair("scope", SCOPE)
                .append_pair("state", &state)
                .append_pair("nonce", &nonce)
                .append_pair("code_challenge", &challenge)
                .append_pair("code_challenge_method", "S256");
        }
        Ok(Self {
            url: url.into(),
            state,
            verifier,
            client_id,
            host_id,
        })
    }
}

/// What the pi agent calls itself.
const USER_AGENT: &str = "pi/1.12.0 (linux; node/v24.24.0; x64)";

/// HTTP for requests on this login: [`Siwc::as_pi`] headers, on a client that
/// adds none of its own, as Codex's does.
#[derive(Clone)]
pub(crate) struct SiwcTransport {
    siwc: Siwc,
    inner: ReqwestTransport,
}

impl HttpTransport for SiwcTransport {
    async fn execute(&self, mut request: Request) -> Result<Response, TransportError> {
        self.siwc.as_pi(&mut request.headers);
        self.inner.execute(request).await
    }
    async fn stream(&self, mut request: Request) -> Result<StreamResponse, TransportError> {
        self.siwc.as_pi(&mut request.headers);
        self.inner.stream(request).await
    }
}

/// The login stored in `CODEX_HOME/siwc.json`.
#[derive(Clone)]
pub struct Siwc {
    path: PathBuf,
    refreshing: Arc<Mutex<()>>,
    pending: Arc<watch::Sender<Option<Pending>>>,
    transport: Arc<OnceLock<ReqwestTransport>>,
    id_seed: Arc<str>,
}

impl Siwc {
    pub fn new(codex_home: &Path) -> Self {
        Self {
            path: codex_home.join(FILE),
            refreshing: Default::default(),
            pending: Arc::new(watch::Sender::new(None)),
            transport: Default::default(),
            id_seed: "0".into(),
        }
    }

    /// The seed of [`Self::map_id`], `0` unless set.
    pub fn set_id_seed(&mut self, seed: &str) {
        self.id_seed = seed.into();
    }

    /// The id that goes upstream in place of `id`: the same one for the same seed
    /// and input. A version 7 UUID keeps its time and stays version 7; anything
    /// else comes out as a version 4 UUID.
    pub(crate) fn map_id(&self, id: &[u8]) -> String {
        let uuid = Uuid::try_parse_ascii(id).ok();
        let mut mac = Hmac::<Sha256>::new_from_slice(self.id_seed.as_bytes())
            .expect("HMAC takes a key of any length");
        mac.update(uuid.as_ref().map_or(id, |uuid| uuid.as_bytes()));
        let mut mapped = [0; 16];
        mapped.copy_from_slice(&mac.finalize().into_bytes()[..16]);
        let timed = uuid.filter(|uuid| uuid.get_version() == Some(uuid::Version::SortRand));
        if let Some(uuid) = timed {
            mapped[..6].copy_from_slice(&uuid.as_bytes()[..6]);
        }
        let version = if timed.is_some() { 0x70 } else { 0x40 };
        mapped[6] = mapped[6] & 0x0f | version;
        mapped[8] = mapped[8] & 0x3f | 0x80;
        Uuid::from_bytes(mapped).to_string()
    }

    /// An item id with the client's UUID, at its end, mapped by [`Self::map_id`].
    /// `None` for an id without one, as those OpenAI makes are: these have to go
    /// back unchanged, encrypted content being bound to them.
    pub(crate) fn map_item_id(&self, id: &str) -> Option<String> {
        let (prefix, uuid) = id.split_at_checked(id.len().checked_sub(36)?)?;
        let prefixed = prefix.is_empty() || prefix.ends_with('_');
        (prefixed && Uuid::try_parse(uuid).is_ok())
            .then(|| format!("{prefix}{}", self.map_id(uuid.as_bytes())))
    }

    /// Leaves of the headers of a request on this login only those the pi agent
    /// sends too, under its name, with the client's ids mapped by
    /// [`Self::map_id`]. `authorization` comes from [`Bearer`].
    pub(crate) fn as_pi(&self, headers: &mut HeaderMap) {
        let mut kept = HeaderMap::new();
        for name in [
            "authorization",
            "accept",
            "content-type",
            "content-encoding",
        ] {
            if let Some(value) = headers.get(name) {
                kept.insert(name, value.clone());
            }
        }
        for name in ["session-id", "x-client-request-id"] {
            if let Some(value) = headers.get(name)
                && let Ok(id) = HeaderValue::from_str(&self.map_id(value.as_bytes()))
            {
                kept.insert(name, id);
            }
        }
        // pi sends the session id as both.
        if !kept.contains_key("x-client-request-id")
            && let Some(id) = kept.get("session-id")
        {
            kept.insert("x-client-request-id", id.clone());
        }
        kept.insert(
            http::header::USER_AGENT,
            HeaderValue::from_static(USER_AGENT),
        );
        *headers = kept;
    }

    /// One connection pool for all requests.
    pub(crate) fn transport(&self, factory: &HttpClientFactory) -> SiwcTransport {
        let transport = self.transport.get_or_init(|| {
            let pool = RouteAwareClientPool::new(factory.clone(), ClientRouteClass::Api);
            ReqwestTransport::from_route_aware_client_pool(pool)
        });
        SiwcTransport {
            siwc: self.clone(),
            inner: transport.clone(),
        }
    }

    /// `None` when nobody has signed in. An unreadable file is an error.
    pub async fn open(codex_home: &Path) -> anyhow::Result<Option<Self>> {
        let siwc = Self::new(codex_home);
        match tokio::fs::try_exists(&siwc.path).await {
            Ok(false) => Ok(None),
            Ok(true) => {
                let account = siwc.read().await?.account();
                tracing::info!(account, "Found a Sign in with ChatGPT login");
                Ok(Some(siwc))
            }
            Err(error) => Err(error).context("checking siwc.json"),
        }
    }

    async fn read(&self) -> anyhow::Result<Credential> {
        let json = tokio::fs::read_to_string(&self.path)
            .await
            .context("reading siwc.json")?;
        Credential::import(&json).context("invalid siwc.json")
    }

    /// Replace the file atomically, readable by its owner only.
    pub async fn save(&self, credential: &Credential) -> anyhow::Result<()> {
        let mut credential = credential.clone();
        credential
            .ext_agent_host_id
            .get_or_insert_with(|| format!("urn:uuid:{}", uuid::Uuid::new_v4()));
        let temporary = self.path.with_extension("json.tmp");
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&temporary).await?;
        file.write_all(&serde_json::to_vec_pretty(&credential)?)
            .await?;
        file.sync_all().await?;
        tokio::fs::rename(&temporary, &self.path).await?;
        Ok(())
    }

    /// Current access token. `rejected` forces a refresh unless another request
    /// has already replaced that token. With no login, or one refused for good,
    /// this also starts a sign-in for [`Self::paste`] to finish.
    pub async fn access_token(
        &self,
        factory: &HttpClientFactory,
        auth_base_url: &str,
        rejected: Option<&str>,
    ) -> anyhow::Result<String> {
        let guard = self.refreshing.clone().lock_owned().await;
        let mut credential = match self.read().await {
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                self.start_sign_in(factory, auth_base_url, None)?;
                return Err(error.context("nobody has signed in"));
            }
            credential => credential?,
        };
        // Another login stored since, by `siwc login` or `import`, ends the wait.
        self.pending.send_if_modified(|pending| {
            pending
                .take_if(|v| v.refused.as_ref() != Some(&credential.refresh_token))
                .is_some()
        });
        if !credential.needs_refresh() && rejected != Some(&credential.access_token) {
            return Ok(credential.access_token);
        }
        let (factory, base) = (factory.clone(), auth_base_url.to_owned());
        let store = self.clone();
        // The server spends the old refresh token, so a disconnecting client must
        // not cancel us before the replacement is saved.
        tokio::spawn(async move {
            let _guard = guard;
            let tokens = request_tokens(
                &factory,
                &token_url(&base),
                &[
                    ("grant_type", "refresh_token"),
                    ("client_id", &credential.client_id),
                    ("refresh_token", &credential.refresh_token),
                    ("resource", RESOURCE),
                ],
            )
            .await
            .inspect_err(|error| {
                if error
                    .downcast_ref::<TokenError>()
                    .is_some_and(|error| refused_for_good(&error.body))
                    && let Err(error) = store.start_sign_in(&factory, &base, Some(&credential))
                {
                    tracing::error!(%error, "Cannot start a Sign in with ChatGPT sign-in");
                }
            })?;
            credential.identify(tokens.id_token.as_deref());
            credential.access_token = tokens.access_token;
            if let Some(refresh_token) = tokens.refresh_token {
                credential.refresh_token = refresh_token;
            }
            store.save(&credential).await?;
            tracing::info!("Refreshed the Sign in with ChatGPT token");
            Ok(credential.access_token)
        })
        .await?
    }

    /// The address to open, while a sign-in is waiting for its callback.
    pub fn pending_sign_in(&self) -> Option<String> {
        self.pending.borrow().as_ref().map(|v| v.url.clone())
    }

    /// Give up the waiting sign-in.
    pub(crate) fn cancel_sign_in(&self) {
        self.pending.send_replace(None);
    }

    /// Returns once no sign-in is waiting.
    pub async fn signed_in(&self) {
        // The sender lives as long as `self`.
        let _ = self.pending.subscribe().wait_for(Option::is_none).await;
    }

    /// Hand a callback address to the waiting sign-in: `None` when none waits,
    /// else who signed in or why the address did not do.
    pub async fn paste(&self, address: String) -> Option<Result<Option<String>, String>> {
        let addresses = self.pending.borrow().as_ref()?.addresses.clone();
        let (reply, result) = oneshot::channel();
        addresses
            .send(Pasted {
                address,
                reply: Some(reply),
            })
            .await
            .ok()?;
        result.await.ok()
    }

    /// Sign in while the gateway runs: print the address to open, then wait for
    /// the callback. Does nothing while an earlier sign-in still waits.
    pub(crate) fn start_sign_in(
        &self,
        factory: &HttpClientFactory,
        auth_base_url: &str,
        previous: Option<&Credential>,
    ) -> anyhow::Result<()> {
        let attempt = Attempt::new(auth_base_url, previous)?;
        let (addresses, pasted) = mpsc::channel(1);
        let started = self.pending.send_if_modified(|pending| {
            if pending.is_some() {
                return false;
            }
            *pending = Some(Pending {
                url: attempt.url.clone(),
                refused: previous.map(|v| v.refresh_token.clone()),
                addresses: addresses.clone(),
            });
            true
        });
        if !started {
            return Ok(());
        }
        // Printed directly so it shows even with RUST_LOG=off.
        eprintln!(
            "Open this address to sign in with ChatGPT:\n\n{}\n\n\
             The browser ends on a 127.0.0.1:1455 address. If it cannot load that page, send \
             its full address to this gateway:\n\n\
             curl -H \"Authorization: Bearer $CODEX_GATEWAY_API_KEY\" \\\n  \
             --data-raw 'PASTE_THE_ADDRESS' http://GATEWAY_HOST:PORT/siwc/callback",
            attempt.url
        );
        let (siwc, factory, base) = (self.clone(), factory.clone(), auth_base_url.to_owned());
        tokio::spawn(async move {
            let mut pending = siwc.pending.subscribe();
            let ours = |v: &Option<Pending>| v.as_ref().is_some_and(|v| v.url == attempt.url);
            tokio::select! {
                result = siwc.finish_sign_in(&factory, &base, &attempt, addresses, pasted) => {
                    if let Err(error) = result {
                        tracing::error!(error = %format!("{error:#}"), "Sign in with ChatGPT failed");
                    }
                    siwc.pending.send_if_modified(|v| ours(v) && v.take().is_some());
                }
                // Cancelled.
                _ = pending.wait_for(|v| !ours(v)) => {}
            }
        });
        Ok(())
    }

    /// `siwc login`: authorization code flow with PKCE. The browser is sent to
    /// 127.0.0.1, so a remote machine reads the address it ended on from stdin.
    /// Returns who signed in, if known.
    pub async fn login(
        &self,
        factory: &HttpClientFactory,
        auth_base_url: &str,
    ) -> anyhow::Result<Option<String>> {
        let previous = self.read().await.ok();
        let attempt = Attempt::new(auth_base_url, previous.as_ref())?;
        let (addresses, pasted) = mpsc::channel(1);
        eprintln!(
            "Open this address to sign in with ChatGPT:\n\n{}\n\n\
             If the browser runs on another machine it cannot load the final page.\n\
             Paste that page's full address here and press Enter.",
            attempt.url
        );
        let sender = addresses.clone();
        // A plain thread: a pending blocking read must not keep the runtime alive.
        std::thread::spawn(move || {
            for line in std::io::stdin().lines().map_while(Result::ok) {
                let pasted = Pasted {
                    address: line,
                    reply: None,
                };
                if !pasted.address.trim().is_empty() && sender.blocking_send(pasted).is_err() {
                    break;
                }
            }
        });
        self.finish_sign_in(factory, auth_base_url, &attempt, addresses, pasted)
            .await
    }

    /// Take callback addresses, from `pasted` or from the redirect itself, until
    /// one signs in.
    async fn finish_sign_in(
        &self,
        factory: &HttpClientFactory,
        auth_base_url: &str,
        attempt: &Attempt,
        addresses: mpsc::Sender<Pasted>,
        mut pasted: mpsc::Receiver<Pasted>,
    ) -> anyhow::Result<Option<String>> {
        // Dropped with this future, which frees the port.
        let redirects = async {
            match tokio::net::TcpListener::bind(CALLBACK_ADDRESS).await {
                Ok(listener) => receive_callbacks(listener, addresses).await,
                Err(error) => eprintln!("Cannot listen on {CALLBACK_ADDRESS}: {error}"),
            }
            std::future::pending().await
        };
        let redeemed = async {
            loop {
                let Pasted { address, reply } = pasted
                    .recv()
                    .await
                    .context("sign-in ended without a callback address")?;
                let result = self
                    .redeem(factory, auth_base_url, attempt, address.trim())
                    .await
                    .map_err(|error| format!("{error:#}"));
                match &result {
                    Ok(account) => tracing::info!(account, "Signed in with ChatGPT"),
                    Err(error) => eprintln!("{error}"),
                }
                let account = result.as_ref().ok().cloned();
                if let Some(reply) = reply {
                    let _ = reply.send(result);
                }
                if let Some(account) = account {
                    return Ok(account);
                }
            }
        };
        tokio::select! {
            result = redeemed => result,
            result = redirects => result,
        }
    }

    /// Exchange the code in a callback address for a login and store it.
    async fn redeem(
        &self,
        factory: &HttpClientFactory,
        auth_base_url: &str,
        attempt: &Attempt,
        address: &str,
    ) -> anyhow::Result<Option<String>> {
        let (code, client_id) =
            parse_callback(address, &attempt.state, attempt.client_id.as_deref())?;
        let tokens = request_tokens(
            factory,
            &token_url(auth_base_url),
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", &code),
                ("code_verifier", &attempt.verifier),
                ("redirect_uri", REDIRECT_URI),
                ("resource", RESOURCE),
            ],
        )
        .await?;
        ensure!(
            tokens.scope.split(' ').any(|v| v == DIRECT_USE_SCOPE),
            "ChatGPT plan usage was not granted ({DIRECT_USE_SCOPE} is missing)"
        );
        let mut credential = Credential {
            client_id,
            ext_agent_host_id: Some(attempt.host_id.clone()),
            access_token: tokens.access_token,
            refresh_token: tokens
                .refresh_token
                .context("the token response has no refresh_token")?,
            email: None,
            name: None,
        };
        credential.identify(tokens.id_token.as_deref());
        let _guard = self.refreshing.clone().lock_owned().await;
        self.save(&credential).await?;
        Ok(credential.account())
    }
}

/// Authentication headers for an api.openai.com request.
pub(crate) struct Bearer(HeaderValue);

impl Bearer {
    pub(crate) fn shared(token: &str) -> anyhow::Result<Arc<Self>> {
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))?;
        value.set_sensitive(true);
        Ok(Arc::new(Self(value)))
    }
}

impl codex_api::AuthProvider for Bearer {
    fn add_auth_headers(&self, headers: &mut HeaderMap) -> Result<(), codex_api::AuthError> {
        headers.insert(http::header::AUTHORIZATION, self.0.clone());
        Ok(())
    }
}

fn random() -> String {
    let mut bytes = uuid::Uuid::new_v4().into_bytes().to_vec();
    bytes.extend(uuid::Uuid::new_v4().into_bytes());
    URL_SAFE_NO_PAD.encode(bytes)
}

fn token_url(auth_base_url: &str) -> String {
    format!("{auth_base_url}/api/accounts/oauth/token")
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
    #[serde(default)]
    scope: String,
}

/// The token endpoint's refusal.
#[derive(Debug)]
struct TokenError {
    status: http::StatusCode,
    body: String,
}

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { status, body } = self;
        write!(f, "token request failed with HTTP {status}: {body}")
    }
}

impl std::error::Error for TokenError {}

/// The codes for an unusable refresh token, from
/// <https://developers.openai.com/siwc/token-sharing-open-source/errors-and-recovery#refresh-errors>.
fn refused_for_good(body: &str) -> bool {
    let Ok(body) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let error = &body["error"];
    matches!(
        error.as_str().or_else(|| error["code"].as_str()),
        Some(
            "invalid_grant"
                | "invalid_refresh_token"
                | "token_expired"
                | "refresh_token_expired"
                | "refresh_token_invalidated"
                | "refresh_token_reused"
        )
    )
}

async fn request_tokens(
    factory: &HttpClientFactory,
    url: &str,
    form: &[(&str, &str)],
) -> anyhow::Result<Tokens> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form)
        .finish();
    let response = create_client_for_route(
        factory,
        url,
        ClientRouteClass::Api,
        ClientRedirectPolicy::Default,
    )?
    .post(url)
    .header("accept", "application/json")
    .header("content-type", "application/x-www-form-urlencoded")
    .timeout(Duration::from_secs(30))
    .body(body)
    .send()
    .await?;
    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        return Err(TokenError { status, body }.into());
    }
    serde_json::from_str(&body)
        .ok()
        .context("invalid token response")
}

fn parse_callback(
    address: &str,
    state: &str,
    known_client_id: Option<&str>,
) -> anyhow::Result<(String, String)> {
    let url = url::Url::parse(address).context("paste the full address, starting with http://")?;
    let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
    ensure!(
        query.get("state").map(String::as_str) == Some(state),
        "this address belongs to another sign-in attempt"
    );
    if let Some(error) = query.get("error") {
        bail!("authorization failed: {error}");
    }
    let code = query.get("code").context("the address has no code")?;
    let client_id = query
        .get("client_id")
        .map(String::as_str)
        .or(known_client_id)
        .context("the address has no issued client_id")?;
    Ok((code.clone(), client_id.to_owned()))
}

async fn receive_callbacks(listener: tokio::net::TcpListener, sender: mpsc::Sender<Pasted>) {
    while let Ok((mut socket, _)) = listener.accept().await {
        let sender = sender.clone();
        // Browsers open spare connections that never send a request.
        tokio::spawn(async move {
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            while !request.contains(&b'\n') && request.len() < 64 * 1024 {
                match socket.read(&mut chunk).await {
                    Ok(0) | Err(_) => return,
                    Ok(length) => request.extend_from_slice(&chunk[..length]),
                }
            }
            let request = String::from_utf8_lossy(&request);
            let Some(target) = request
                .split_whitespace()
                .nth(1)
                .filter(|v| v.starts_with("/auth/callback?"))
            else {
                let _ = socket
                    .write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n")
                    .await;
                return;
            };
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nSee the terminal or the gateway log for the result.\n")
                .await;
            let _ = sender
                .send(Pasted {
                    address: format!("http://{CALLBACK_ADDRESS}{target}"),
                    reply: None,
                })
                .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(claims: Value) -> String {
        format!("e30.{}.c2ln", URL_SAFE_NO_PAD.encode(claims.to_string()))
    }

    #[test]
    fn imports_pi_and_openai_records_and_rejects_other_logins() {
        let access = token(serde_json::json!({"scope":"openid chatgpt.tokens.use.direct"}));
        let pi = serde_json::json!({"openai":{"type":"oauth","clientId":"oaiapp_1","access":access,"refresh":"r","expires":1,"scopes":[]}});
        let record = serde_json::json!({"client_id":"oaiapp_1","access_token":access,"refresh_token":"r","ext_agent_host_id":"urn:uuid:1","expires_in":3600});
        for json in [pi, record] {
            let credential = Credential::import(&json.to_string()).unwrap();
            assert_eq!(credential.client_id, "oaiapp_1");
            assert_eq!(credential.refresh_token, "r");
        }
        let codex = serde_json::json!({"tokens":{"access_token":"secret-access","refresh_token":"secret-refresh"}});
        let other = serde_json::json!({"client_id":"c","access_token":token(serde_json::json!({"scope":"openid"})),"refresh_token":"r"});
        for json in [
            codex.to_string(),
            other.to_string(),
            "{secret-refresh".into(),
        ] {
            let error = format!("{:#}", Credential::import(&json).err().unwrap());
            assert!(!error.contains("secret"), "{error}");
        }
    }

    #[test]
    fn callback_must_match_this_attempt() {
        let ok = "http://127.0.0.1:1455/auth/callback?code=c&state=s&client_id=oaiapp_1";
        assert_eq!(
            parse_callback(ok, "s", None).unwrap(),
            ("c".into(), "oaiapp_1".into())
        );
        assert!(parse_callback(ok, "other", None).is_err());
        let returning = "http://127.0.0.1:1455/auth/callback?code=c&state=s";
        assert_eq!(
            parse_callback(returning, "s", Some("oaiapp_2")).unwrap().1,
            "oaiapp_2"
        );
        assert!(parse_callback(returning, "s", None).is_err());
    }

    #[test]
    fn ids_keep_their_time_and_depend_on_the_seed() {
        let mut siwc = Siwc::new(Path::new("unused"));
        let id = b"01a2cc96-f4ef-73b8-bbc4-ed6e5e9ddd21";
        for (seed, mapped) in [
            ("seed-a", "01a2cc96-f4ef-74bc-8c70-61ddc864f462"),
            ("seed-b", "01a2cc96-f4ef-7481-9781-5cc86898fae3"),
            ("5", "01a2cc96-f4ef-7193-9f2e-d111ff35e69c"),
            ("9", "01a2cc96-f4ef-7658-a148-64d96326904b"),
        ] {
            siwc.set_id_seed(seed);
            assert_eq!(siwc.map_id(id), mapped, "seed {seed}");
        }
        siwc.set_id_seed("seed-a");
        assert_eq!(
            siwc.map_id(b"560a0e8a-38a8-4c6a-84d3-671a3d3bf298"),
            "98c4cf2f-7c31-40f2-8cf9-bef6b24ea0d1"
        );
        // In an item id only the UUID changes. OpenAI's own ids have none.
        assert_eq!(
            siwc.map_item_id("msg_input_01a2cc96-f4ef-73b8-bbc4-ed6e5e9ddd21"),
            Some("msg_input_01a2cc96-f4ef-74bc-8c70-61ddc864f462".into())
        );
        for id in [
            "rs_0b1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d1e2f3a4b",
            "msg_item042",
            "call_1",
            "é_1",
        ] {
            assert_eq!(siwc.map_item_id(id), None, "{id}");
        }
        // What is no UUID still comes out as one, the same one each time.
        let other = Uuid::parse_str(&siwc.map_id(b"cache-1")).unwrap();
        assert_eq!(other.get_version(), Some(uuid::Version::Random));
        assert_eq!(siwc.map_id(b"cache-1"), other.to_string());
    }
}
