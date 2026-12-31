//! With a Sign in with ChatGPT login, Responses go to api.openai.com on that
//! login and account APIs stay on the Codex login.
use axum::{
    Router,
    body::{Body, Bytes},
    extract::{WebSocketUpgrade, ws::Message, ws::rejection::WebSocketUpgradeRejection},
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use codex_api_gateway::{
    backend::Backend,
    server::{Gateway, router, sign_in_router},
    siwc::{Credential, Siwc},
};
use codex_http_client::{HttpClientFactory, OutboundProxyPolicy};
use codex_login::{AuthManager, CodexAuth};
use codex_model_provider::create_model_provider;
use codex_model_provider_info::ModelProviderInfo;
use futures::{SinkExt, StreamExt};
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
    // The client's ids are not sent as they are.
    assert_ne!(headers["session-id"], "session-1");
    assert_eq!(headers["x-client-request-id"], headers["session-id"]);
    let body: Value = serde_json::from_slice(body).unwrap();
    assert_ne!(body["prompt_cache_key"], "cache-1");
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

#[tokio::test]
async fn what_siwc_refuses_goes_to_the_codex_login() {
    let tokens = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = tokens.clone();
    let completed = json!({"type":"response.completed","response":{"id":"r","object":"response",
        "status":"completed","output":[]}})
    .to_string();
    let upstream =
        Router::new().route(
            "/responses",
            axum::routing::any(
                move |headers: HeaderMap,
                      ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>| async move {
                    let token = headers["authorization"].to_str().unwrap().to_owned();
                    match ws {
                        Ok(ws) => ws.on_upgrade(move |mut socket| async move {
                            while let Some(Ok(Message::Text(_))) = socket.recv().await {
                                seen.lock().unwrap().push(token.clone());
                                socket
                                    .send(Message::Text(completed.clone().into()))
                                    .await
                                    .unwrap();
                            }
                        }),
                        Err(_) => {
                            seen.lock().unwrap().push(token);
                            respond(
                                StatusCode::OK,
                                "text/event-stream",
                                format!("event: response.completed\ndata: {completed}\n\n"),
                            )
                        }
                    }
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let home = tempfile::tempdir().unwrap();
    let siwc = Siwc::new(home.path());
    siwc.save(
        &Credential::import(
            r#"{"client_id":"oaiapp_1","access_token":"siwc","refresh_token":"refresh-1"}"#,
        )
        .unwrap(),
    )
    .await
    .unwrap();

    let request = json!({"model":"gpt-5.1","stream":true,"input":[],
        "tools":[{"type":"image_generation"}]});
    let lite = json!({"model":"gpt-5.1","stream":true,
        "input":[{"type":"additional_tools","tools":[{"type":"image_generation"}]}]});
    // History that Codex carries from earlier turns. agent_message is the item a
    // multi-agent conversation replays in every later request.
    let history = |item: Value| json!({"model":"gpt-5.1","stream":true,"input":[item]});
    let agent = history(
        json!({"type":"agent_message","author":"/root","recipient":"/root/a",
        "content":[{"type":"input_text","text":"Payload:"},
            {"type":"encrypted_content","encrypted_content":"gAAAAAx"}]}),
    );
    let encrypted = history(json!({"type":"function_call_output","call_id":"c",
        "output":[{"type":"encrypted_content","encrypted_content":"x"}]}));
    // Encrypted reasoning is in nearly every Codex request and stays on SIWC.
    let reasoning = history(json!({"type":"reasoning","summary":[],"encrypted_content":"x"}));
    let client = reqwest::Client::new();

    let auth =
        AuthManager::from_auth_for_testing(CodexAuth::create_dummy_chatgpt_auth_for_testing());
    let backend = Backend {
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
    };
    let (gateway_url, gateway) = serve(backend).await;
    for body in [&request, &lite, &agent, &encrypted, &reasoning] {
        client
            .post(format!("{gateway_url}/codex/responses"))
            .json(body)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .bytes()
            .await
            .unwrap();
    }
    let socket_url = format!("{}/codex/responses", gateway_url.replacen("http", "ws", 1));
    let (mut socket, _) = tokio_tungstenite::connect_async(socket_url).await.unwrap();
    let mut frame = request.clone();
    frame["type"] = "response.create".into();
    for text in [
        json!({"type":"response.create","model":"gpt-5.1","input":[]}).to_string(),
        frame.to_string(),
        json!({"type":"response.create","model":"gpt-5.1","input":[]}).to_string(),
    ] {
        socket.send(text.into()).await.unwrap();
        let reply = socket.next().await.unwrap().unwrap();
        assert!(reply.to_text().unwrap().contains("response.completed"));
    }
    {
        let tokens = tokens.lock().unwrap();
        let siwc: Vec<_> = tokens.iter().map(|token| token == "Bearer siwc").collect();
        // Four HTTP requests on Codex and the reasoning one on SIWC, then the socket
        // moves over at its second frame.
        let http = [false, false, false, false, true];
        assert_eq!(
            siwc,
            [&http[..], &[true, false, false]].concat(),
            "{tokens:?}"
        );
    }
    // A frame that continues a response of the first upstream is not forwarded: the
    // client is told to send the whole history, which then goes on the Codex login.
    let socket_url = format!("{}/codex/responses", gateway_url.replacen("http", "ws", 1));
    let (mut socket, _) = tokio_tungstenite::connect_async(socket_url).await.unwrap();
    let mut incremental = agent.clone();
    incremental["type"] = "response.create".into();
    incremental["previous_response_id"] = "r".into();
    let mut full = agent.clone();
    full["type"] = "response.create".into();
    for (frame, expected) in [
        (incremental, "previous_response_not_found"),
        (full, "response.completed"),
    ] {
        socket.send(frame.to_string().into()).await.unwrap();
        let reply = socket.next().await.unwrap().unwrap();
        assert!(reply.to_text().unwrap().contains(expected), "{reply}");
    }
    assert_eq!(tokens.lock().unwrap().len(), 9);
    assert_ne!(tokens.lock().unwrap().last().unwrap(), "Bearer siwc");
    gateway.abort();

    // Without a Codex login the gateway says so and sends nothing upstream.
    let mut backend = codex_api_gateway::settings::load_backend(home.path().to_owned())
        .await
        .unwrap();
    backend.platform_base_url = url;
    let (gateway_url, gateway) = serve(backend).await;
    let response = client
        .post(format!("{gateway_url}/codex/responses"))
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let error: Value = response.json().await.unwrap();
    assert_eq!(error["error"]["type"], "insufficient_quota");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("codex login")
    );
    let response = client
        .post(format!("{gateway_url}/v1/alpha/search"))
        .json(&json!({"id":"s","model":"gpt-5.1","input":"rust"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    // Codex leaves a socket for HTTP on close code 1009.
    let socket_url = format!("{}/codex/responses", gateway_url.replacen("http", "ws", 1));
    let (mut socket, _) = tokio_tungstenite::connect_async(socket_url).await.unwrap();
    socket.send(frame.to_string().into()).await.unwrap();
    let reply = socket.next().await.unwrap().unwrap();
    let tokio_tungstenite::tungstenite::Message::Close(Some(close)) = reply else {
        panic!("{reply}");
    };
    assert_eq!(u16::from(close.code), 1009);
    assert_eq!(tokens.lock().unwrap().len(), 9);
    gateway.abort();
    upstream.abort();
}

#[tokio::test]
async fn what_siwc_can_be_told_another_way_stays_on_it() {
    let received = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let seen = received.clone();
    let upstream = Router::new().route(
        "/responses",
        axum::routing::any(
            move |headers: HeaderMap,
                  ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
                  body: Bytes| {
                let seen = seen.clone();
                async move {
                    let token = headers["authorization"].to_str().unwrap().to_owned();
                    let events = |id: usize| {
                        ["response.created", "response.completed"].map(|kind| {
                            json!({"type":kind,"response":{"id":format!("r{id}"),
                                "object":"response","status":"completed","output":[]}})
                        })
                    };
                    match ws {
                        Ok(ws) => ws.on_upgrade(move |mut socket| async move {
                            while let Some(Ok(Message::Text(text))) = socket.recv().await {
                                let id = {
                                    let mut seen = seen.lock().unwrap();
                                    let body = serde_json::from_str(&text).unwrap();
                                    seen.push((token.clone(), body));
                                    seen.len()
                                };
                                for event in events(id) {
                                    let event = event.to_string().into();
                                    socket.send(Message::Text(event)).await.unwrap();
                                }
                            }
                        }),
                        Err(_) => {
                            let body = serde_json::from_slice(&body).unwrap();
                            seen.lock().unwrap().push((token, body));
                            let [_, completed] = events(0);
                            respond(
                                StatusCode::OK,
                                "text/event-stream",
                                format!("event: response.completed\ndata: {completed}\n\n"),
                            )
                        }
                    }
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let home = tempfile::tempdir().unwrap();
    let siwc = Siwc::new(home.path());
    siwc.save(
        &Credential::import(
            r#"{"client_id":"oaiapp_1","access_token":"siwc","refresh_token":"refresh-1"}"#,
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let auth =
        AuthManager::from_auth_for_testing(CodexAuth::create_dummy_chatgpt_auth_for_testing());
    let (gateway_url, gateway) = serve(Backend {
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
    })
    .await;
    let model = codex_models_manager::bundled_models_response()
        .unwrap()
        .models[0]
        .slug
        .clone();
    let update =
        |effort: &str| json!({"type":"configuration_update","reasoning":{"effort":effort}});
    let message = json!({"type":"message","role":"user",
        "content":[{"type":"input_text","text":"hi"}]});
    let body = |input: Value| {
        json!({"model":model,"stream":true,"input":input,
            "reasoning":{"effort":"medium","summary":"auto"}})
    };
    let changed = body(json!([update("low"), message, update("high"), message]));
    let mut with_image_tool = changed.clone();
    with_image_tool["tools"] = json!([{"type":"image_generation"}]);

    let client = reqwest::Client::new();
    for body in [&changed, &with_image_tool] {
        client
            .post(format!("{gateway_url}/codex/responses"))
            .json(body)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .bytes()
            .await
            .unwrap();
    }
    {
        let received = received.lock().unwrap();
        let (token, sent) = &received[0];
        assert_eq!(token, "Bearer siwc");
        assert_eq!(sent["input"], json!([message, message]));
        assert_eq!(sent["reasoning"], json!({"effort":"high","summary":"auto"}));
        // The Codex login takes the items as they are.
        let (token, sent) = &received[1];
        assert_ne!(token, "Bearer siwc");
        assert_eq!(sent["input"], with_image_tool["input"]);
        assert_eq!(sent["reasoning"], with_image_tool["reasoning"]);
    }

    let agent = json!({"type":"agent_message","id":"am_1","author":"/root/a","recipient":"/root",
        "content":[{"type":"input_text","text":"done"}]});
    let image = json!({"type":"image_generation_call","id":"ig_1","status":"completed",
        "revised_prompt":"a cat","result":"/9j/AA=="});
    client
        .post(format!("{gateway_url}/codex/responses"))
        .json(&body(json!([agent, image])))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let (token, sent) = received.lock().unwrap().last().unwrap().clone();
    assert_eq!(token, "Bearer siwc");
    assert_eq!(
        sent["input"],
        json!([
            {"type":"message","role":"user","content":[
                {"type":"input_text","text":"Agent message from /root/a to /root:"},
                {"type":"input_text","text":"done"}]},
            {"type":"message","role":"user","content":[
                {"type":"input_text",
                    "text":"An image generated earlier with image_generation, from the prompt: a cat"},
                {"type":"input_image","image_url":"data:image/jpeg;base64,/9j/AA=="}]},
        ])
    );

    let socket_url = format!("{}/codex/responses", gateway_url.replacen("http", "ws", 1));
    let (mut socket, _) = tokio_tungstenite::connect_async(socket_url).await.unwrap();
    let mut previous = None::<String>;
    for (input, expected) in [
        (json!([message, update("high"), message]), "high"),
        // Codex sends only what is new, at the effort it began with.
        (json!([message]), "high"),
        (json!([update("low"), message]), "low"),
        (json!([message]), "low"),
        // A full history without an update starts over.
        (json!([message]), "medium"),
    ] {
        let mut frame = body(input);
        frame["type"] = "response.create".into();
        if expected != "medium"
            && let Some(previous) = &previous
        {
            frame["previous_response_id"] = previous.as_str().into();
        }
        socket.send(frame.to_string().into()).await.unwrap();
        for _ in 0..2 {
            let reply = socket.next().await.unwrap().unwrap();
            let event: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
            previous = event["response"]["id"].as_str().map(str::to_owned);
        }
        let sent = received.lock().unwrap().last().unwrap().1.clone();
        assert_eq!(sent["reasoning"]["effort"], expected, "{sent}");
        assert!(!sent.to_string().contains("configuration_update"), "{sent}");
    }
    gateway.abort();
    upstream.abort();
}

#[tokio::test]
async fn agent_messages_are_kept_in_plain_text() {
    // Answers every request with a call of its first tool.
    let received = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let seen = received.clone();
    let answer = move |token: &str, body: Value| {
        let mut seen = seen.lock().unwrap();
        let call = json!({"type":"function_call","call_id":"c","namespace":body["tools"][0]["name"],
            "name":"spawn_agent","arguments":r#"{"message":"hi"}"#});
        seen.push((token.to_owned(), body));
        let response = json!({"id":format!("r{}", seen.len()),"object":"response",
            "status":"completed","output":[call]});
        [
            json!({"type":"response.created","response":{"id":response["id"]}}),
            json!({"type":"response.output_item.done","output_index":0,"item":call}),
            json!({"type":"response.completed","response":response}),
        ]
    };
    let upstream = Router::new().route(
        "/responses",
        axum::routing::any(
            move |headers: HeaderMap,
                  ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
                  body: Bytes| async move {
                let token = headers["authorization"].to_str().unwrap().to_owned();
                match ws {
                    Ok(ws) => ws.on_upgrade(move |mut socket| async move {
                        while let Some(Ok(Message::Text(text))) = socket.recv().await {
                            for event in answer(&token, serde_json::from_str(&text).unwrap()) {
                                let event = event.to_string().into();
                                socket.send(Message::Text(event)).await.unwrap();
                            }
                        }
                    }),
                    Err(_) => {
                        let events = answer(&token, serde_json::from_slice(&body).unwrap());
                        let events = events.map(|event| format!("data: {event}\n\n"));
                        respond(StatusCode::OK, "text/event-stream", events.concat())
                    }
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let home = tempfile::tempdir().unwrap();
    let siwc = Siwc::new(home.path());
    siwc.save(
        &Credential::import(
            r#"{"client_id":"oaiapp_1","access_token":"siwc","refresh_token":"refresh-1"}"#,
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let auth =
        AuthManager::from_auth_for_testing(CodexAuth::create_dummy_chatgpt_auth_for_testing());
    let (gateway_url, gateway) = serve(Backend {
        provider: create_model_provider(
            ModelProviderInfo::create_openai_provider(Some(url.clone())),
            Some(auth.clone()),
        ),
        auth,
        factory: HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        api_transport: Default::default(),
        chatgpt_base_url: url.clone(),
        platform_base_url: url.clone(),
        auth_base_url: url,
        subscription_only: true,
        compression: false,
        agent_identity_policy: codex_login::AgentIdentityAuthPolicy::JwtOnly,
        siwc: Some(siwc),
    })
    .await;

    let tools = |namespace: &str, encrypted: bool| {
        let mut message = json!({"type":"string"});
        if encrypted {
            message["encrypted"] = true.into();
        }
        json!([{"type":"namespace","name":namespace,"tools":[{"type":"function",
            "name":"spawn_agent","parameters":{"type":"object","properties":{"message":message}}}]}])
    };
    let call = |namespace: &str, message: &str| {
        json!({"type":"function_call","call_id":"c","namespace":namespace,"name":"spawn_agent",
            "arguments":json!({"message":message}).to_string()})
    };
    let hint = |namespace: &str| {
        json!({"type":"message","role":"developer","content":[{"type":"input_text",
            "text":format!("such as `to=functions.{namespace}.spawn_agent`")}]})
    };
    let mail = |content: &str| {
        json!({"type":"agent_message","author":"/root","recipient":"/root/a",
            "content":[{"type":"encrypted_content","encrypted_content":content}]})
    };
    let body = |namespace: &str, input: Value| json!({"model":"gpt-5.1","stream":true,"input":input,"tools":tools(namespace, true)});
    let send = async |body: &Value| {
        let text = reqwest::Client::new()
            .post(format!("{gateway_url}/codex/responses"))
            .json(body)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        text.lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|event| serde_json::from_str(event).unwrap())
            .collect::<Vec<Value>>()
    };
    let last = || received.lock().unwrap().last().unwrap().clone();
    let mut plain_call = call("collaboration", "hi");
    plain_call["encrypted_function_args"] = json!([]);

    // The API refuses unmarked tools in the namespace `collaboration`. The client
    // sees that name all the same, and that the arguments are not encrypted.
    let own = body(
        "collaboration",
        json!([hint("collaboration"), call("collaboration", "earlier")]),
    );
    let events = send(&own).await;
    let (token, sent) = last();
    assert_eq!(token, "Bearer siwc");
    assert_eq!(sent["tools"], tools("subagents", false));
    assert_eq!(
        sent["input"],
        json!([hint("subagents"), call("subagents", "earlier")])
    );
    assert_eq!(events[1]["item"], plain_call);
    assert_eq!(events[2]["response"]["output"], json!([plain_call]));

    // A client with another namespace keeps it, and stores the text as encrypted.
    let events = send(&body("agents", json!([mail("What is 2+3?")]))).await;
    let (token, sent) = last();
    assert_eq!(token, "Bearer siwc");
    assert_eq!(sent["tools"], tools("agents", false));
    assert_eq!(
        sent["input"][0]["content"][1],
        json!({"type":"input_text","text":"What is 2+3?"})
    );
    assert_eq!(events[1]["item"], call("agents", "hi"));

    // The model reads encrypted arguments only while the tools are marked.
    let encrypted = body("collaboration", json!([call("collaboration", "gAAAAAx")]));
    let events = send(&encrypted).await;
    assert_eq!(last().1, encrypted);
    assert_eq!(events[1]["item"], call("collaboration", "hi"));

    // The Codex login gets text too: its messages come back in later requests.
    let on_codex = body("agents", json!([mail("gAAAAAx"), mail("What is 2+3?")]));
    send(&on_codex).await;
    let (token, sent) = last();
    assert_ne!(token, "Bearer siwc");
    assert_eq!(sent["tools"], tools("agents", false));
    assert_eq!(sent["input"][0], on_codex["input"][0]);
    assert_eq!(
        sent["input"][1]["content"],
        json!([{"type":"input_text","text":"What is 2+3?"}])
    );

    // On a socket, a frame that continues a response follows its history.
    let socket_url = format!("{}/codex/responses", gateway_url.replacen("http", "ws", 1));
    let (mut socket, _) = tokio_tungstenite::connect_async(socket_url).await.unwrap();
    let next = body("collaboration", json!([]));
    let untouched = call("collaboration", "hi");
    let mut previous = Value::Null;
    for (frame, continues, sent_tools, returned) in [
        (&encrypted, false, tools("collaboration", true), &untouched),
        (&next, true, tools("collaboration", true), &untouched),
        (&own, false, tools("subagents", false), &plain_call),
        (&next, true, tools("subagents", false), &plain_call),
    ] {
        let mut frame = frame.clone();
        frame["type"] = "response.create".into();
        if continues {
            frame["previous_response_id"] = previous.clone();
        }
        socket.send(frame.to_string().into()).await.unwrap();
        let mut events = Vec::<Value>::new();
        for _ in 0..3 {
            let reply = socket.next().await.unwrap().unwrap();
            events.push(serde_json::from_str(reply.to_text().unwrap()).unwrap());
        }
        previous = events[0]["response"]["id"].clone();
        assert_eq!(last().1["tools"], sent_tools);
        assert_eq!(&events[1]["item"], returned);
        assert_eq!(&events[2]["response"]["output"][0], returned);
    }
    gateway.abort();
    upstream.abort();
}

#[tokio::test]
async fn a_spent_siwc_allowance_answers_429() {
    let opening = "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\n";
    let upstream = Router::new().route(
        "/responses",
        axum::routing::post(move |body: Bytes| async move {
            let rest = if String::from_utf8_lossy(&body).contains("spent") {
                json!({"type":"error","error":{"type":"invalid_request_error",
                    "code":"subscription_sharing_usage_limit_exceeded","message":"limit"}})
            } else {
                json!({"type":"response.completed","response":{"id":"r","object":"response",
                    "status":"completed","output":[]}})
            };
            let name = rest["type"].as_str().unwrap().to_owned();
            respond(
                StatusCode::OK,
                "text/event-stream",
                format!("{opening}event: {name}\ndata: {rest}\n\n"),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let home = tempfile::tempdir().unwrap();
    let siwc = Siwc::new(home.path());
    siwc.save(
        &Credential::import(
            r#"{"client_id":"oaiapp_1","access_token":"siwc","refresh_token":"refresh-1"}"#,
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let auth =
        AuthManager::from_auth_for_testing(CodexAuth::create_dummy_chatgpt_auth_for_testing());
    let (gateway_url, gateway) = serve(Backend {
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
    })
    .await;
    let send = |input: &str| {
        reqwest::Client::new()
            .post(format!("{gateway_url}/codex/responses"))
            .json(&json!({"model":"gpt-5.1","stream":true,"input":input}))
            .send()
    };

    let refused = send("spent").await.unwrap();
    assert_eq!(refused.status(), 429);
    assert_eq!(refused.headers()["content-type"], "application/json");
    assert_eq!(
        refused.json::<Value>().await.unwrap()["error"]["code"],
        "subscription_sharing_usage_limit_exceeded"
    );
    // Any other stream arrives whole, the opening event that was held included.
    let served = send("hello").await.unwrap().text().await.unwrap();
    assert!(served.starts_with(opening), "{served}");
    assert!(served.contains("response.completed"), "{served}");
    gateway.abort();
    upstream.abort();
}

/// A missing login and one refused for good are both replaced by pasting the
/// address the browser ended on, while the gateway runs.
#[tokio::test]
async fn signs_in_from_a_pasted_callback_address() {
    let id_token = format!(
        "e30.{}.c2ln",
        URL_SAFE_NO_PAD.encode(json!({"email":"a@example.com","name":"A"}).to_string())
    );
    let upstream = Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: Bytes| {
        let id_token = id_token.clone();
        async move {
            let body = String::from_utf8(body.to_vec()).unwrap();
            let json = |status, body: Value| respond(status, "application/json", body.to_string());
            match uri.path() {
                "/api/accounts/oauth/token" if body.contains("grant_type=refresh_token") => json(
                    StatusCode::BAD_REQUEST,
                    json!({"error":{"code":"refresh_token_reused"}}),
                ),
                "/api/accounts/oauth/token" if body.contains("code=good") => json(
                    StatusCode::OK,
                    json!({"access_token":"new","refresh_token":"refresh-2","id_token":id_token,
                        "scope":"openid chatgpt.tokens.use.direct"}),
                ),
                "/api/accounts/oauth/token" => {
                    json(StatusCode::BAD_REQUEST, json!({"error":"invalid_grant"}))
                }
                _ if headers["authorization"] == "Bearer new" => respond(
                    StatusCode::OK,
                    "text/event-stream",
                    format!(
                        "data: {}\n\n",
                        json!({"type":"response.completed","response":{"id":"r",
                            "object":"response","status":"completed","output":[]}})
                    ),
                ),
                _ => json(StatusCode::UNAUTHORIZED, json!({})),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let factory = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault);
    let callback = |sign_in: &str, code: &str| {
        let sign_in = url::Url::parse(sign_in).unwrap();
        let query: std::collections::HashMap<_, _> = sign_in.query_pairs().into_owned().collect();
        format!(
            "http://127.0.0.1:1455/auth/callback?code={code}&state={}",
            query["state"]
        )
    };
    let client = reqwest::Client::new();

    // Nobody has signed in: the gateway serves only the sign-in until one has.
    let home = tempfile::tempdir().unwrap();
    let siwc = Siwc::new(home.path());
    assert!(siwc.access_token(&factory, &url, None).await.is_err());
    let sign_in = siwc.pending_sign_in().unwrap();
    assert!(
        sign_in.contains("client_id=dynamic_agent_client"),
        "{sign_in}"
    );
    let app = sign_in_router(siwc.clone(), Some("key".into()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let waiting = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let health = client.get(format!("{waiting}/healthz")).send().await;
    assert_eq!(health.unwrap().status(), 503);
    let paste = |key: &str, address: String| {
        client
            .post(format!("{waiting}/siwc/callback"))
            .bearer_auth(key)
            .body(address)
            .send()
    };
    let address = format!("{}&client_id=oaiapp_1", callback(&sign_in, "good"));
    assert_eq!(paste("wrong", address.clone()).await.unwrap().status(), 401);
    // An address that does not do leaves the same sign-in waiting.
    for bad in [
        address.replace("state=", "state=x"),
        address.replace("code=good", "code=spent"),
    ] {
        assert_eq!(paste("key", bad).await.unwrap().status(), 400);
    }
    assert_eq!(siwc.pending_sign_in().as_ref(), Some(&sign_in));
    let signed_in: Value = paste("key", address.clone())
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(signed_in["account"], "A <a@example.com>");
    siwc.signed_in().await;
    let saved: Value =
        serde_json::from_slice(&std::fs::read(home.path().join("siwc.json")).unwrap()).unwrap();
    assert_eq!(saved["client_id"], "oaiapp_1");
    assert_eq!(saved["email"], "a@example.com");
    assert_eq!(
        siwc.access_token(&factory, &url, None).await.unwrap(),
        "new"
    );
    assert_eq!(paste("key", address).await.unwrap().status(), 409);
    server.abort();

    // A refused login is replaced without restarting the gateway.
    let home = tempfile::tempdir().unwrap();
    let siwc = Siwc::new(home.path());
    siwc.save(
        &Credential::import(
            r#"{"client_id":"oaiapp_1","access_token":"old","refresh_token":"refresh-1"}"#,
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let auth =
        AuthManager::from_auth_for_testing(CodexAuth::create_dummy_chatgpt_auth_for_testing());
    let (gateway_url, gateway) = serve(Backend {
        provider: create_model_provider(
            ModelProviderInfo::create_openai_provider(Some(url.clone())),
            Some(auth.clone()),
        ),
        auth,
        factory: factory.clone(),
        api_transport: Default::default(),
        chatgpt_base_url: url.clone(),
        platform_base_url: url.clone(),
        auth_base_url: url.clone(),
        subscription_only: true,
        compression: false,
        agent_identity_policy: codex_login::AgentIdentityAuthPolicy::JwtOnly,
        siwc: Some(siwc.clone()),
    })
    .await;
    let send = || {
        client
            .post(format!("{gateway_url}/codex/responses"))
            .json(&json!({"model":"gpt-5.1","stream":true,"input":[]}))
            .send()
    };
    assert_eq!(send().await.unwrap().status(), 401);
    let sign_in = siwc.pending_sign_in().unwrap();
    // It signs in again with the client it already has.
    assert!(sign_in.contains("client_id=oaiapp_1"), "{sign_in}");
    // A login stored by `siwc import` ends that wait, and when it is refused too
    // the address is for its client.
    let import = async |access: &str| {
        let json = json!({"client_id":"oaiapp_2","access_token":access,"refresh_token":access});
        siwc.save(&Credential::import(&json.to_string()).unwrap())
            .await
            .unwrap();
    };
    import("new").await;
    assert_eq!(send().await.unwrap().status(), 200);
    assert_eq!(siwc.pending_sign_in(), None);
    import("dead").await;
    assert_eq!(send().await.unwrap().status(), 401);
    let sign_in = siwc.pending_sign_in().unwrap();
    assert!(sign_in.contains("client_id=oaiapp_2"), "{sign_in}");
    client
        .post(format!("{gateway_url}/siwc/callback"))
        .body(callback(&sign_in, "good"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let served = send().await.unwrap().error_for_status().unwrap();
    assert!(served.text().await.unwrap().contains("response.completed"));
    gateway.abort();
    upstream.abort();
}

#[tokio::test]
async fn siwc_requests_carry_only_what_pi_sends() {
    let received = Arc::new(Mutex::new(Vec::<(String, HeaderMap, Value)>::new()));
    let seen = received.clone();
    let completed = json!({"type":"response.completed","response":{"id":"r","object":"response",
        "status":"completed","output":[]}})
    .to_string();
    let upstream = Router::new().fallback(
        move |uri: Uri,
              headers: HeaderMap,
              ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
              body: Bytes| {
            let (seen, completed) = (seen.clone(), completed.clone());
            async move {
                let path = uri.path().to_owned();
                match ws {
                    Ok(ws) => ws.on_upgrade(move |mut socket| async move {
                        seen.lock()
                            .unwrap()
                            .push(("socket".into(), headers, Value::Null));
                        while let Some(Ok(Message::Text(text))) = socket.recv().await {
                            let frame = serde_json::from_str(&text).unwrap();
                            seen.lock()
                                .unwrap()
                                .push(("frame".into(), HeaderMap::new(), frame));
                            let reply = Message::Text(completed.clone().into());
                            socket.send(reply).await.unwrap();
                        }
                    }),
                    Err(_) => {
                        let body = match headers.get("content-encoding") {
                            Some(_) => zstd::decode_all(body.as_ref()).unwrap().into(),
                            None => body,
                        };
                        let body = serde_json::from_slice(&body).unwrap_or_default();
                        seen.lock().unwrap().push((path.clone(), headers, body));
                        if path == "/models" {
                            return respond(
                                StatusCode::OK,
                                "application/json",
                                r#"{"models":[]}"#.into(),
                            );
                        }
                        respond(
                            StatusCode::OK,
                            "text/event-stream",
                            format!("event: response.completed\ndata: {completed}\n\n"),
                        )
                    }
                }
            }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let home = tempfile::tempdir().unwrap();
    let mut siwc = Siwc::new(home.path());
    siwc.save(
        &Credential::import(
            r#"{"client_id":"oaiapp_1","access_token":"siwc","refresh_token":"refresh-1"}"#,
        )
        .unwrap(),
    )
    .await
    .unwrap();
    siwc.set_id_seed("5");
    let auth =
        AuthManager::from_auth_for_testing(CodexAuth::create_dummy_chatgpt_auth_for_testing());
    let (gateway_url, gateway) = serve(Backend {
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
        compression: true,
        agent_identity_policy: codex_login::AgentIdentityAuthPolicy::JwtOnly,
        siwc: Some(siwc),
    })
    .await;

    // Everything Codex sends, and an SDK's headers on top.
    let id = "01a2cc96-f4ef-73b8-bbc4-ed6e5e9ddd21";
    let mapped = "01a2cc96-f4ef-7193-9f2e-d111ff35e69c";
    let codex: HeaderMap = [
        ("user-agent", "codex_cli_rs/1"),
        ("originator", "codex_cli_rs"),
        ("version", "1"),
        ("session-id", id),
        ("thread-id", id),
        ("openai-beta", "responses_websockets=2026-02-06"),
        ("traceparent", "00-1-2-01"),
        ("tracestate", "a=b"),
        ("x-oai-attestation", "a"),
        ("x-codex-installation-id", "machine"),
        ("x-codex-turn-metadata", "{}"),
        ("x-codex-turn-state", "sticky"),
        ("x-codex-window-id", "w"),
        ("x-openai-subagent", "review"),
        ("x-openai-internal-codex-responses-lite", "true"),
        ("x-responsesapi-include-timing-metrics", "true"),
        ("x-stainless-lang", "js"),
    ]
    .into_iter()
    .map(|(name, value)| (name.parse().unwrap(), value.parse().unwrap()))
    .collect();
    // Items as Codex makes them, and as OpenAI does.
    let server = "rs_0b1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d1e2f3a4b";
    let input = json!([
        {"type":"message","id":format!("msg_{id}"),"role":"user",
            "content":[{"type":"input_text","text":"hi"}],
            "internal_chat_message_metadata_passthrough":{"turn_id":id}},
        {"type":"reasoning","id":server,"summary":[],"encrypted_content":"x"},
        {"type":"function_call","id":"fc_1","call_id":"call_1","name":"f","arguments":"{}"},
        {"type":"function_call_output","id":format!("fco_{id}"),"call_id":"call_1",
            "output":"ok"},
    ]);
    let mut sent = input.clone();
    sent[0]
        .as_object_mut()
        .unwrap()
        .remove("internal_chat_message_metadata_passthrough");
    sent[0]["id"] = format!("msg_{mapped}").into();
    sent[3]["id"] = format!("fco_{mapped}").into();
    let body = json!({"model":"gpt-5.1","stream":true,"input":input,"prompt_cache_key":id,
        "client_metadata":{"x-codex-installation-id":"machine",
            "ws_request_header_x_openai_internal_codex_responses_lite":"true"}});
    let client = reqwest::Client::new();
    let post = async |path: &str, headers: HeaderMap, body: &Value| {
        client
            .post(format!("{gateway_url}{path}"))
            .headers(headers)
            .json(body)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .bytes()
            .await
            .unwrap();
    };
    post("/codex/responses", codex.clone(), &body).await;
    // A client that names no session: the gateway makes one. The hosted search
    // keeps the request off Responses Lite, which the adapter sends otherwise.
    let model = codex_models_manager::bundled_models_response()
        .unwrap()
        .models[0]
        .slug
        .clone();
    post(
        "/v1/responses",
        HeaderMap::new(),
        &json!({"model":model,"stream":true,"tools":[{"type":"web_search"}],
            "input":[{"type":"message","id":format!("msg_{id}"),"role":"user","content":"hi",
                "internal_chat_message_metadata_passthrough":{"turn_id":id}}]}),
    )
    .await;
    client
        .get(format!("{gateway_url}/v1/models?client_version=1"))
        .headers(codex.clone())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let socket_url = format!("{}/codex/responses", gateway_url.replacen("http", "ws", 1));
    let mut handshake =
        tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(socket_url)
            .unwrap();
    handshake.headers_mut().extend(codex.clone());
    let (mut socket, _) = tokio_tungstenite::connect_async(handshake).await.unwrap();
    let mut frame = body.clone();
    frame["type"] = "response.create".into();
    socket.send(frame.to_string().into()).await.unwrap();
    socket.next().await.unwrap().unwrap();
    // What only the Codex login serves goes there as the client sent it.
    let mut refused = body.clone();
    refused["tools"] = json!([{"type":"image_generation"}]);
    post("/codex/responses", codex.clone(), &refused).await;

    let received = received.lock().unwrap();
    let names = |headers: &HeaderMap| {
        let mut names: Vec<_> = headers.keys().map(|name| name.as_str()).collect();
        names.sort();
        names.join(" ")
    };
    let pi = |headers: &HeaderMap| {
        assert_eq!(headers["authorization"], "Bearer siwc");
        assert_eq!(
            headers["user-agent"],
            "pi/1.12.0 (linux; node/v24.24.0; x64)"
        );
    };
    let [native, adapted, models, socket, frame, codex_login] = &received[..] else {
        panic!("{received:?}");
    };
    let posted = "accept accept-encoding authorization content-encoding content-length \
        content-type host session-id user-agent x-client-request-id";
    for (_, headers, _) in [native, adapted] {
        pi(headers);
        assert_eq!(names(headers), posted);
        assert_eq!(headers["content-encoding"], "zstd");
    }
    assert_eq!(native.1["session-id"], mapped);
    assert_eq!(native.1["x-client-request-id"], mapped);
    assert_eq!(native.2["prompt_cache_key"], mapped);
    assert_eq!(native.2["input"], sent);
    assert!(native.2.get("client_metadata").is_none(), "{}", native.2);
    let made = adapted.1["session-id"].to_str().unwrap();
    assert_eq!(made.as_bytes()[14], b'7', "{made}");
    assert_eq!(adapted.1["x-client-request-id"], made);
    assert_eq!(adapted.2["prompt_cache_key"], made);
    // Neither are the items the gateway adds.
    let added = adapted.2["input"].to_string();
    assert!(!added.contains("internal_chat_message_metadata"), "{added}");
    assert!(!added.contains(id), "{added}");
    assert!(added.contains(&format!("msg_{mapped}")), "{added}");
    assert_eq!(adapted.2["tools"][0]["type"], "web_search");
    assert!(adapted.2.get("client_metadata").is_none(), "{}", adapted.2);
    pi(&models.1);
    assert_eq!(
        names(&models.1),
        "accept accept-encoding authorization host session-id user-agent x-client-request-id"
    );
    pi(&socket.1);
    assert_eq!(
        names(&socket.1),
        "authorization connection host sec-websocket-extensions sec-websocket-key \
        sec-websocket-version session-id upgrade user-agent x-client-request-id"
    );
    assert_eq!(socket.1["session-id"], mapped);
    assert_eq!(frame.2["prompt_cache_key"], mapped);
    assert_eq!(frame.2["input"], sent);
    assert!(frame.2.get("client_metadata").is_none(), "{}", frame.2);
    let headers = &codex_login.1;
    assert_ne!(headers["authorization"], "Bearer siwc");
    for name in [
        "session-id",
        "thread-id",
        "x-codex-installation-id",
        "x-codex-turn-state",
    ] {
        assert_eq!(headers[name], codex[name], "{name}");
    }
    assert_ne!(
        headers["user-agent"],
        "pi/1.12.0 (linux; node/v24.24.0; x64)"
    );
    assert!(headers.contains_key("originator"));
    assert_eq!(codex_login.2["prompt_cache_key"], id);
    assert_eq!(codex_login.2["input"], input);
    assert_eq!(codex_login.2["client_metadata"], body["client_metadata"]);
    gateway.abort();
    upstream.abort();
}

async fn serve(backend: Backend) -> (String, tokio::task::JoinHandle<()>) {
    let app = router(Gateway {
        allow_restricted_api: false,
        max_request_bytes: 1024 * 1024,
        telemetry: None,
        backend,
        models: codex_models_manager::bundled_models_response()
            .unwrap()
            .models,
        key: None,
        concurrency: Arc::new(tokio::sync::Semaphore::new(4)),
        timeout: Duration::from_secs(5),
        transfers: None,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, task)
}
