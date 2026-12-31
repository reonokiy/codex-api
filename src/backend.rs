use crate::{
    agent_messages::{make_plain, may_be_encrypted, restore},
    error::GatewayError,
    siwc::{Bearer, Siwc},
    transport::{TapTransport, WireEvent},
};
use codex_api::{
    ApiError, Compression, ReqwestTransport, ResponsesApiRequest, ResponsesClient, ResponsesOptions,
};
use codex_client::HttpTransport;
use codex_http_client::{ClientRouteClass, HttpClientFactory};
use codex_login::{
    AuthManager,
    default_client::{
        ClientRedirectPolicy, create_client_for_route, create_transport_for_routes_async,
    },
};
use codex_model_provider::SharedModelProvider;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::protocol::SessionSource;
use futures::StreamExt;
use serde_json::{Value, json};
use std::sync::{Arc, OnceLock};
use tokio::sync::{OnceCell, mpsc, oneshot};

pub struct Backend {
    pub provider: SharedModelProvider,
    pub auth: Arc<AuthManager>,
    pub factory: HttpClientFactory,
    pub api_transport: OnceCell<ReqwestTransport>,
    pub chatgpt_base_url: String,
    pub platform_base_url: String,
    pub auth_base_url: String,
    pub subscription_only: bool,
    pub compression: bool,
    pub agent_identity_policy: codex_login::AgentIdentityAuthPolicy,
    /// When signed in, Responses and the model catalog use this login on
    /// `platform_base_url`; every other endpoint keeps the Codex login.
    pub siwc: Option<Siwc>,
}

type Adapted = Option<(ResponsesApiRequest, String)>;
type Native = Option<(Box<serde_json::value::RawValue>, http::HeaderMap)>;

pub struct RunningResponse {
    events: mpsc::Receiver<WireEvent>,
    /// Read from `events` to see how the stream begins, not yet handed out.
    held: std::collections::VecDeque<WireEvent>,
    /// The agent tools went upstream under another name.
    renamed: bool,
    pub finished: oneshot::Receiver<Result<(), String>>,
    pub headers: http::HeaderMap,
    observer: tokio::task::JoinHandle<()>,
}
impl RunningResponse {
    pub async fn next_event(&mut self) -> Option<WireEvent> {
        let mut event = match self.held.pop_front() {
            Some(event) => event,
            None => self.events.recv().await?,
        };
        if self.renamed && restore(&mut event.value) {
            let kind = event.value["type"].as_str().unwrap_or("message");
            event.bytes = format!("event: {kind}\ndata: {}\n\n", event.value).into();
        }
        Some(event)
    }

    /// Sign in with ChatGPT reports a spent allowance inside a 200 stream, after
    /// the opening events. Answer 429 like the Codex login does, so that a caller
    /// with several accounts can send the request to another one.
    async fn refuse_spent_allowance(mut self) -> Result<Self, GatewayError> {
        while let Some(event) = self.events.recv().await {
            let value = &event.value;
            let error = [&value["error"], &value["response"]["error"]]
                .into_iter()
                .find(|error| error["code"] == "subscription_sharing_usage_limit_exceeded");
            if let Some(error) = error {
                let body = serde_json::json!({ "error": error }).to_string();
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                return Err(GatewayError {
                    status: http::StatusCode::TOO_MANY_REQUESTS,
                    code: "upstream_error",
                    message: "Sign in with ChatGPT usage limit reached".into(),
                    upstream_response: Some((headers, body.into())),
                });
            }
            let opening = matches!(
                value["type"].as_str(),
                Some("response.created" | "response.in_progress" | "response.metadata")
            );
            self.held.push_back(event);
            if !opening {
                break;
            }
        }
        Ok(self)
    }
}
impl Drop for RunningResponse {
    fn drop(&mut self) {
        self.observer.abort();
    }
}

