//! A connection-preserving relay. The caller's Codex parser consumes original messages.
use crate::{
    backend::{apply_effort_updates, refused_by_siwc},
    error::GatewayError,
    server::{
        Gateway, authorize, forward_request_headers, forward_response_headers, timeout_error,
    },
};
use axum::{
    extract::{
        OriginalUri, State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket},
    },
    http::{HeaderMap, StatusCode},
    response::Response,
};
use futures::{FutureExt, SinkExt, StreamExt, future::BoxFuture};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio_tungstenite::tungstenite::Message as Upstream;

pub async fn upgrade(
    State(gateway): State<Arc<Gateway>>,
    headers: HeaderMap,
    uri: OriginalUri,
    ws: WebSocketUpgrade,
) -> Result<Response, GatewayError> {
    authorize(&gateway, &headers)?;
    let telemetry = crate::telemetry::RequestTelemetry::new(gateway.telemetry.clone(), &headers);
    let headers = crate::headers::request_headers(&headers);
    let permit = gateway
        .concurrency
        .clone()
        .try_acquire_owned()
        .map_err(|_| GatewayError {
            upstream_response: None,
            status: StatusCode::TOO_MANY_REQUESTS,
            code: "gateway_busy",
            message: "gateway concurrency limit reached".into(),
        })?;
    // Resolve the upstream handshake before accepting the client so HTTP fallback still works.
    let (upstream, response_headers) = tokio::time::timeout(
        gateway.timeout,
        gateway
            .backend
            .connect_websocket(forward_request_headers(&headers)),
    )
    .await
    .map_err(|_| timeout_error())??;
    let idle = gateway.timeout;
    // A connection on Sign in with ChatGPT moves to the Codex login when a request needs it.
    let codex_headers = forward_request_headers(&headers);
    let codex = gateway.backend.siwc.is_some().then(|| {
        let gateway = gateway.clone();
        Box::new(move |refused| {
            let (gateway, headers) = (gateway.clone(), codex_headers.clone());
            async move {
                gateway
                    .backend
                    .connect_refused_websocket(headers, refused)
                    .await
            }
            .boxed()
        }) as CodexSwitch<codex_websocket_client::WebSocketConnection>
    });
    let public = uri.path().starts_with("/v1/");
    let session = headers
        .get("thread-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let mut response = ws
        .max_message_size(gateway.max_request_bytes)
        .max_frame_size(gateway.max_request_bytes)
        .on_upgrade(move |client| async move {
            let _permit = permit;
            relay_with_telemetry(
                client,
                upstream,
                idle,
                public,
                &gateway.models,
                &session,
                telemetry,
                codex,
            )
            .await;
        });
    response
        .headers_mut()
        .extend(forward_response_headers(&response_headers));
    Ok(response)
}

pub(crate) async fn relay<S, E>(
    client: WebSocket,
    upstream: S,
    idle: std::time::Duration,
    public: bool,
    models: &[codex_protocol::openai_models::ModelInfo],
    session: &str,
) where
    S: futures::Stream<Item = Result<Upstream, E>> + futures::Sink<Upstream> + Unpin,
{
    relay_with_telemetry(
        client,
        upstream,
        idle,
        public,
        models,
        session,
        crate::telemetry::RequestTelemetry::new(None, &HeaderMap::new()),
        None,
    )
    .await;
}

/// Opens the upstream that takes over a connection on the Codex login.
pub(crate) type CodexSwitch<S> =
    Box<dyn FnMut(&'static str) -> BoxFuture<'static, Result<S, GatewayError>> + Send>;

#[allow(clippy::too_many_arguments)]
pub(crate) async fn relay_with_telemetry<S, E>(
    mut client: WebSocket,
    mut upstream: S,
    idle: Duration,
    public: bool,
    models: &[codex_protocol::openai_models::ModelInfo],
    session: &str,
    telemetry: crate::telemetry::RequestTelemetry,
    mut codex: Option<CodexSwitch<S>>,
) where
    S: futures::Stream<Item = Result<Upstream, E>> + futures::Sink<Upstream> + Unpin,
{
    let mut usage = crate::telemetry::WebSocketUsage::new(telemetry);
    let mut accumulator = crate::output::OutputAccumulator::default();
    let mut efforts = EffortUpdates::default();
    loop {
        let step = async {
            tokio::select! {
                incoming = client.next() => {
                    let Some(Ok(message)) = incoming else { return false; };
                    let close = matches!(message, Message::Close(_));
                    let message = match message {
                        Message::Text(v) => {
                            let text=if public {
                                match adapt_public_request(v.as_str(),models,session) {
                                    Ok(text)=>text,
                                    Err(error)=> {
                                        let event=serde_json::json!({"type":"error","error":error.payload()["error"]});
                                        return client.send(Message::Text(event.to_string().into())).await.is_ok();
                                    }
                                }
                            } else { v.as_str().to_owned() };
                            if let Some(connect) = codex.as_mut() && let Some(refused) = refused_by_siwc(&text) {
                                match connect(refused).await {
                                    Ok(connected) => {
                                        upstream = connected;
                                        codex = None;
                                        // The new upstream has not seen the response this frame
                                        // continues. Codex answers this code by sending the whole
                                        // history.
                                        if continues_a_response(&text) {
                                            let event=serde_json::json!({"type":"error","status":400,"error":{"type":"invalid_request_error","code":"previous_response_not_found","message":"The connection moved to the Codex login; send the full history."}});
                                            return client.send(Message::Text(event.to_string().into())).await.is_ok();
                                        }
                                    }
                                    // Codex answers this close code by repeating the turn over
                                    // HTTP, where a caller that has several accounts can send it
                                    // to one with a Codex login.
                                    Err(error) if error.code == GatewayError::NO_CODEX_LOGIN => {
                                        let close = CloseFrame { code: 1009, reason: "this turn needs a Codex login; send it over HTTP".into() };
                                        let _ = client.send(Message::Close(Some(close))).await;
                                        return false;
                                    }
                                    Err(error) => {
                                        let event=serde_json::json!({"type":"error","status":error.status.as_u16(),"error":error.payload()["error"]});
                                        return client.send(Message::Text(event.to_string().into())).await.is_ok();
                                    }
                                }
                            }
                            // Still on Sign in with ChatGPT.
                            let text = if codex.is_some() { efforts.rewrite(text) } else { text };
                            usage.request(&text);
                            Upstream::Text(text.into())
                        },
                        Message::Binary(v) => Upstream::Binary(v),
                        // Each WebSocket library handles connection-local ping/pong itself.
                        Message::Ping(_) | Message::Pong(_) => return true,
                        Message::Close(v) => Upstream::Close(v.map(|f| tokio_tungstenite::tungstenite::protocol::CloseFrame { code: f.code.into(), reason: f.reason.as_str().to_owned().into() })),
                    };
                    upstream.send(message).await.is_ok() && !close
                }
                incoming = upstream.next() => {
                    let Some(Ok(message)) = incoming else { return false; };
                    let close = matches!(message, Upstream::Close(_));
                    let message = match message {
                        Upstream::Text(v) => {
                            let received_at = std::time::Instant::now();
                            let mut text = v.as_str().to_owned();
                            if let Ok(event) = serde_json::from_str::<serde_json::Value>(&text) {
                                usage.observe_at(&event, received_at);
                                efforts.observe(&event);
                            }
                            if public && let Ok(mut event) = serde_json::from_str::<serde_json::Value>(&text) && accumulator.observe(&mut event) { text = event.to_string(); }
                            Message::Text(text.into())
                        },
                        Upstream::Binary(v) => Message::Binary(v),
                        Upstream::Ping(v) => { return upstream.send(Upstream::Pong(v)).await.is_ok(); }
                        Upstream::Pong(_) | Upstream::Frame(_) => return true,
                        Upstream::Close(v) => Message::Close(v.map(|f| CloseFrame { code: f.code.into(), reason: f.reason.as_str().to_owned().into() })),
                    };
                    client.send(message).await.is_ok() && !close
                }
            }
        };
        match tokio::time::timeout(idle, step).await {
            Ok(true) => {}
            Ok(false) => break,
            Err(_) => {
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    client.send(Message::Close(Some(CloseFrame {
                        code: 1011,
                        reason: "gateway idle timeout".into(),
                    }))),
                )
                .await;
                break;
            }
        }
    }
}

/// [`apply_effort_updates`] across the frames of a socket. Codex leaves
/// `reasoning.effort` at what the conversation began with, and a frame that
/// continues a response carries no earlier items, so the effort of a rewritten
/// request is kept for the frames that continue its response.
#[derive(Default)]
struct EffortUpdates {
    /// By `stream_id`, until the response of the request has an id.
    pending: HashMap<Option<String>, String>,
    /// By response id.
    answered: HashMap<String, String>,
}

impl EffortUpdates {
    fn rewrite(&mut self, text: String) -> String {
        if self.pending.is_empty()
            && self.answered.is_empty()
            && !text.contains("\"configuration_update\"")
        {
            return text;
        }
        let Ok(mut frame) = serde_json::from_str::<serde_json::Value>(&text) else {
            return text;
        };
        if frame["type"] != "response.create" {
            return text;
        }
        let lane = frame["stream_id"].as_str().map(str::to_owned);
        let inherited = frame["previous_response_id"]
            .as_str()
            .and_then(|id| self.answered.get(id))
            .cloned();
        match apply_effort_updates(&mut frame, inherited) {
            Some(effort) => {
                self.pending.insert(lane, effort);
                frame.to_string()
            }
            None => {
                self.pending.remove(&lane);
                text
            }
        }
    }

    fn observe(&mut self, event: &serde_json::Value) {
        if event["type"] == "response.created"
            && let Some(id) = event["response"]["id"].as_str()
            && let Some(effort) = self
                .pending
                .remove(&event["stream_id"].as_str().map(str::to_owned))
        {
            self.answered.insert(id.to_owned(), effort);
        }
    }
}

fn continues_a_response(frame: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(frame)
        .is_ok_and(|frame| frame["previous_response_id"].is_string())
}

fn adapt_public_request(
    text: &str,
    models: &[codex_protocol::openai_models::ModelInfo],
    session: &str,
) -> Result<String, GatewayError> {
    use codex_api::{ResponseCreateWsRequest, ResponsesWsRequest};
    use serde_json::{Value, json};
    let mut value: Value =
        serde_json::from_str(text).map_err(|e| GatewayError::invalid(e.to_string()))?;
    // A fully prepared Codex frame uses stream:true. Preserve it byte-for-byte.
    // Other event types (cancel/steer/etc.) belong to the upstream protocol.
    if value["type"] != "response.create" || value["stream"] == true {
        return Ok(text.to_owned());
    }
    let object = value
        .as_object_mut()
        .ok_or_else(|| GatewayError::invalid("expected response.create object"))?;
    object.remove("type");
    let previous = object.remove("previous_response_id");
    let generate = object.remove("generate");
    let lane = object.remove("stream_id");
    let metadata = object.remove("client_metadata");
    object.insert("stream".into(), json!(true));
    let input: crate::request::CreateResponse =
        serde_json::from_value(value).map_err(|e| GatewayError::invalid(e.to_string()))?;
    let model = models
        .iter()
        .find(|m| m.slug == input.model)
        .ok_or_else(|| GatewayError::invalid("model is absent from the gateway model catalog"))?;
    let lite = input.uses_responses_lite(model);
    let request = input.into_codex(model, session)?;
    let mut wire = ResponseCreateWsRequest::from(&request);
    if let Some(previous) = previous {
        wire.previous_response_id = Some(
            previous
                .as_str()
                .ok_or_else(|| GatewayError::invalid("previous_response_id must be a string"))?
                .to_owned(),
        );
    }
    if let Some(generate) = generate {
        wire.generate = Some(
            generate
                .as_bool()
                .ok_or_else(|| GatewayError::invalid("generate must be a boolean"))?,
        );
    }
    if let Some(metadata) = metadata {
        wire.client_metadata = Some(
            serde_json::from_value(metadata)
                .map_err(|e| GatewayError::invalid(format!("invalid client_metadata: {e}")))?,
        );
    }
    if lite {
        wire.client_metadata.get_or_insert_default().insert(
            "ws_request_header_x_openai_internal_codex_responses_lite".into(),
            "true".into(),
        );
    }
    let mut value = serde_json::to_value(ResponsesWsRequest::ResponseCreate(wire))
        .map_err(GatewayError::internal)?;
    if let Some(lane) = lane {
        value["stream_id"] = lane;
    }
    Ok(value.to_string())
}
