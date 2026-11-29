//! Task-sharing client for the Rusty Bus agent message bus.
//!
//! Two modes, both speaking the bus wire protocol over WebSocket:
//!
//! - `task_sharing listen <topic>` — subscribe to a topic and print every
//!   message. When a message carries a `reply_to` topic (i.e. it arrived via
//!   the HTTP webhook gateway), publish an acknowledgement back so the
//!   suspended HTTP caller receives a response. This is the "worker" role.
//! - `task_sharing send <topic> <payload>` — fire-and-forget publish.
//!
//! Wire protocol (text frames): `SUBSCRIBE <topic>`, `UNSUBSCRIBE <topic>`,
//! `PUBLISH <topic> <payload>`. Inbound frames are JSON-encoded `Message`
//! values produced by the bus.

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;

/// Mirror of the bus's core message type.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Message {
    topic: String,
    payload: String,
    reply_to: Option<String>,
}

const DEFAULT_BUS_URL: &str = "ws://127.0.0.1:8090";

fn bus_url() -> String {
    std::env::var("RUSTY_BUS_URL").unwrap_or_else(|_| DEFAULT_BUS_URL.to_string())
}

fn usage() -> ! {
    eprintln!("usage: task_sharing listen <topic>");
    eprintln!("       task_sharing send <topic> <payload>");
    eprintln!("bus url comes from RUSTY_BUS_URL (default {DEFAULT_BUS_URL})");
    std::process::exit(2);
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let result = match args.get(1).map(String::as_str) {
        Some("listen") if args.len() >= 3 => listen(&args[2]).await,
        Some("send") if args.len() >= 4 => send(&args[2], &args[3]).await,
        _ => usage(),
    };
    if let Err(e) = result {
        eprintln!("task_sharing error: {e}");
        std::process::exit(1);
    }
}

/// Subscribe to `topic`, print inbound messages, and acknowledge any message
/// that expects a reply so webhook callers get their response.
async fn listen(topic: &str) -> Result<(), Box<dyn std::error::Error>> {
    let (ws, _) = connect_async(bus_url()).await?;
    let (mut tx, mut rx) = ws.split();

    tx.send(WsMessage::Text(format!("SUBSCRIBE {topic}"))).await?;
    println!("[task_sharing] listening on '{topic}' via {}", bus_url());

    while let Some(frame) = rx.next().await {
        let frame = frame?;
        let Ok(text) = frame.to_text() else { continue };
        let Ok(msg) = serde_json::from_str::<Message>(text) else {
            eprintln!("[task_sharing] unparseable frame: {text}");
            continue;
        };

        println!("[task_sharing] received on '{}': {}", msg.topic, msg.payload);

        if let Some(reply_topic) = msg.reply_to {
            let ack = format!("processed: {}", msg.payload);
            tx.send(WsMessage::Text(format!("PUBLISH {reply_topic} {ack}")))
                .await?;
            println!("[task_sharing] replied on '{reply_topic}'");
        }
    }
    Ok(())
}

/// Publish a single message to `topic` and disconnect.
async fn send(topic: &str, payload: &str) -> Result<(), Box<dyn std::error::Error>> {
    let (ws, _) = connect_async(bus_url()).await?;
    let (mut tx, _rx) = ws.split();
    tx.send(WsMessage::Text(format!("PUBLISH {topic} {payload}")))
        .await?;
    tx.close().await?;
    println!("[task_sharing] published to '{topic}'");
    Ok(())
}