impl Backend {
    async fn api_transport(&self) -> Result<&ReqwestTransport, GatewayError> {
        self.api_transport
            .get_or_try_init(|| {
                create_transport_for_routes_async(
                    self.factory.clone(),
                    ClientRouteClass::Api,
                    ClientRedirectPolicy::Default,
                )
            })
            .await
            .map_err(GatewayError::internal)
    }

    /// Where requests on Sign in with ChatGPT go.
    fn platform_provider(&self) -> Result<codex_api::Provider, GatewayError> {
        let mut provider =
            ModelProviderInfo::create_openai_provider(Some(self.platform_base_url.clone()))
                .to_api_provider(None)
                .map_err(GatewayError::internal)?;
        // Codex's `version`, and an organization and project from the environment.
        provider.headers.clear();
        Ok(provider)
    }

    /// The Sign in with ChatGPT login to send this Responses body on. A request it
    /// refuses goes to the Codex login instead.
    async fn siwc_for(&self, body: Option<&str>) -> Result<Option<&Siwc>, GatewayError> {
        if self.siwc.is_some()
            && let Some(refused) = body.and_then(refused_by_siwc)
        {
            self.require_codex_login_for(refused).await?;
            return Ok(None);
        }
        Ok(self.siwc.as_ref())
    }

    async fn require_codex_login_for(&self, refused: &str) -> Result<(), GatewayError> {
        match self.provider.auth().await {
            Some(_) => {
                tracing::info!(refused, "Sending a request on the Codex login");
                Ok(())
            }
            None => Err(GatewayError::no_codex_login(refused)),
        }
    }

    /// The token and its header, refreshed first if expiring or `rejected`.
    async fn siwc_auth(
        &self,
        siwc: &Siwc,
        rejected: Option<&str>,
    ) -> Result<(String, Arc<Bearer>), GatewayError> {
        let token = siwc
            .access_token(&self.factory, &self.auth_base_url, rejected)
            .await
            .map_err(|error| {
                tracing::error!(error = %format!("{error:#}"), "Sign in with ChatGPT failed");
                GatewayError {
                    upstream_response: None,
                    status: http::StatusCode::UNAUTHORIZED,
                    code: "authentication_error",
                    message: "Sign in with ChatGPT is unavailable; see the gateway log".into(),
                }
            })?;
        let bearer = Bearer::shared(&token).map_err(GatewayError::internal)?;
        Ok((token, bearer))
    }

    pub async fn start(
        &self,
        request: ResponsesApiRequest,
        session_id: String,
    ) -> Result<RunningResponse, GatewayError> {
        self.start_inner(Some((request, session_id)), None).await
    }

    /// Use Codex's raw JSON entry point so native tools and future fields survive.
    pub async fn start_native(
        &self,
        body: Box<serde_json::value::RawValue>,
        headers: http::HeaderMap,
    ) -> Result<RunningResponse, GatewayError> {
        self.start_inner(None, Some((body, headers))).await
    }

    pub async fn connect_websocket(
        &self,
        headers: http::HeaderMap,
    ) -> Result<(codex_websocket_client::WebSocketConnection, http::HeaderMap), GatewayError> {
        self.connect_websocket_endpoint(headers, "/responses", None)
            .await
    }

    /// The Codex login's Responses socket for a request Sign in with ChatGPT refuses.
    pub(crate) async fn connect_refused_websocket(
        &self,
        headers: http::HeaderMap,
        refused: &str,
    ) -> Result<codex_websocket_client::WebSocketConnection, GatewayError> {
        self.require_codex_login_for(refused).await?;
        let (connection, _) = self
            .connect_codex_websocket(headers, "/responses", None)
            .await?;
        Ok(connection)
    }

