//! PubSub-клиент Twitch на Rust: живой прогресс дропов и статусы эфиров вместо частого опроса.
//! Запускается как отдельный sidecar-процесс из `dropforge-tauri` (`miner.rs`) и общается с ним
//! через JSON-строки в stdout (токен передаётся первой строкой в stdin).
//!
//!   dropforge-pubsub-svc --stdin-token --user <id> [--topics a,b] [--seconds 20] [--exit-on-stdin-close]
//!
//! Подключается к `wss://pubsub-edge.twitch.tv/v1`, слушает `user-drop-events.<id>` и доп. топики,
//! поддерживает соединение через PING/PONG и печатает события строками JSON.

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

const PUBSUB_URL: &str = "wss://pubsub-edge.twitch.tv/v1";
/// Интервал keepalive-пингов: 25 с держит живыми NAT/VPN-соединения и укладывается в лимиты Twitch PubSub.
const PING_EVERY: Duration = Duration::from_secs(25);

/// Строка события сразу уходит читателю: stdout в пайпе буферизуется блоками.
fn emit(value: &Value) {
    use std::io::Write;
    println!("{value}");
    let _ = std::io::stdout().flush();
}

/// Выходим, когда родитель закрыл stdin: так сервис не живёт после приложения.
fn watch_parent() {
    std::thread::spawn(|| {
        use std::io::Read;
        let mut buffer = [0u8; 1];
        let mut stdin = std::io::stdin();
        loop {
            match stdin.read(&mut buffer) {
                Ok(0) | Err(_) => std::process::exit(0),
                Ok(_) => {}
            }
        }
    });
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // rustls без явного провайдера паникует: выбираем ring
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("install rustls provider");

    let args: Vec<String> = std::env::args().skip(1).collect();
    let exit_on_close = args.iter().any(|arg| arg == "--exit-on-stdin-close");
    let value_of = |name: &str| -> Option<String> {
        args.iter()
            .position(|arg| arg == name)
            .and_then(|index| args.get(index + 1))
            .cloned()
    };

    // токен приходит только первой строкой stdin: аргументы командной строки видны другим процессам
    let mut token = String::new();
    if args.iter().any(|arg| arg == "--stdin-token") {
        use std::io::BufRead;
        let mut line = String::new();
        if std::io::stdin().lock().read_line(&mut line).is_ok() {
            token = line.trim().to_string();
        }
    }
    if exit_on_close {
        watch_parent();
    }
    let user = value_of("--user").unwrap_or_default();
    let seconds: u64 = value_of("--seconds")
        .and_then(|value| value.parse().ok())
        .unwrap_or(20);

    let (socket, _) = connect_async(PUBSUB_URL).await?;
    let (mut sink, mut stream) = socket.split();

    let extra = value_of("--topics").unwrap_or_default();
    let mut topics = if user.is_empty() {
        Vec::new()
    } else {
        vec![format!("user-drop-events.{user}")]
    };
    for topic in extra.split(',').map(str::trim).filter(|topic| !topic.is_empty()) {
        if !topics.iter().any(|item| item == topic) {
            topics.push(topic.to_string());
        }
    }

    let nonce = format!("dropforge-{}", std::process::id());
    if !topics.is_empty() {
        let listen = json!({
            "type": "LISTEN",
            "nonce": nonce,
            "data": {
                "topics": topics,
                "auth_token": token,
            }
        });
        sink.send(Message::Text(listen.to_string().into())).await?;
        emit(&json!({ "event": "listen-sent", "topics": topics }));
    } else {
        emit(&json!({ "event": "connected", "topics": [] }));
    }

    let deadline = tokio::time::sleep(Duration::from_secs(seconds));
    tokio::pin!(deadline);
    let mut ping = tokio::time::interval(PING_EVERY);

    loop {
        tokio::select! {
            _ = &mut deadline => {
                emit(&json!({ "event": "stop", "reason": "timeout" }));
                break;
            }
            _ = ping.tick() => {
                // Отправляем оба уровня keepalive: WebSocket Ping держит TCP/NAT,
                // а текстовый {"type":"PING"} требуется самим протоколом Twitch PubSub.
                sink.send(Message::Ping(Vec::new().into())).await?;
                sink.send(Message::Text(json!({ "type": "PING" }).to_string().into())).await?;
                emit(&json!({ "event": "ping-sent" }));
            }
            message = stream.next() => {
                let Some(message) = message else { break };
                match message? {
                    Message::Text(text) => {
                        let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                        let kind = parsed.get("type").and_then(Value::as_str).unwrap_or("unknown");
                        let topic = parsed
                            .get("data")
                            .and_then(|data| data.get("topic"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        match kind {
                            "PING" => {
                                sink.send(Message::Text(json!({ "type": "PONG" }).to_string().into())).await?;
                                emit(&json!({ "event": "pong-sent" }));
                            }
                            "MESSAGE" => {
                                let payload = parsed
                                    .get("data")
                                    .and_then(|data| data.get("message"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                emit(&json!({ "event": "message", "topic": topic, "payload": payload }));
                            }
                            _ => emit(&json!({ "event": kind, "topic": topic, "error": parsed.get("error") })),
                        }
                    }
                    Message::Ping(payload) => {
                        sink.send(Message::Pong(payload)).await?;
                    }
                    Message::Close(frame) => {
                        emit(&json!({ "event": "closed", "frame": format!("{frame:?}") }));
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    Ok(())
}
