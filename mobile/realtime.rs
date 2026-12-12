//! Plain-WebSocket transport for the mobile demo composition roots.
//!
//! One worker owns socket I/O; the UI sends commands and consumes events.
//! No GPUI or mirrored state crosses the thread boundary. PT-0008 / PT-0009.

use std::io::ErrorKind;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;
use tungstenite::{Message, stream::MaybeTlsStream};

type Socket = tungstenite::WebSocket<MaybeTlsStream<std::net::TcpStream>>;

pub enum Event {
    Connected,
    Text(String),
    Warning(String),
}

pub struct Realtime {
    socket: Arc<Mutex<Option<Socket>>>,
    pub events: mpsc::Receiver<Event>,
}

impl Realtime {
    pub fn connect(api: &str, room: &str, name: &'static str) -> Self {
        let socket = Arc::new(Mutex::new(None));
        let (tx, events) = mpsc::sync_channel(256);
        let shared = Arc::clone(&socket);
        let url = api
            .strip_prefix("http://")
            .map(|base| format!("ws://{base}/rooms/{room}/ws"));
        std::thread::spawn(move || {
            let result = (|| -> Result<(), String> {
                let url = url.ok_or("WebSocket requires a local http:// API (wss unsupported)")?;
                let (mut ws, _) = tungstenite::connect(url.as_str()).map_err(|e| e.to_string())?;
                ws.send(Message::Text(
                    serde_json::json!({"type":"identify", "name":name})
                        .to_string()
                        .into(),
                ))
                .map_err(|e| e.to_string())?;
                match ws.get_mut() {
                    MaybeTlsStream::Plain(stream) => {
                        stream.set_nonblocking(true).map_err(|e| e.to_string())?
                    }
                    _ => return Err("only ws:// is supported".into()),
                }
                *shared.lock().map_err(|e| e.to_string())? = Some(ws);
                tx.send(Event::Connected).map_err(|e| e.to_string())?;
                loop {
                    let result = {
                        let mut guard = shared.lock().map_err(|e| e.to_string())?;
                        let ws = guard.as_mut().ok_or("socket unavailable")?;
                        // Flush automatic pong replies and any buffered nonblocking writes.
                        match ws.flush() {
                            Ok(()) => (),
                            Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => {
                            }
                            Err(e) => return Err(e.to_string()),
                        }
                        ws.read()
                    };
                    match result {
                        Ok(Message::Text(text)) => tx
                            .send(Event::Text(text.to_string()))
                            .map_err(|e| e.to_string())?,
                        Ok(Message::Close(_)) => return Err("server closed connection".into()),
                        Ok(_) => (),
                        Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => {
                            // Also stop when the view (and receiver) has gone away.
                            if Arc::strong_count(&shared) == 1 {
                                return Ok(());
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(e) => return Err(e.to_string()),
                    }
                }
            })();
            if let Ok(mut guard) = shared.lock() {
                *guard = None;
            }
            if let Err(e) = result {
                let _ = tx.send(Event::Warning(format!(
                    "WS unavailable: {e}; HTTP fallback"
                )));
            }
        });
        Self { socket, events }
    }

    /// Fold queued frames on the UI thread, resyncing gapped domains over HTTP.
    pub fn drain(
        &self,
        scope: &mut app_client::ScopeClient,
        agent: &ureq::Agent,
        api: &str,
        selected: &str,
    ) -> Vec<String> {
        let mut logs = Vec::new();
        let mut pending = Vec::new();
        // Bound work per UI turn under a continuously busy room.
        for event in self.events.try_iter().take(256) {
            match event {
                Event::Connected => {
                    logs.push("WS connected".into());
                    // Close the gap between the startup HTTP snapshot and handshake.
                    pending.push(app_client::ROOM_DOMAIN.to_string());
                    pending.push(selected.to_string());
                }
                Event::Warning(warning) => logs.push(warning),
                Event::Text(text) => {
                    match scope.apply_changes_frame(text.as_bytes()) {
                        Ok(events) => {
                            for event in events {
                                if let app_client::DomainEvent::NeedsState { domain } = event {
                                    pending.push(domain);
                                }
                            }
                        }
                        Err(e) => logs.push(format!("WS decode: {e}")),
                    }
                    // Raw hello includes client_id; presence_state includes the roster.
                    match serde_json::from_str::<serde_json::Value>(&text) {
                        Ok(v) if v["type"] == "presence_state" => logs.push(format!(
                            "WS presence_state: {} members",
                            v["members"].as_array().map_or(0, Vec::len)
                        )),
                        _ => logs.push(format!("WS {text}")),
                    }
                }
            }
        }
        // Snapshot registry events may add apps. The kit ignores stale deltas
        // still queued when a newer HTTP snapshot lands.
        let mut fetched = std::collections::BTreeSet::new();
        while let Some(domain) = pending.pop() {
            if !fetched.insert(domain.clone()) {
                continue;
            }
            let request = scope.state_request(&domain);
            let result = (|| -> Result<_, String> {
                let mut response = agent
                    .get(format!("{api}{}", request.path))
                    .call()
                    .map_err(|e| e.to_string())?;
                let body = response
                    .body_mut()
                    .read_to_vec()
                    .map_err(|e| e.to_string())?;
                scope
                    .apply_state_response(&domain, &body)
                    .map_err(|e| e.to_string())
            })();
            match result {
                Ok(events) => {
                    logs.push(format!("WS resynced {domain}"));
                    for event in events {
                        if let app_client::DomainEvent::NeedsState { domain } = event {
                            pending.push(domain);
                        }
                    }
                }
                Err(e) => logs.push(format!("WS state {domain}: {e}")),
            }
        }
        logs
    }

    /// False means no connected socket: the caller may use HTTP instead.
    /// Once accepted by tungstenite, a buffered write is not retried over HTTP.
    pub fn send(&self, text: String) -> bool {
        let Ok(mut guard) = self.socket.lock() else {
            return false;
        };
        let Some(ws) = guard.as_mut() else {
            return false;
        };
        match ws.send(Message::Text(text.into())) {
            Ok(()) => true,
            Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => true,
            Err(_) => {
                *guard = None;
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use app_client::ScopeClient;
    use serde_json::{Value, json};
    use std::net::TcpListener;

    #[test]
    fn pt0009_identifies_and_pt0008_sends_actions_and_receives_changes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let identify: Value =
                serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(identify, json!({"type":"identify", "name":"android"}));
            let action: Value =
                serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(action["app"], "counter");
            ws.send(Message::Text(
                json!({"type":"changes", "domain":"counter", "rev":1, "changes":[{"path":"count", "op":{"set":1}}]})
                    .to_string()
                    .into(),
            ))
            .unwrap();
            // Wait for the client to drop the socket before ending the server.
            let _ = ws.read();
        });
        let realtime = Realtime::connect(&api, "main", "android");
        assert!(matches!(
            realtime
                .events
                .recv_timeout(Duration::from_secs(5))
                .unwrap(),
            Event::Connected
        ));
        assert!(realtime.send(json!({"type":"action", "app":"counter", "req":{}}).to_string()));
        let Event::Text(text) = realtime
            .events
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
        else {
            panic!("missing changes");
        };
        let mut scope = ScopeClient::new("main", "ann");
        scope.apply_changes_frame(text.as_bytes()).unwrap();
        assert_eq!(scope.app("counter").unwrap().rev(), 1);
        assert_eq!(scope.app("counter").unwrap().trees()["count"], 1);
        drop(realtime);
        server.join().unwrap();
    }

    #[test]
    fn unsupported_tls_keeps_http_fallback_available() {
        let realtime = Realtime::connect("https://localhost:8099", "main", "ios");
        assert!(matches!(
            realtime
                .events
                .recv_timeout(Duration::from_secs(5))
                .unwrap(),
            Event::Warning(_)
        ));
        assert!(!realtime.send("action".into()));
    }

    #[test]
    fn connection_failure_keeps_http_fallback_available() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let realtime = Realtime::connect(&api, "main", "ios");
        assert!(matches!(
            realtime
                .events
                .recv_timeout(Duration::from_secs(5))
                .unwrap(),
            Event::Warning(_)
        ));
        assert!(!realtime.send("action".into()));
    }

    #[test]
    fn pt0008_routes_domains_and_refetches_gaps() {
        use std::io::{Read, Write};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = [0; 4096];
            let count = stream.read(&mut request).unwrap();
            assert!(
                String::from_utf8_lossy(&request[..count])
                    .starts_with("GET /rooms/main/apps/counter/state ")
            );
            let body = r#"{"rev":5,"trees":{"n":5}}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let (tx, events) = mpsc::sync_channel(256);
        let realtime = Realtime {
            socket: Arc::new(Mutex::new(None)),
            events,
        };
        tx.send(Event::Text(
            json!({"type":"changes", "domain":"counter", "rev":4, "changes":[]}).to_string(),
        ))
        .unwrap();
        tx.send(Event::Text(
            json!({"type":"changes", "domain":"other", "rev":1, "changes":[]}).to_string(),
        ))
        .unwrap();
        tx.send(Event::Text(
            json!({"type":"presence_state", "members":[{"client_id":"c1"}]}).to_string(),
        ))
        .unwrap();
        let mut scope = ScopeClient::new("main", "ann");
        let logs = realtime.drain(
            &mut scope,
            &ureq::Agent::new_with_defaults(),
            &api,
            "counter",
        );
        assert_eq!(scope.app("counter").unwrap().rev(), 5);
        assert_eq!(scope.app("other").unwrap().rev(), 1);
        assert!(
            logs.iter()
                .any(|line| line == "WS presence_state: 1 members")
        );
        server.join().unwrap();
    }
}