    pub async fn connect_websocket_endpoint(
        &self,
        headers: http::HeaderMap,
        endpoint: &str,
        query: Option<&str>,
    ) -> Result<(codex_websocket_client::WebSocketConnection, http::HeaderMap), GatewayError> {
        if endpoint == "/responses"
            && let Some(siwc) = &self.siwc
        {
            let mut headers = headers;
            siwc.as_pi(&mut headers);
            let mut rejected = None;
            loop {
                let (token, bearer) = self.siwc_auth(siwc, rejected.as_deref()).await?;
                let client =
                    codex_api::ResponsesWebsocketClient::new(self.platform_provider()?, bearer);
                match client
                    .connect_raw_with_query(
                        &self.factory,
                        headers.clone(),
                        http::HeaderMap::new(),
                        endpoint,
                        query,
                    )
                    .await
                {
                    Ok((socket, response)) => return Ok((socket, response.headers().clone())),
                    Err(error) if rejected.is_none() && unauthorized(&error) => {
                        rejected = Some(token);
                    }
                    Err(error) => return Err(GatewayError::from_api(error)),
                }
            }
        }
        self.connect_codex_websocket(headers, endpoint, query).await
    }

    /// The upstream WebSocket on the Codex login.
    async fn connect_codex_websocket(
        &self,
        headers: http::HeaderMap,
        endpoint: &str,
        query: Option<&str>,
    ) -> Result<(codex_websocket_client::WebSocketConnection, http::HeaderMap), GatewayError> {
        let mut recovery = self.auth.unauthorized_recovery();
        let original = self.provider.auth().await.ok_or_else(GatewayError::auth)?;
        let account = (original.get_account_id(), original.get_chatgpt_user_id());
        let changes = self.auth.auth_change_receiver();
        let fallback = codex_model_provider::AgentIdentitySessionFallback::default();
        loop {
            let revision = *changes.borrow();
            let auth = self.provider.auth().await.ok_or_else(GatewayError::auth)?;
            if (self.subscription_only && !auth.is_chatgpt_auth())
                || (auth.get_account_id(), auth.get_chatgpt_user_id()) != account
            {
                return Err(GatewayError::auth());
            }
            let resolved = self
                .provider
                .api_provider()
                .await
                .map_err(GatewayError::internal)?;
            let api_auth = self
                .provider
                .api_auth_for_scope(codex_model_provider::ProviderAuthScope {
                    agent_identity_policy: self.agent_identity_policy,
                    session_source: SessionSource::Exec,
                    agent_identity_session_fallback: fallback.clone(),
                })
                .await
                .map_err(GatewayError::internal)?
                .auth;
            if *changes.borrow() != revision {
                continue;
            }
            let client = codex_api::ResponsesWebsocketClient::new(resolved, api_auth);
            match client
                .connect_raw_with_query(
                    &self.factory,
                    headers.clone(),
                    codex_login::default_client::default_headers(),
                    endpoint,
                    query,
                )
                .await
            {
                Ok((socket, response)) => return Ok((socket, response.headers().clone())),
                Err(ApiError::Transport(ref e))
                    if self.provider.is_recoverable_auth_error(e) && recovery.has_next() =>
                {
                    recovery.next().await.map_err(|_| GatewayError::auth())?;
                }
                Err(e) => return Err(GatewayError::from_api(e)),
            }
        }
    }

    /// Resolve account model capabilities once at startup, with an offline fallback.
    pub async fn model_catalog(
        &self,
        timeout: std::time::Duration,
    ) -> anyhow::Result<Vec<codex_protocol::openai_models::ModelInfo>> {
        let fetch = async {
            let (body, _) = self
                .models(crate::CODEX_RELEASE, http::HeaderMap::new())
                .await?;
            let catalog: codex_protocol::openai_models::ModelsResponse =
                serde_json::from_slice(&body)?;
            anyhow::ensure!(
                !catalog.models.is_empty(),
                "upstream model catalog is empty"
            );
            Ok::<_, anyhow::Error>(catalog.models)
        };
        match tokio::time::timeout(timeout, fetch).await {
            Ok(Ok(models)) => {
                tracing::info!(count = models.len(), "Loaded account model catalog");
                return Ok(models);
            }
            Ok(Err(_)) => tracing::warn!("Model catalog unavailable; using bundled Codex models"),
            Err(_) => tracing::warn!("Model catalog timed out; using bundled Codex models"),
        }
        Ok(codex_models_manager::bundled_models_response()?.models)
    }

