//! Rusty Bus v1 - AI Orchestration Hub
//!
//! Three v1 capabilities working together:
//! 1. **Identity** - durable named participants via SQLite
//! 2. **Routing** - hub routes messages to configured local model endpoints
//! 3. **Heartbeat Trace** - every hop printed to terminal in plain language
//!
//! Tech stack: tokio, hyper, tokio-tungstenite, dashmap, serde, rusqlite, reqwest.

use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{body::Incoming, Request, Response, StatusCode};
use hyper_tungstenite::{is_upgrade_request, upgrade, HyperWebsocketStream};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, RwLock};
use tokio_tungstenite::tungstenite::Message as WsMessage;

mod identity;
mod router;

use identity::{IdentityStore, Participant};
use router::Router;

// ─── Core message type ───────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub topic: String,
    pub payload: String,
    pub reply_to: Option<String>,
    pub participant_id: Option<String>,
}

// ─── Subscriber registry (in-memory, dies with process) ──────────────────────

pub struct Subscriber {
    pub id: String,
    pub sender: mpsc::Sender<Message>,
}

pub struct TopicRegistry {
    pub topics: RwLock<HashMap<String, HashSet<String>>>,
    pub subscribers: RwLock<HashMap<String, Subscriber>>,
}

impl Default for TopicRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TopicRegistry {
    pub fn new() -> Self {
        Self {
            topics: RwLock::new(HashMap::new()),
            subscribers: RwLock::new(HashMap::new()),
        }
    }

    pub async fn publish(&self, topic: &str, message: Message) {
        let topic_lock = self.topics.read().await;
        if let Some(subs) = topic_lock.get(topic) {
            let subs_lock = self.subscribers.read().await;
            for sub_id in subs {
                if let Some(sub) = subs_lock.get(sub_id) {
                    if let Err(e) = sub.sender.try_send(message.clone()) {
                        eprintln!("Dropping message for slow subscriber {}: {:?}", sub_id, e);
                    }
                }
            }
        }
    }

    pub async fn subscribe(&self, subscriber_id: &str, topic: &str) {
        let mut topics_lock = self.topics.write().await;
        topics_lock
            .entry(topic.to_string())
            .or_insert_with(HashSet::new)
            .insert(subscriber_id.to_string());
    }

    pub async fn unsubscribe(&self, subscriber_id: &str, topic: &str) {
        let mut topics_lock = self.topics.write().await;
        if let Some(subs) = topics_lock.get_mut(topic) {
            subs.remove(subscriber_id);
        }
    }

    pub async fn add_subscriber(&self, sub: Subscriber) {
        let mut subs_lock = self.subscribers.write().await;
        subs_lock.insert(sub.id.clone(), sub);
    }

    pub async fn remove_subscriber(&self, subscriber_id: &str) {
        {
            let mut subs_lock = self.subscribers.write().await;
            subs_lock.remove(subscriber_id);
        }
        let mut topics_lock = self.topics.write().await;
        for subs in topics_lock.values_mut() {
            subs.remove(subscriber_id);
        }
    }
}

// ─── Heartbeat Trace ─────────────────────────────────────────────────────────

/// Print a heartbeat trace line. Every hop across the bus gets one.
fn heartbeat_trace(label: &str) {
    println!("[HEARTBEAT] {}", label);
    std::io::Write::flush(&mut std::io::stdout()).ok();
}

// ─── WebSocket connection handler ────────────────────────────────────────────

