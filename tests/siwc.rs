//! With a Sign in with ChatGPT login, Responses go to api.openai.com on that
//! login and account APIs stay on the Codex login.
use axum::{
    Router,
    body::{Body, Bytes},
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use codex_api_gateway::{
    backend::Backend,
    server::{Gateway, router},
    siwc::{Credential, Siwc},
};
use codex_http_client::{HttpClientFactory, OutboundProxyPolicy};
use codex_login::{AuthManager, CodexAuth};
use codex_model_provider::create_model_provider;
use codex_model_provider_info::ModelProviderInfo;
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

type Calls = Arc<Mutex<Vec<(String, HeaderMap, Bytes)>>>;

fn respond(status: StatusCode, content_type: &str, body: String) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", content_type)
        .header("x-codex-turn-state", "sticky")
        .body(Body::from(body))
        .unwrap()
}

#[tokio::test]
async fn responses_use_siwc_and_refresh_once_while_account_apis_keep_codex() {
    let calls = Calls::default();
    let seen = calls.clone();
    let usage = json!({"input_tokens":2000,"output_tokens":3,"total_tokens":2003,
        "input_tokens_details":{"cached_tokens":1792,"cache_write_tokens":7}});
    let completed = json!({"type":"response.completed","response":{"id":"r","object":"response",
        "status":"completed","output":[],"usage":usage}});
    let upstream = Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: Bytes| {
        let (seen, completed) = (seen.clone(), completed.clone());
        async move {
            let path = uri.path().to_owned();
            let token = headers
                .get("authorization")
                .map(|v| v.to_str().unwrap().to_owned())
                .unwrap_or_default();
            seen.lock().unwrap().push((path.clone(), headers, body));
            match path.as_str() {
                "/api/accounts/oauth/token" => respond(
                    StatusCode::OK,
                    "application/json",
                    json!({"access_token":"second","refresh_token":"refresh-2"}).to_string(),
                ),
                "/responses" if token == "Bearer first" => {
                    respond(StatusCode::UNAUTHORIZED, "application/json", "{}".into())
                }
                "/responses" => respond(
                    StatusCode::OK,
                    "text/event-stream",
                    format!("event: response.completed\ndata: {completed}\n\n"),
                ),
                _ => respond(StatusCode::OK, "application/json", "{}".into()),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let home = tempfile::tempdir().unwrap();
    let siwc = Siwc::new(home.path());
    siwc.save(
        &Credential::import(
            r#"{"client_id":"oaiapp_1","access_token":"first","refresh_token":"refresh-1"}"#,
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let auth =
        AuthManager::from_auth_for_testing(CodexAuth::create_dummy_chatgpt_auth_for_testing());
    let models = codex_models_manager::bundled_models_response()
        .unwrap()
        .models;
    let model = models[0].slug.clone();
    let app = router(Gateway {
        allow_restricted_api: true,
        max_request_bytes: 1024 * 1024,
        telemetry: None,
        backend: Backend {
            provider: create_model_provider(
                ModelProviderInfo::create_openai_provider(Some(url.clone())),
                Some(auth.clone()),
            ),
            auth,
            factory: HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
            api_transport: Default::default(),
            chatgpt_base_url: url.clone(),
            platform_base_url: url.clone(),
            auth_base_url: url.clone(),
            subscription_only: true,
            compression: false,
            agent_identity_policy: codex_login::AgentIdentityAuthPolicy::JwtOnly,
            siwc: Some(siwc),
        },
        models,
        key: None,
        concurrency: Arc::new(tokio::sync::Semaphore::new(1)),
        timeout: Duration::from_secs(5),
        transfers: None,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_url = format!("http://{}", listener.local_addr().unwrap());
    let gateway = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let client = reqwest::Client::new();
    let response = client
        .post(format!("{gateway_url}/codex/responses"))
        .header("session-id", "session-1")
        .json(&json!({"model":model,"stream":true,"prompt_cache_key":"cache-1","input":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-codex-turn-state"], "sticky");
    let text = response.text().await.unwrap();
    let event: Value = serde_json::from_str(
        text.lines()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(event["response"]["usage"], usage);
    client
        .get(format!("{gateway_url}/backend-api/wham/usage"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let calls = calls.lock().unwrap();
    let paths: Vec<_> = calls.iter().map(|(path, ..)| path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "/responses",
            "/api/accounts/oauth/token",
            "/responses",
            "/wham/usage"
        ]
    );
    let form = String::from_utf8(calls[1].2.to_vec()).unwrap();
    assert!(form.contains("grant_type=refresh_token"), "{form}");
    assert!(form.contains("client_id=oaiapp_1"));
    assert!(form.contains("refresh_token=refresh-1"));
    let (_, headers, body) = &calls[2];
    assert_eq!(headers["authorization"], "Bearer second");
    assert!(headers.get("chatgpt-account-id").is_none());
    assert_eq!(headers["session-id"], "session-1");
    let body: Value = serde_json::from_slice(body).unwrap();
    assert_eq!(body["prompt_cache_key"], "cache-1");
    let account = &calls[3].1;
    assert_ne!(account["authorization"], "Bearer second");
    assert!(account.contains_key("chatgpt-account-id"));
    let saved: Value =
        serde_json::from_slice(&std::fs::read(home.path().join("siwc.json")).unwrap()).unwrap();
    assert_eq!(saved["refresh_token"], "refresh-2");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(home.path().join("siwc.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    gateway.abort();
    upstream.abort();
}