    pub async fn models(
        &self,
        version: &str,
        headers: http::HeaderMap,
    ) -> Result<(bytes::Bytes, Option<String>), GatewayError> {
        if let Some(siwc) = &self.siwc {
            let mut rejected = None;
            loop {
                let (token, bearer) = self.siwc_auth(siwc, rejected.as_deref()).await?;
                let resolved = self.platform_provider()?;
                let url =
                    codex_api::ModelsClient::<ReqwestTransport>::request_url(&resolved, version);
                let client =
                    codex_api::ModelsClient::new(siwc.transport(&self.factory), resolved, bearer);
                match client
                    .list_models_raw(url, headers.clone(), Some(16 * 1024 * 1024))
                    .await
                {
                    Ok(result) => return Ok(result),
                    Err(error) if rejected.is_none() && unauthorized(&error) => {
                        rejected = Some(token);
                    }
                    Err(error) => return Err(GatewayError::from_api(error)),
                }
            }
        }
        let mut recovery = self.auth.unauthorized_recovery();
        let original = self.provider.auth().await.ok_or_else(GatewayError::auth)?;
        let account = (original.get_account_id(), original.get_chatgpt_user_id());
        let changes = self.auth.auth_change_receiver();
        loop {
            let revision = *changes.borrow();
            let auth = self.provider.auth().await.ok_or_else(GatewayError::auth)?;
            if (self.subscription_only && !auth.is_chatgpt_auth())
                || (auth.get_account_id(), auth.get_chatgpt_user_id()) != account
            {
                return Err(GatewayError::auth());
            }
            let resolved = self
                .provider
                .api_provider()
                .await
                .map_err(GatewayError::internal)?;
            let api_auth = self
                .provider
                .api_auth_for_scope(codex_model_provider::ProviderAuthScope {
                    agent_identity_policy: self.agent_identity_policy,
                    session_source: SessionSource::Exec,
                    agent_identity_session_fallback: Default::default(),
                })
                .await
                .map_err(GatewayError::internal)?
                .auth;
            let transport = self.api_transport().await?;
            if *changes.borrow() != revision {
                continue;
            }
            let url = codex_api::ModelsClient::<ReqwestTransport>::request_url(&resolved, version);
            let client = codex_api::ModelsClient::new(transport.clone(), resolved, api_auth);
            match client
                .list_models_raw(url, headers.clone(), Some(16 * 1024 * 1024))
                .await
            {
                Ok(result) => return Ok(result),
                Err(ApiError::Transport(ref e))
                    if self.provider.is_recoverable_auth_error(e) && recovery.has_next() =>
                {
                    recovery.next().await.map_err(|_| GatewayError::auth())?;
                }
                Err(e) => return Err(GatewayError::from_api(e)),
            }
        }
    }

