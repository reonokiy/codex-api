//! Sign in with ChatGPT: plan usage for Responses and models on api.openai.com.
//! <https://developers.openai.com/siwc/token-sharing-open-source>
use anyhow::{Context, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use codex_http_client::{ClientRouteClass, HttpClientFactory};
use codex_login::default_client::{ClientRedirectPolicy, create_client_for_route};
use http::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::Mutex,
};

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
        let credential: Self = serde_json::from_value(value)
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
        Ok(credential)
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

/// The login stored in `CODEX_HOME/siwc.json`.
pub struct Siwc {
    path: PathBuf,
    refreshing: Arc<Mutex<()>>,
}

impl Siwc {
    pub fn new(codex_home: &Path) -> Self {
        Self {
            path: codex_home.join(FILE),
            refreshing: Default::default(),
        }
    }

    /// `None` when nobody has signed in. An unreadable file is an error.
    pub async fn open(codex_home: &Path) -> anyhow::Result<Option<Self>> {
        let siwc = Self::new(codex_home);
        match tokio::fs::try_exists(&siwc.path).await {
            Ok(false) => Ok(None),
            Ok(true) => {
                siwc.read().await?;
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
    /// has already replaced that token.
    pub async fn access_token(
        &self,
        factory: &HttpClientFactory,
        auth_base_url: &str,
        rejected: Option<&str>,
    ) -> anyhow::Result<String> {
        let guard = self.refreshing.clone().lock_owned().await;
        let mut credential = self.read().await?;
        if !credential.needs_refresh() && rejected != Some(&credential.access_token) {
            return Ok(credential.access_token);
        }
        let (factory, url) = (factory.clone(), token_url(auth_base_url));
        let store = Self::new(self.path.parent().context("siwc.json has no directory")?);
        // The server spends the old refresh token, so a disconnecting client must
        // not cancel us before the replacement is saved.
        tokio::spawn(async move {
            let _guard = guard;
            let tokens = request_tokens(
                &factory,
                &url,
                &[
                    ("grant_type", "refresh_token"),
                    ("client_id", &credential.client_id),
                    ("refresh_token", &credential.refresh_token),
                    ("resource", RESOURCE),
                ],
            )
            .await?;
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

    /// Authorization code flow with PKCE. The browser is sent to 127.0.0.1, so a
    /// remote gateway reads the address it ended on from stdin.
    pub async fn login(
        &self,
        factory: &HttpClientFactory,
        auth_base_url: &str,
    ) -> anyhow::Result<()> {
        // Signing in again reuses the issued client and this host's identifier.
        let previous = self.read().await.ok();
        let client_id = previous.as_ref().map(|v| v.client_id.clone());
        let host_id = previous
            .and_then(|v| v.ext_agent_host_id)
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
        let (sender, mut callbacks) = tokio::sync::mpsc::channel::<String>(1);
        match tokio::net::TcpListener::bind(CALLBACK_ADDRESS).await {
            Ok(listener) => {
                tokio::spawn(receive_callbacks(listener, sender.clone()));
            }
            Err(error) => eprintln!("Cannot listen on {CALLBACK_ADDRESS}: {error}"),
        }
        eprintln!(
            "Open this address to sign in with ChatGPT:\n\n{url}\n\n\
             If the browser runs on another machine it cannot load the final page.\n\
             Paste that page's full address here and press Enter."
        );
        // A plain thread: a pending blocking read must not keep the runtime alive.
        std::thread::spawn(move || {
            for line in std::io::stdin().lines().map_while(Result::ok) {
                if !line.trim().is_empty() && sender.blocking_send(line).is_err() {
                    break;
                }
            }
        });
        let (code, client_id) = loop {
            let callback = callbacks
                .recv()
                .await
                .context("sign-in ended without a callback address")?;
            match parse_callback(callback.trim(), &state, client_id.as_deref()) {
                Ok(result) => break result,
                Err(error) => eprintln!("{error}"),
            }
        };
        let tokens = request_tokens(
            factory,
            &token_url(auth_base_url),
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", &code),
                ("code_verifier", &verifier),
                ("redirect_uri", REDIRECT_URI),
                ("resource", RESOURCE),
            ],
        )
        .await?;
        ensure!(
            tokens.scope.split(' ').any(|v| v == DIRECT_USE_SCOPE),
            "ChatGPT plan usage was not granted ({DIRECT_USE_SCOPE} is missing)"
        );
        self.save(&Credential {
            client_id,
            ext_agent_host_id: Some(host_id),
            access_token: tokens.access_token,
            refresh_token: tokens
                .refresh_token
                .context("the token response has no refresh_token")?,
        })
        .await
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
    #[serde(default)]
    scope: String,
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
        bail!("token request failed with HTTP {status}: {body}");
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

async fn receive_callbacks(
    listener: tokio::net::TcpListener,
    sender: tokio::sync::mpsc::Sender<String>,
) {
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
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nReturn to the terminal to see the result.\n")
                .await;
            let _ = sender
                .send(format!("http://{CALLBACK_ADDRESS}{target}"))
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
}
