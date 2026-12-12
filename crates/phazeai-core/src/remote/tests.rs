//! Phone control end to end: a real listener, requests as a phone's browser
//! sends them, and an agent whose model is a script.

use super::*;
use crate::error::PhazeError;
use crate::llm::{LlmClient, LlmResponse, Message, StreamEvent};
use crate::tools::ToolDefinition;
use std::collections::VecDeque;
use std::sync::Mutex as StdMutex;
use tokio::io::AsyncReadExt;

/// One model turn: text, or a tool call (name, arguments).
enum Turn {
    Text(&'static str),
    Call(&'static str, Value),
}

struct Script(StdMutex<VecDeque<Turn>>);

#[async_trait::async_trait]
impl LlmClient for Script {
    async fn chat(&self, _: &[Message], _: &[ToolDefinition]) -> Result<LlmResponse, PhazeError> {
        Ok(LlmResponse {
            message: Message::assistant("summary"),
            usage: None,
        })
    }

    async fn chat_stream(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
    ) -> Result<futures::channel::mpsc::UnboundedReceiver<StreamEvent>, PhazeError> {
        let turn = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Turn::Text("(script over)"));
        let events = match turn {
            Turn::Text(text) => vec![
                StreamEvent::TextDelta(text[..text.len() / 2].into()),
                StreamEvent::TextDelta(text[text.len() / 2..].into()),
            ],
            Turn::Call(name, args) => vec![
                StreamEvent::ToolCallStart {
                    id: "c1".into(),
                    name: name.into(),
                },
                StreamEvent::ToolCallDelta {
                    id: "c1".into(),
                    arguments_delta: args.to_string(),
                },
                StreamEvent::ToolCallEnd { id: "c1".into() },
            ],
        };
        let (tx, rx) = futures::channel::mpsc::unbounded();
        for ev in events.into_iter().chain([StreamEvent::Done]) {
            let _ = tx.unbounded_send(ev);
        }
        Ok(rx)
    }
}

const TOKEN: &str = "f00dfacef00dfacef00dfacef00dfacef00dfacef00dfacef00dfacef00dface";
const CODE: &str = "PH4ZE2QK";

/// A server on a free local port, its model following `turns`. Every tool
/// call except `read_file` is asked about on the phone.
async fn server(turns: Vec<Turn>) -> (SocketAddr, Arc<Hub>) {
    let hub = Hub::with_secrets(TOKEN.into(), CODE.into());
    let gate: GateFn = Arc::new(|name: &str, params: &Value| {
        if name == "read_file" {
            Gate::Run
        } else {
            Gate::Ask {
                call: format!(
                    "{name}: {}",
                    params.get("command").and_then(Value::as_str).unwrap_or("")
                ),
                risk: "runs a command".into(),
            }
        }
    });
    let agent = Arc::new(
        Agent::new(Box::new(Script(StdMutex::new(turns.into()))))
            .with_cancel_token(hub.cancel_token())
            .with_approval(hub.approval_fn(gate)),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(listener, hub.clone(), agent));
    (addr, hub)
}

struct Reply {
    status: u16,
    head: String,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

/// Send raw request bytes and read the whole response.
async fn raw(addr: SocketAddr, request: &[u8]) -> Reply {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request).await.unwrap();
    let mut out = Vec::new();
    stream.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8(out).unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or_else(|| {
        panic!(
            "no response to {:?}",
            String::from_utf8_lossy(&request[..request.len().min(80)])
        )
    });
    Reply {
        status: head[9..12].parse().unwrap(),
        head: head.to_string(),
        body: body.to_string(),
    }
}

async fn call(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> Reply {
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n");
    if let Some(token) = token {
        req.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    if method == "POST" {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    req.push_str("\r\n");
    if method == "POST" {
        req.push_str(&body);
    }
    raw(addr, req.as_bytes()).await
}

/// Poll like the page does until an event of `kind` shows up; returns every
/// event seen and the number to poll after.
async fn until(addr: SocketAddr, mut since: u64, kind: &str) -> (Vec<Value>, u64) {
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "no {kind} event in {seen:?}"
        );
        let reply = call(
            addr,
            "GET",
            &format!("/api/events?since={since}"),
            Some(TOKEN),
            None,
        )
        .await;
        assert_eq!(reply.status, 200);
        let batch = reply.json();
        since = batch["next"].as_u64().unwrap();
        let events = batch["events"].as_array().unwrap().clone();
        let found = events.iter().any(|e| e["type"] == kind);
        seen.extend(events);
        if found {
            return (seen, since);
        }
    }
}

#[tokio::test]
async fn the_page_is_served_locked_down_and_the_api_needs_pairing() {
    let (addr, _) = server(vec![]).await;
    let page = call(addr, "GET", "/", None, None).await;
    assert_eq!(page.status, 200);
    assert!(page.body.contains("<script src=\"/app.js\"></script>"));
    assert!(page
        .head
        .contains("Content-Security-Policy: default-src 'self'; script-src 'self'"));
    assert_eq!(call(addr, "GET", "/app.js", None, None).await.status, 200);
    assert_eq!(call(addr, "GET", "/app.css", None, None).await.status, 200);
    assert_eq!(
        call(addr, "POST", "/", None, Some(json!({}))).await.status,
        405
    );
    assert_eq!(call(addr, "GET", "/secrets", None, None).await.status, 404);

    for (method, path) in [
        ("GET", "/api/events?since=0"),
        ("POST", "/api/prompt"),
        ("POST", "/api/approve"),
        ("POST", "/api/stop"),
    ] {
        let reply = call(
            addr,
            method,
            path,
            None,
            Some(json!({ "text": "rm -rf /" })),
        )
        .await;
        assert_eq!(reply.status, 401, "{method} {path}");
        let reply = call(addr, method, path, Some("guess"), Some(json!({}))).await;
        assert_eq!(reply.status, 401, "{method} {path} with a wrong token");
    }
    // A form post from another site (not JSON) is refused before anything else.
    let reply = raw(
        addr,
        b"POST /api/pair HTTP/1.1\r\nContent-Type: text/plain\r\nContent-Length: 14\r\n\r\n{\"code\":\"PH4\"}",
    )
    .await;
    assert_eq!(reply.status, 415);
    // Garbage and oversized requests get an answer, not a hang or a crash.
    assert_eq!(raw(addr, b"HELLO\r\n\r\n").await.status, 400);
    let big = format!(
        "POST /api/prompt HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
        http::MAX_BODY + 1
    );
    assert_eq!(raw(addr, big.as_bytes()).await.status, 413);
}

#[tokio::test]
async fn pairing_gives_the_token_and_five_wrong_codes_lock_it() {
    let (addr, _) = server(vec![]).await;
    let reply = call(
        addr,
        "POST",
        "/api/pair",
        None,
        Some(json!({ "code": "ph4z-e2qk" })),
    )
    .await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.json()["token"], TOKEN);

    let reply = call(
        addr,
        "POST",
        "/api/pair",
        None,
        Some(json!({ "code": "AAAAAAAA" })),
    )
    .await;
    assert_eq!(reply.status, 403);
    assert_eq!(reply.json()["left"], 4);
    for _ in 0..4 {
        call(
            addr,
            "POST",
            "/api/pair",
            None,
            Some(json!({ "code": "AAAAAAAA" })),
        )
        .await;
    }
    let reply = call(
        addr,
        "POST",
        "/api/pair",
        None,
        Some(json!({ "code": CODE })),
    )
    .await;
    assert_eq!(reply.status, 429);
    // The paired phone keeps working.
    let reply = call(addr, "GET", "/api/events?since=0", Some(TOKEN), None).await;
    assert_eq!(reply.status, 200);
    let fails = reply.json()["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "pair_failed")
        .count();
    assert_eq!(fails, 5, "the computer and phone hear about wrong codes");
}

#[tokio::test]
async fn a_request_from_the_phone_streams_its_reply_back() {
    let (addr, hub) = server(vec![Turn::Text("Hello from your computer.")]).await;
    let reply = call(
        addr,
        "POST",
        "/api/prompt",
        Some(TOKEN),
        Some(json!({ "text": "  " })),
    )
    .await;
    assert_eq!(reply.status, 400);
    let reply = call(
        addr,
        "POST",
        "/api/prompt",
        Some(TOKEN),
        Some(json!({ "text": "say hi" })),
    )
    .await;
    assert_eq!(reply.status, 202);

    let (events, since) = until(addr, 0, "done").await;
    let kinds: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(kinds[..2], ["prompt", "state"]);
    assert_eq!(events[0]["text"], "say hi");
    let text: String = events
        .iter()
        .filter(|e| e["type"] == "text")
        .map(|e| e["text"].as_str().unwrap())
        .collect();
    assert_eq!(text, "Hello from your computer.");
    let done = events.iter().find(|e| e["type"] == "done").unwrap();
    assert_eq!(done["ok"], true);
    assert_eq!(done["stopped"], false);

    let _ = since;
    tokio::time::timeout(Duration::from_secs(5), async {
        while hub.is_busy() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("idle again");
    let last = hub.events_since(0).events.last().cloned().unwrap();
    assert_eq!(
        (last["type"].as_str(), last["busy"].as_bool()),
        (Some("state"), Some(false))
    );
}

#[tokio::test]
async fn risky_calls_wait_for_the_phone_and_one_request_runs_at_a_time() {
    let (addr, _) = server(vec![
        Turn::Call("bash", json!({ "command": "touch /tmp/should-not-run" })),
        Turn::Text("Okay, I won't."),
    ])
    .await;
    let reply = call(
        addr,
        "POST",
        "/api/prompt",
        Some(TOKEN),
        Some(json!({ "text": "clean up" })),
    )
    .await;
    assert_eq!(reply.status, 202);
    let (events, since) = until(addr, 0, "approval").await;
    let ask = events.iter().find(|e| e["type"] == "approval").unwrap();
    assert_eq!(ask["call"], "bash: touch /tmp/should-not-run");
    assert_eq!(ask["risk"], "runs a command");
    let id = ask["id"].as_u64().unwrap();

    let reply = call(
        addr,
        "POST",
        "/api/prompt",
        Some(TOKEN),
        Some(json!({ "text": "another" })),
    )
    .await;
    assert_eq!(reply.status, 409, "busy while the first waits");

    let reply = call(
        addr,
        "POST",
        "/api/approve",
        Some(TOKEN),
        Some(json!({ "id": id, "allow": false })),
    )
    .await;
    assert_eq!(reply.status, 200);
    let reply = call(
        addr,
        "POST",
        "/api/approve",
        Some(TOKEN),
        Some(json!({ "id": id, "allow": true })),
    )
    .await;
    assert_eq!(
        reply.status, 404,
        "an answered question can't be answered again"
    );

    let (events, _) = until(addr, since, "done").await;
    let answered = events
        .iter()
        .find(|e| e["type"] == "approval_done")
        .unwrap();
    assert_eq!(answered["allowed"], false);
    let text: String = events
        .iter()
        .filter(|e| e["type"] == "text")
        .map(|e| e["text"].as_str().unwrap())
        .collect();
    assert_eq!(text, "Okay, I won't.");
    assert!(!std::path::Path::new("/tmp/should-not-run").exists());
}

#[tokio::test]
async fn stop_refuses_the_waiting_call_and_ends_the_run() {
    let (addr, hub) = server(vec![
        Turn::Call("bash", json!({ "command": "sleep 100" })),
        Turn::Text("never reached"),
    ])
    .await;
    assert_eq!(
        call(addr, "POST", "/api/stop", Some(TOKEN), Some(json!({})))
            .await
            .json()["stopping"],
        false,
        "nothing to stop yet"
    );
    call(
        addr,
        "POST",
        "/api/prompt",
        Some(TOKEN),
        Some(json!({ "text": "wait" })),
    )
    .await;
    let (_, since) = until(addr, 0, "approval").await;
    let reply = call(addr, "POST", "/api/stop", Some(TOKEN), Some(json!({}))).await;
    assert_eq!(reply.json()["stopping"], true);
    let (events, _) = until(addr, since, "done").await;
    let answered = events
        .iter()
        .find(|e| e["type"] == "approval_done")
        .unwrap();
    assert_eq!(answered["allowed"], false);
    let done = events.iter().find(|e| e["type"] == "done").unwrap();
    assert_eq!(done["stopped"], true);
    let text: String = events
        .iter()
        .filter(|e| e["type"] == "text")
        .map(|e| e["text"].as_str().unwrap())
        .collect();
    assert!(
        !text.contains("never reached"),
        "the model was not called again: {text}"
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while hub.is_busy() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("idle again after stop");
}

#[test]
fn phone_urls_bracket_ipv6() {
    assert_eq!(
        phone_url("192.168.1.20:7878".parse().unwrap()),
        "http://192.168.1.20:7878/"
    );
    assert_eq!(
        phone_url("[fe80::1]:7878".parse().unwrap()),
        "http://[fe80::1]:7878/"
    );
}