    /// Standalone tools use the same provider/auth entry points as Codex extensions.
    pub async fn standalone(
        &self,
        request: &crate::standalone::ToolRequest,
        headers: http::HeaderMap,
    ) -> Result<(http::HeaderMap, bytes::Bytes), GatewayError> {
        let mut recovery = self.auth.unauthorized_recovery();
        let Some(original) = self.provider.auth().await else {
            return Err(match self.siwc {
                Some(_) => GatewayError::no_codex_login("this endpoint"),
                None => GatewayError::auth(),
            });
        };
        let account = (original.get_account_id(), original.get_chatgpt_user_id());
        let changes = self.auth.auth_change_receiver();
        loop {
            let revision = *changes.borrow();
            let auth = self.provider.auth().await.ok_or_else(GatewayError::auth)?;
            if (self.subscription_only && !auth.is_chatgpt_auth())
                || (auth.get_account_id(), auth.get_chatgpt_user_id()) != account
            {
                return Err(GatewayError::auth());
            }
            let provider = self
                .provider
                .api_provider()
                .await
                .map_err(GatewayError::internal)?;
            let api_auth = self
                .provider
                .api_auth()
                .await
                .map_err(GatewayError::internal)?;
            if *changes.borrow() != revision {
                continue;
            }
            let http = create_client_for_route(
                &self.factory,
                &provider.url_for_path(request.path()),
                ClientRouteClass::Api,
                codex_login::default_client::ClientRedirectPolicy::Default,
            )
            .map_err(GatewayError::internal)?;
            let captured = Arc::new(OnceLock::new());
            let transport = crate::transport::StandaloneTransport {
                inner: ReqwestTransport::from_http_client(http),
                response: captured.clone(),
            };
            use crate::standalone::ToolRequest;
            let result = match request {
                ToolRequest::Generate(request) => {
                    codex_api::ImagesClient::new(transport, provider, api_auth)
                        .generate(request, headers.clone())
                        .await
                        .map_err(|error| error.into_parts().0)
                        .map(|_| ())
                }
                ToolRequest::Edit(request) => {
                    codex_api::ImagesClient::new(transport, provider, api_auth)
                        .edit(request, headers.clone())
                        .await
                        .map_err(|error| error.into_parts().0)
                        .map(|_| ())
                }
                ToolRequest::Search(request) => {
                    codex_api::SearchClient::new(transport, provider, api_auth)
                        .search(request, headers.clone())
                        .await
                        .map(|_| ())
                }
                ToolRequest::Memory(request) => {
                    codex_api::MemoriesClient::new(transport, provider, api_auth)
                        .summarize(request.clone(), headers.clone())
                        .await
                        .map(|_| ())
                }
            };
            match result {
                Ok(_) => {
                    return captured
                        .get()
                        .cloned()
                        .ok_or_else(|| GatewayError::internal("missing standalone tool response"));
                }
                Err(ApiError::Transport(ref error))
                    if self.provider.is_recoverable_auth_error(error) && recovery.has_next() =>
                {
                    recovery.next().await.map_err(|_| GatewayError::auth())?;
                }
                Err(error) => return Err(GatewayError::from_api(error)),
            }
        }
    }

    async fn start_inner(
        &self,
        adapted: Adapted,
        mut native: Native,
    ) -> Result<RunningResponse, GatewayError> {
        let mut renamed = false;
        // On either login: a conversation that has an encrypted message can no
        // longer use Sign in with ChatGPT.
        if self.siwc.is_some()
            && let Some((body, _)) = &mut native
            && may_be_encrypted(body.get())
        {
            let mut value: Value =
                serde_json::from_str(body.get()).map_err(GatewayError::internal)?;
            let plain = make_plain(&mut value, false);
            if plain.changed {
                *body = serde_json::value::to_raw_value(&value).map_err(GatewayError::internal)?;
            }
            renamed = plain.renamed;
        }
        let mut running = self.start_prepared(adapted, native).await?;
        running.renamed = renamed;
        Ok(running)
    }