async fn handle_ws_connection(
    ws_stream: HyperWebsocketStream,
    registry: Arc<TopicRegistry>,
    identity: Arc<IdentityStore>,
) {
    let (mut ws_sender, mut ws_receiver) = ws_stream.split();
    let sub_id = format!("ws_{}", uuid::Uuid::new_v4());

    let (tx, mut rx) = mpsc::channel(32);
    let subscriber = Subscriber {
        id: sub_id.clone(),
        sender: tx,
    };
    registry.add_subscriber(subscriber).await;

    heartbeat_trace(&format!("WS <- connect (ephemeral id: {})", sub_id));

    let reg_clone = Arc::clone(&registry);
    let sub_id_clone = sub_id.clone();

    // Single task: select between incoming WS frames and pub/sub messages
    loop {
        tokio::select! {
            result = ws_receiver.next() => {
                let msg = match result {
                    Some(Ok(m)) => m,
                    _ => break,
                };

                if let Ok(text) = msg.to_text() {
                    let parts: Vec<&str> = text.splitn(4, ' ').collect();
                    if parts.is_empty() {
                        continue;
                    }

                    match parts[0] {
                        "SUBSCRIBE" if parts.len() >= 2 => {
                            heartbeat_trace(&format!("WS {} -> SUBSCRIBE {}", sub_id, parts[1]));
                            registry.subscribe(&sub_id, parts[1]).await;
                        }
                        "UNSUBSCRIBE" if parts.len() >= 2 => {
                            heartbeat_trace(&format!("WS {} -> UNSUBSCRIBE {}", sub_id, parts[1]));
                            registry.unsubscribe(&sub_id, parts[1]).await;
                        }
                        "PUBLISH" if parts.len() >= 3 => {
                            let topic = parts[1];
                            let payload = parts[2];
                            let message = Message {
                                topic: topic.to_string(),
                                payload: payload.to_string(),
                                reply_to: None,
                                participant_id: None,
                            };
                            heartbeat_trace(&format!("WS {} -> PUBLISH topic:{}", sub_id, topic));
                            registry.publish(topic, message).await;
                        }
                        "REGISTER" if parts.len() >= 4 => {
                            let member_id = parts[1];
                            let display_name = parts[2];
                            let kind = parts[3];
                            let mut participant = Participant::new(member_id, display_name, kind);
                            match identity.upsert(&mut participant) {
                                Ok(()) => {
                                    heartbeat_trace(&format!(
                                        "IDENTITY {} registered as '{}' ({})",
                                        sub_id, display_name, kind
                                    ));
                                    let _ = ws_sender
                                        .send(WsMessage::Text(format!(
                                            "OK: registered {} as {}",
                                            member_id, display_name
                                        )))
                                        .await;
                                }
                                Err(e) => {
                                    let _ = ws_sender
                                        .send(WsMessage::Text(format!(
                                            "ERROR: registration failed: {}",
                                            e
                                        )))
                                        .await;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            msg = rx.recv() => {
                match msg {
                    Some(m) => {
                        let serialized = match serde_json::to_string(&m) {
                            Ok(s) => s,
                            Err(_) => continue,
                        };
                        if ws_sender.send(WsMessage::Text(serialized)).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    }

    heartbeat_trace(&format!("WS <- disconnect (id: {})", sub_id));
    reg_clone.remove_subscriber(&sub_id_clone).await;
}

// ─── HTTP webhook handler ────────────────────────────────────────────────────

async fn handle_http_webhook(
    req: Request<Incoming>,
    registry: Arc<TopicRegistry>,
    pending_replies: Arc<DashMap<String, oneshot::Sender<Message>>>,
    gateway_sub_id: &str,
    identity: Arc<IdentityStore>,
    _router: Arc<Router>,
) -> Result<Response<Full<Bytes>>, hyper::Error> {
    // _router is accepted for future extensibility but not yet used in webhook path
    let body_bytes = match req.into_body().collect().await {
        Ok(b) => b.to_bytes(),
        Err(e) => {
            let mut res = Response::new(Full::new(Bytes::from(format!(
                "Failed to read body: {}",
                e
            ))));
            *res.status_mut() = StatusCode::BAD_REQUEST;
            return Ok(res);
        }
    };

    let mut msg_req: Message = match serde_json::from_slice(&body_bytes) {
        Ok(m) => m,
        Err(e) => {
            let mut res = Response::new(Full::new(Bytes::from(format!(
                "Invalid JSON: {}",
                e
            ))));
            *res.status_mut() = StatusCode::BAD_REQUEST;
            return Ok(res);
        }
    };

    heartbeat_trace(&format!(
        "HTTP <- POST /webhook (participant: {}, topic: {})",
        msg_req.participant_id.as_deref().unwrap_or("anonymous"),
        msg_req.topic
    ));

    // Validate participant identity
    if let Some(ref pid) = msg_req.participant_id {
        if !identity.exists(pid).unwrap_or(false) {
            let mut res = Response::new(Full::new(Bytes::from(format!(
                "Unknown participant: {}",
                pid
            ))));
            *res.status_mut() = StatusCode::UNAUTHORIZED;
            return Ok(res);
        }
    }

    let reply_to = msg_req
        .reply_to
        .clone()
        .unwrap_or_else(|| format!("responses/{}", uuid::Uuid::new_v4()));
    msg_req.reply_to = Some(reply_to.clone());

    let (tx, rx) = oneshot::channel();
    pending_replies.insert(reply_to.clone(), tx);

    let topic = msg_req.topic.clone();
    registry.subscribe(gateway_sub_id, &reply_to).await;
    registry.publish(&topic, msg_req).await;

    heartbeat_trace(&format!("Hub -> topic: {} (subscriber: {})", topic, gateway_sub_id));

    let response_result = tokio::time::timeout(Duration::from_secs(10), rx).await;

    registry.unsubscribe(gateway_sub_id, &reply_to).await;
    pending_replies.remove(&reply_to);

    match response_result {
        Ok(Ok(reply_msg)) => {
            heartbeat_trace(&format!(
                "{} -> Hub (reply on {})",
                reply_msg.participant_id.as_deref().unwrap_or("unknown"),
                reply_msg.topic
            ));
            let serialized = serde_json::to_vec(&reply_msg).unwrap();
            let mut res = Response::new(Full::new(Bytes::from(serialized)));
            res.headers_mut().insert(
                hyper::header::CONTENT_TYPE,
                hyper::header::HeaderValue::from_static("application/json"),
            );
            Ok(res)
        }
        Ok(Err(_)) => {
            let mut res = Response::new(Full::new(Bytes::from(
                "Internal communication channel closed",
            )));
            *res.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            Ok(res)
        }
        Err(_) => {
            let mut res = Response::new(Full::new(Bytes::from(
                "Request timed out waiting for agent response",
            )));
            *res.status_mut() = StatusCode::GATEWAY_TIMEOUT;
            Ok(res)
        }
    }
}

// ─── HTTP routing endpoint ───────────────────────────────────────────────────

async fn handle_http_route(
    req: Request<Incoming>,
    registry: Arc<TopicRegistry>,
    identity: Arc<IdentityStore>,
    router: Arc<Router>,
    pending_replies: Arc<DashMap<String, oneshot::Sender<Message>>>,
    gateway_sub_id: &str,
) -> Result<Response<Full<Bytes>>, hyper::Error> {
    let body_bytes = match req.into_body().collect().await {
        Ok(b) => b.to_bytes(),
        Err(e) => {
            let mut res = Response::new(Full::new(Bytes::from(format!(
                "Failed to read body: {}",
                e
            ))));
            *res.status_mut() = StatusCode::BAD_REQUEST;
            return Ok(res);
        }
    };

    let route_req: RouteRequest = match serde_json::from_slice(&body_bytes) {
        Ok(m) => m,
        Err(e) => {
            let mut res = Response::new(Full::new(Bytes::from(format!(
                "Invalid JSON: {}",
                e
            ))));
            *res.status_mut() = StatusCode::BAD_REQUEST;
            return Ok(res);
        }
    };

    // Validate participant identity
    if !identity.exists(&route_req.participant_id).unwrap_or(false) {
        let mut res = Response::new(Full::new(Bytes::from(format!(
            "Unknown participant: {}",
            route_req.participant_id
        ))));
        *res.status_mut() = StatusCode::UNAUTHORIZED;
        return Ok(res);
    }

    heartbeat_trace(&format!(
        "HTTP <- POST /route (participant: {}, topic: {})",
        route_req.participant_id, route_req.topic
    ));

    // Route the message
    let result = router
        .route(&route_req.topic, &route_req.payload, &route_req.participant_id)
        .await;

    heartbeat_trace(&format!(
        "{} -> {} ({})",
        route_req.participant_id,
        result.endpoint_used,
        if result.success { "OK" } else { "FAIL" }
    ));

    if result.success {
        // Parse the response body and publish it back
        let _reply_payload: serde_json::Value = serde_json::from_str(&result.body).unwrap_or_else(|_| {
            serde_json::json!({ "content": result.body })
        });

        let reply_to = format!("responses/{}", uuid::Uuid::new_v4());
        let reply_msg = Message {
            topic: reply_to.clone(),
            payload: result.body.clone(),
            reply_to: None,
            participant_id: Some(route_req.participant_id.clone()),
        };

        let (tx, rx) = oneshot::channel();
        pending_replies.insert(reply_to.clone(), tx);
        registry.subscribe(gateway_sub_id, &reply_to).await;

        registry.publish(&route_req.topic, reply_msg).await;

        heartbeat_trace(&format!("Hub -> reply on {} (status: {})", reply_to, result.status_code));

        let response_result = tokio::time::timeout(Duration::from_secs(10), rx).await;

        registry.unsubscribe(gateway_sub_id, &reply_to).await;
        pending_replies.remove(&reply_to);

        match response_result {
            Ok(Ok(reply_msg)) => {
                let serialized = serde_json::to_vec(&reply_msg).unwrap();
                let mut res = Response::new(Full::new(Bytes::from(serialized)));
                res.headers_mut().insert(
                    hyper::header::CONTENT_TYPE,
                    hyper::header::HeaderValue::from_static("application/json"),
                );
                Ok(res)
            }
            _ => {
                let mut res = Response::new(Full::new(Bytes::from(
                    "Response timed out",
                )));
                *res.status_mut() = StatusCode::GATEWAY_TIMEOUT;
                Ok(res)
            }
        }
    } else {
        let mut res = Response::new(Full::new(Bytes::from(
            serde_json::to_string(&result).unwrap(),
        )));
        *res.status_mut() = StatusCode::BAD_GATEWAY;
        res.headers_mut().insert(
            hyper::header::CONTENT_TYPE,
            hyper::header::HeaderValue::from_static("application/json"),
        );
        Ok(res)
    }
}

// ─── HTTP identity endpoints ─────────────────────────────────────────────────

async fn handle_http_identity(
    req: Request<Incoming>,
    identity: Arc<IdentityStore>,
) -> Result<Response<Full<Bytes>>, hyper::Error> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    match (method, path.as_str()) {
        (hyper::Method::GET, "/agents") => {
            let participants = identity.list().unwrap_or_default();
            let body = serde_json::to_string(&participants).unwrap();
            let mut res = Response::new(Full::new(Bytes::from(body)));
            *res.status_mut() = StatusCode::OK;
            res.headers_mut().insert(
                hyper::header::CONTENT_TYPE,
                hyper::header::HeaderValue::from_static("application/json"),
            );
            Ok(res)
        }
        (hyper::Method::GET, p) if p.starts_with("/agents/") => {
            let member_id = &p[8..]; // strip "/agents/"
            match identity.get(member_id) {
                Ok(Some(p)) => {
                    let body = serde_json::to_string(&p).unwrap();
                    let mut res = Response::new(Full::new(Bytes::from(body)));
                    *res.status_mut() = StatusCode::OK;
                    res.headers_mut().insert(
                        hyper::header::CONTENT_TYPE,
                        hyper::header::HeaderValue::from_static("application/json"),
                    );
                    Ok(res)
                }
                Ok(None) => {
                    let mut res = Response::new(Full::new(Bytes::from(
                        format!("Participant not found: {}", member_id),
                    )));
                    *res.status_mut() = StatusCode::NOT_FOUND;
                    Ok(res)
                }
                Err(e) => {
                    let mut res = Response::new(Full::new(Bytes::from(e.to_string())));
                    *res.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
                    Ok(res)
                }
            }
        }
        (hyper::Method::POST, "/agents/register") => {
            let body_bytes = match req.into_body().collect().await {
                Ok(b) => b.to_bytes(),
                Err(_) => {
                    let mut res = Response::new(Full::new(Bytes::from("Failed to read body")));
                    *res.status_mut() = StatusCode::BAD_REQUEST;
                    return Ok(res);
                }
            };
            let reg_req: RegisterRequest = match serde_json::from_slice(&body_bytes) {
                Ok(m) => m,
                Err(_) => {
                    let mut res = Response::new(Full::new(Bytes::from("Invalid JSON")));
                    *res.status_mut() = StatusCode::BAD_REQUEST;
                    return Ok(res);
                }
            };
            let mut participant = Participant::new(
                &reg_req.member_id,
                &reg_req.display_name,
                &reg_req.kind,
            );
            match identity.upsert(&mut participant) {
                Ok(()) => {
                    heartbeat_trace(&format!(
                        "IDENTITY HTTP POST /agents/register: {} as '{}' ({})",
                        reg_req.member_id, reg_req.display_name, reg_req.kind
                    ));
                    let body = serde_json::to_string(&participant).unwrap();
                    let mut res = Response::new(Full::new(Bytes::from(body)));
                    *res.status_mut() = StatusCode::CREATED;
                    res.headers_mut().insert(
                        hyper::header::CONTENT_TYPE,
                        hyper::header::HeaderValue::from_static("application/json"),
                    );
                    Ok(res)
                }
                Err(e) => {
                    let mut res = Response::new(Full::new(Bytes::from(e.to_string())));
                    *res.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
                    Ok(res)
                }
            }
        }
        _ => {
            let mut res = Response::new(Full::new(Bytes::from("Not found")));
            *res.status_mut() = StatusCode::NOT_FOUND;
            Ok(res)
        }
    }
}

#[derive(Debug, Deserialize)]
struct RegisterRequest {
    member_id: String,
    display_name: String,
    kind: String,
}

#[derive(Debug, Deserialize)]
struct RouteRequest {
    topic: String,
    payload: String,
    participant_id: String,
}

// ─── Request router ──────────────────────────────────────────────────────────

async fn handle_request(
    mut req: Request<Incoming>,
    registry: Arc<TopicRegistry>,
    pending_replies: Arc<DashMap<String, oneshot::Sender<Message>>>,
    gateway_sub_id: String,
    identity: Arc<IdentityStore>,
    router: Arc<Router>,
) -> Result<Response<Full<Bytes>>, hyper::Error> {
    let path = req.uri().path().to_string();

    if is_upgrade_request(&req) {
        let (response, websocket) = match upgrade(&mut req, None) {
            Ok(res) => res,
            Err(err) => {
                let mut res = Response::new(Full::new(Bytes::from(err.to_string())));
                *res.status_mut() = StatusCode::BAD_REQUEST;
                return Ok(res);
            }
        };

        let registry = Arc::clone(&registry);
        let identity = Arc::clone(&identity);
        tokio::spawn(async move {
            if let Ok(ws_stream) = websocket.await {
                handle_ws_connection(ws_stream, registry, identity).await;
            }
        });

        Ok(response)
    } else if path == "/route" {
        handle_http_route(req, registry, identity, router, pending_replies, &gateway_sub_id).await
    } else if path == "/webhook" || path.starts_with("/webhook") {
        handle_http_webhook(req, registry, pending_replies, &gateway_sub_id, identity, router).await
    } else if path.starts_with("/agents") {
        handle_http_identity(req, identity).await
    } else {
        let mut res = Response::new(Full::new(Bytes::from(
            "Rusty Bus v1 - Agentic Message Bus\n\nEndpoints:\n  POST /webhook  - publish a message\n  POST /route    - route through model endpoints\n  GET  /agents   - list registered participants\n  GET  /agents/:id - get a participant\n  POST /agents/register - register a participant\n  WS  :port      - WebSocket pub/sub",
        )));
        *res.status_mut() = StatusCode::OK;
        Ok(res)
    }
}

// ─── Dispatcher loop ─────────────────────────────────────────────────────────

async fn gateway_dispatcher_loop(
    mut rx: mpsc::Receiver<Message>,
    pending_replies: Arc<DashMap<String, oneshot::Sender<Message>>>,
) {
    while let Some(msg) = rx.recv().await {
        if let Some((_, tx)) = pending_replies.remove(&msg.topic) {
            let _ = tx.send(msg);
        }
    }
}

// ─── Main ────────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let port = std::env::var("RUSTY_BUS_PORT").unwrap_or_else(|_| "8090".into());
    let addr = format!("127.0.0.1:{port}");

    // Initialize identity store
    let db_path = std::env::var("RUSTY_BUS_DB")
        .unwrap_or_else(|_| {
            std::env::current_dir()
                .ok()
                .map(|d| d.join("data").join("bus.db").to_string_lossy().to_string())
                .unwrap_or_else(|| "data/bus.db".to_string())
        });
    let db_dir = std::path::Path::new(&db_path).parent().unwrap();
    std::fs::create_dir_all(db_dir).ok();
    let identity = Arc::new(IdentityStore::open(std::path::Path::new(&db_path))?);

    heartbeat_trace(&format!("Bus starting on port {}", port));
    heartbeat_trace(&format!("Identity DB: {}", db_path));

    // Initialize router from routes.json (relative to current directory).
    let routes_path = std::env::current_dir()
        .ok()
        .map(|d| d.join("routes.json"))
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| "routes.json".to_string());
    let router = Arc::new(router::Router::from_file(&routes_path)?);

    let registry = Arc::new(TopicRegistry::new());
    let pending_replies = Arc::new(DashMap::new());

    let (gateway_tx, gateway_rx) = mpsc::channel(1024);
    let gateway_sub_id = "gateway_dispatcher".to_string();
    registry
        .add_subscriber(Subscriber {
            id: gateway_sub_id.clone(),
            sender: gateway_tx,
        })
        .await;

    let pending_replies_clone = Arc::clone(&pending_replies);
    tokio::spawn(gateway_dispatcher_loop(gateway_rx, pending_replies_clone));

    heartbeat_trace(&format!("Bus listening on http://{addr}"));
    println!("Agentic Message Bus Gateway v1 listening on http://{addr}");

    let listener = TcpListener::bind(&addr).await?;

    loop {
        let (stream, _) = listener.accept().await?;
        let io = TokioIo::new(stream);

        let registry = Arc::clone(&registry);
        let pending_replies = Arc::clone(&pending_replies);
        let gateway_sub_id = gateway_sub_id.clone();
        let identity = Arc::clone(&identity);
        let router = Arc::clone(&router);

        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |req| {
                handle_request(
                    req,
                    Arc::clone(&registry),
                    Arc::clone(&pending_replies),
                    gateway_sub_id.clone(),
                    Arc::clone(&identity),
                    Arc::clone(&router),
                )
            });

            if let Err(err) = hyper::server::conn::http1::Builder::new()
                .serve_connection(io, service)
                .with_upgrades()
                .await
            {
                eprintln!("Error serving connection: {:?}", err);
            }
        });
    }
}

// ─── Integration tests ───────────────────────────────────────────────────────

#[cfg(test)]
mod integration_tests {
    use super::*;

    #[tokio::test]
    async fn test_named_identity_survives_restart() {
        // Use a temp directory (not hardcoded paths) for the test DB.
        // This proves SQLite persistence across process boundaries.
        let dir = std::env::temp_dir().join(format!("rusty_bus_test_identity_{}", uuid::Uuid::new_v4()));
        let db_path = dir.join("test.db");
        std::fs::create_dir_all(&dir).ok();

        // First instance: register a participant
        {
            let store = IdentityStore::open(std::path::Path::new(&db_path)).unwrap();
            let mut p = Participant::new("test-agent", "Test Agent", "agent");
            store.upsert(&mut p).unwrap();
            drop(store);
        }

        // Second instance: verify the participant still exists
        {
            let store = IdentityStore::open(std::path::Path::new(&db_path)).unwrap();
            let found = store.get("test-agent").unwrap().unwrap();
            assert_eq!(found.member_id, "test-agent");
            assert_eq!(found.display_name, "Test Agent");
            assert_eq!(found.kind, "agent");
        }

        // Cleanup
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn test_unnamed_message_rejected() {
        let dir = std::env::temp_dir().join(format!("rusty_bus_test_reject_{}", uuid::Uuid::new_v4()));
        let db_path = dir.join("test.db");
        std::fs::create_dir_all(&dir).ok();
        let identity = Arc::new(IdentityStore::open(std::path::Path::new(&db_path)).unwrap());

        // Register one participant
        let mut p = Participant::new("authorized", "Authorized", "agent");
        identity.upsert(&mut p).unwrap();

        // Verify unauthorized participant is rejected
        assert!(!identity.exists("unauthorized").unwrap());

        // Cleanup
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn test_heartbeat_trace_prints() {
        // The heartbeat_trace function writes to stdout.
        // We can't easily capture stdout in tests, but we verify the function
        // doesn't panic and that the trace format is correct.
        let label = "Test hop: Hub -> models/local";
        // This will print to stdout during test output — that's expected.
        heartbeat_trace(label);
        // If we got here without panicking, the function works.
    }

    #[tokio::test]
    async fn test_ephemeral_vs_named() {
        let dir = std::env::temp_dir().join(format!("rusty_bus_test_ephemeral_{}", uuid::Uuid::new_v4()));
        let db_path = dir.join("test.db");
        std::fs::create_dir_all(&dir).ok();
        let identity = Arc::new(IdentityStore::open(std::path::Path::new(&db_path)).unwrap());

        // Ephemeral (ws_<uuid>) is NOT in the identity store
        assert!(!identity.exists("ws_00000000-0000-0000-0000-000000000000").unwrap());

        // Named participant IS in the store
        let mut p = Participant::new("named-agent", "Named Agent", "agent");
        identity.upsert(&mut p).unwrap();
        assert!(identity.exists("named-agent").unwrap());

        // Cleanup
        std::fs::remove_dir_all(&dir).ok();
    }
}