    async fn start_prepared(
        &self,
        mut adapted: Adapted,
        mut native: Native,
    ) -> Result<RunningResponse, GatewayError> {
        let body = native.as_ref().map(|(body, _)| body.get());
        if let Some(siwc) = self.siwc_for(body).await? {
            // The public adapter's request goes as JSON too, to be rewritten
            // like any other.
            if let Some((request, session_id)) = adapted.take() {
                native = Some((
                    serde_json::value::to_raw_value(&request).map_err(GatewayError::internal)?,
                    codex_api::build_session_headers(Some(session_id), None),
                ));
            }
            if let Some((body, _)) = &mut native
                && may_need_rewrite(body.get())
            {
                let mut value: Value =
                    serde_json::from_str(body.get()).map_err(GatewayError::internal)?;
                if rewrite_for_siwc(siwc, &mut value, None).0 {
                    *body =
                        serde_json::value::to_raw_value(&value).map_err(GatewayError::internal)?;
                }
            }
            let mut rejected = None;
            loop {
                let (token, bearer) = self.siwc_auth(siwc, rejected.as_deref()).await?;
                let compression = if self.compression {
                    Compression::Zstd
                } else {
                    Compression::None
                };
                match self
                    .send(
                        self.platform_provider()?,
                        bearer,
                        compression,
                        &adapted,
                        &native,
                        siwc.transport(&self.factory),
                    )
                    .await?
                {
                    Ok(running) => return running.refuse_spent_allowance().await,
                    Err(error) if rejected.is_none() && unauthorized(&error) => {
                        rejected = Some(token);
                    }
                    Err(error) => return Err(GatewayError::from_api(error)),
                }
            }
        }
        let mut recovery = self.auth.unauthorized_recovery();
        let original = self.provider.auth().await.ok_or_else(GatewayError::auth)?;
        let account = (original.get_account_id(), original.get_chatgpt_user_id());
        let auth_changes = self.auth.auth_change_receiver();
        let fallback = codex_model_provider::AgentIdentitySessionFallback::default();
        loop {
            let revision = *auth_changes.borrow();
            let auth = self.provider.auth().await.ok_or_else(GatewayError::auth)?;
            if self.subscription_only && !auth.is_chatgpt_auth() {
                return Err(GatewayError::auth());
            }
            if (auth.get_account_id(), auth.get_chatgpt_user_id()) != account {
                return Err(GatewayError::auth());
            }
            let resolved = self
                .provider
                .api_provider()
                .await
                .map_err(GatewayError::internal)?;
            let api_auth = self
                .provider
                .api_auth_for_scope(codex_model_provider::ProviderAuthScope {
                    agent_identity_policy: self.agent_identity_policy,
                    session_source: SessionSource::Exec,
                    agent_identity_session_fallback: fallback.clone(),
                })
                .await
                .map_err(GatewayError::internal)?
                .auth;
            // Share connection pools across requests while resolving credentials per attempt.
            let http = self.api_transport().await?.clone();
            if *auth_changes.borrow() != revision {
                continue;
            }
            let compression = if self.compression && auth.uses_codex_backend() {
                Compression::Zstd
            } else {
                Compression::None
            };
            match self
                .send(resolved, api_auth, compression, &adapted, &native, http)
                .await?
            {
                Ok(running) => return Ok(running),
                Err(ApiError::Transport(ref error))
                    if self.provider.is_recoverable_auth_error(error) && recovery.has_next() =>
                {
                    recovery.next().await.map_err(|_| GatewayError::auth())?;
                }
                Err(error) => return Err(GatewayError::from_api(error)),
            }
        }
    }

    /// One upstream attempt. The inner error lets the caller recover authentication.
    async fn send(
        &self,
        provider: codex_api::Provider,
        auth: codex_api::SharedAuthProvider,
        compression: Compression,
        adapted: &Adapted,
        native: &Native,
        http: impl HttpTransport,
    ) -> Result<Result<RunningResponse, ApiError>, GatewayError> {
        let (sender, receiver) = mpsc::channel(8);
        let response_headers = Arc::new(OnceLock::new());
        let transport = TapTransport {
            response_headers: response_headers.clone(),
            inner: http,
            sender,
        };
        let client = ResponsesClient::new(transport, provider, auth);
        let result = if let Some((body, headers)) = native {
            client
                .stream_raw_json(
                    body,
                    headers.clone(),
                    compression,
                    Some(Arc::new(OnceLock::new())),
                )
                .await
        } else {
            let (request, session_id) = adapted.as_ref().expect("one request variant");
            let mut headers = http::HeaderMap::new();
            let routing_hint = match &request.service_tier {
                Some(tier) => format!("model={};tier={tier}", request.model),
                None => format!("model={}", request.model),
            };
            headers.insert(
                "x-codex-routing-hint",
                http::HeaderValue::from_str(&routing_hint).map_err(GatewayError::internal)?,
            );
            let options = ResponsesOptions {
                session_id: Some(session_id.clone()),
                thread_id: Some(session_id.clone()),
                session_source: Some(SessionSource::Exec),
                extra_headers: headers,
                compression,
                tool_results: Vec::new(),
                turn_state: Some(Arc::new(OnceLock::new())),
            };
            client.stream_request(request.clone(), options).await
        };
        // Drop the client so only the active byte stream holds the raw-event sender.
        drop(client);
        let mut parsed = match result {
            Ok(parsed) => parsed,
            Err(error) => return Ok(Err(error)),
        };
        let (finished_tx, finished) = oneshot::channel();
        let observer = tokio::spawn(async move {
            let mut completed = false;
            while let Some(event) = parsed.next().await {
                match event {
                    Ok(codex_api::ResponseEvent::Completed { .. }) => {
                        completed = true;
                        break;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        let _ = finished_tx.send(Err(e.to_string()));
                        return;
                    }
                }
            }
            let result = if completed {
                Ok(())
            } else {
                Err("stream closed before response.completed".into())
            };
            let _ = finished_tx.send(result);
        });
        Ok(Ok(RunningResponse {
            headers: response_headers.get().cloned().unwrap_or_default(),
            events: receiver,
            held: Default::default(),
            renamed: false,
            finished,
            observer,
        }))
    }
}

/// Whether a body names an item [`rewrite_for_siwc`] may change. Most name none,
/// and then there is nothing to parse.
pub(crate) fn may_need_rewrite(body: &str) -> bool {
    [
        "\"configuration_update\"",
        "\"agent_message\"",
        "\"image_generation_call\"",
        "\"client_metadata\"",
        "\"prompt_cache_key\"",
        "\"id\"",
        "\"internal_chat_message_metadata_passthrough\"",
    ]
    .iter()
    .any(|name| body.contains(name))
}

/// Makes a body the one that goes on Sign in with ChatGPT. `client_metadata` and
/// the items' `internal_chat_message_metadata_passthrough`, which the pi agent
/// does not send, are dropped. The client's ids, in `prompt_cache_key`, where
/// Codex puts its session id, and in item ids, are mapped like those in the
/// headers. What the login refuses and can be said another way is put the way it
/// accepts:
///
/// - a `configuration_update` item changes the reasoning effort from its place in
///   the history on. It is dropped, and the last one's effort, or else
///   `inherited`, becomes `reasoning.effort`;
/// - an `agent_message` or `image_generation_call` item becomes a user message.
///
/// Returns whether the body changed, and the effort it put there.
pub(crate) fn rewrite_for_siwc(
    siwc: &Siwc,
    body: &mut Value,
    inherited: Option<String>,
) -> (bool, Option<String>) {
    let mut effort = inherited;
    let mut changed = false;
    if let Some(body) = body.as_object_mut() {
        let fields = body.len();
        // `remove` would move the last field into its place.
        body.retain(|name, _| name != "client_metadata");
        changed = body.len() != fields;
    }
    if let Some(key) = body.get_mut("prompt_cache_key")
        && let Some(id) = key.as_str()
    {
        *key = siwc.map_id(id.as_bytes()).into();
        changed = true;
    }
    if let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) {
        input.retain_mut(|item| {
            if let Some(message) = as_user_message(item) {
                *item = message;
                changed = true;
            }
            if let Some(item) = item.as_object_mut() {
                let fields = item.len();
                item.retain(|name, _| name != "internal_chat_message_metadata_passthrough");
                changed |= item.len() != fields;
                if let Some(id) = item.get_mut("id")
                    && let Some(mapped) = id.as_str().and_then(|id| siwc.map_item_id(id))
                {
                    *id = mapped.into();
                    changed = true;
                }
            }
            match item["reasoning"]["effort"].as_str() {
                Some(update) if item["type"] == "configuration_update" => {
                    effort = Some(update.to_owned());
                    changed = true;
                    false
                }
                _ => true,
            }
        });
    }
    if let Some(effort) = &effort {
        if !body["reasoning"].is_object() {
            body["reasoning"] = json!({});
        }
        body["reasoning"]["effort"] = effort.as_str().into();
        changed = true;
    }
    (changed, effort)
}

/// Whether [`as_user_message`] can say all of an item. Part of an agent message
/// may be encrypted, which only the Codex login can read.
fn fits_a_user_message(item: &Value) -> bool {
    match item["type"].as_str() {
        Some("agent_message") => {
            item["author"].is_string()
                && item["recipient"].is_string()
                && item["content"]
                    .as_array()
                    .is_some_and(|parts| parts.iter().all(|part| part["type"] == "input_text"))
        }
        Some("image_generation_call") => item["result"].is_string(),
        _ => false,
    }
}

fn as_user_message(item: &Value) -> Option<Value> {
    if !fits_a_user_message(item) {
        return None;
    }
    let text = |text: String| json!({"type":"input_text","text":text});
    let content = if item["type"] == "agent_message" {
        let header = format!(
            "Agent message from {} to {}:",
            item["author"].as_str()?,
            item["recipient"].as_str()?
        );
        let mut content = vec![text(header)];
        content.extend(item["content"].as_array()?.iter().cloned());
        content
    } else {
        let mut about = "An image generated earlier with image_generation".to_owned();
        if let Some(prompt) = item["revised_prompt"].as_str() {
            about = format!("{about}, from the prompt: {prompt}");
        }
        let mut content = vec![text(about)];
        let image = item["result"].as_str()?;
        if !image.is_empty() {
            let kind = match image {
                _ if image.starts_with("/9j/") => "jpeg",
                _ if image.starts_with("UklGR") => "webp",
                _ => "png",
            };
            content.push(json!({"type":"input_image",
                "image_url":format!("data:image/{kind};base64,{image}")}));
        }
        content
    };
    Some(json!({"type":"message","role":"user","content":content}))
}

/// What in a Responses body Sign in with ChatGPT refuses and the Codex login
/// accepts: the hosted image_generation tool, declared in `tools` or in a
/// Responses Lite `additional_tools` item, and encrypted content in multi-agent
/// messages and function call output. [`rewrite_for_siwc`] takes care of the
/// rest of what it refuses.
pub(crate) fn refused_by_siwc(body: &str) -> Option<&'static str> {
    // Most bodies name none of these, and then there is nothing to parse.
    if ![
        "\"image_generation\"",
        "\"image_generation_call\"",
        "\"agent_message\"",
        "\"encrypted_content\"",
    ]
    .iter()
    .any(|name| body.contains(name))
    {
        return None;
    }
    let body = serde_json::from_str::<serde_json::Value>(body).ok()?;
    let hosted = |tools: &serde_json::Value| {
        tools
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["type"] == "image_generation"))
    };
    const TOOL: &str = "the image_generation tool";
    if hosted(&body["tools"]) {
        return Some(TOOL);
    }
    body["input"]
        .as_array()?
        .iter()
        .find_map(|item| match item["type"].as_str()? {
            "additional_tools" => hosted(&item["tools"]).then_some(TOOL),
            "image_generation_call" => (!fits_a_user_message(item))
                .then_some("image_generation_call items without an image"),
            "agent_message" => (!fits_a_user_message(item)).then_some("encrypted agent messages"),
            "function_call_output" => item["output"]
                .as_array()?
                .iter()
                .any(|part| part["type"] == "encrypted_content")
                .then_some("encrypted function call output"),
            _ => None,
        })
}

fn unauthorized(error: &ApiError) -> bool {
    matches!(
        error,
        ApiError::Transport(codex_api::TransportError::Http { status, .. })
            if *status == http::StatusCode::UNAUTHORIZED
    )
}
