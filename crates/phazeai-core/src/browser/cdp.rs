//! The DevTools protocol over a [`super::ws`] connection: numbered requests
//! matched to their answers, and events kept for whoever waits on them.
//!
//! A reader thread owns the receiving half. Answers go to the caller waiting
//! on that request's id; events (no id) go to a bounded queue that
//! [`Connection::wait_event`] searches, and console output is also copied to
//! its own list ([`Connection::take_console`]).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::ws::{Incoming, Reader, Writer};

/// Events kept for [`Connection::wait_event`]; older ones are dropped.
const EVENT_QUEUE: usize = 512;
/// Console lines kept between two [`Connection::take_console`] calls.
const CONSOLE_LINES: usize = 200;

/// One console line or page error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleLine {
    /// `log`, `warning`, `error`, `exception`, …
    pub level: String,
    pub text: String,
}

#[derive(Default)]
struct Shared {
    pending: Mutex<HashMap<u64, SyncSender<Result<Value, String>>>>,
    events: Mutex<VecDeque<Value>>,
    arrived: Condvar,
    console: Mutex<VecDeque<ConsoleLine>>,
    closed: AtomicBool,
}

/// A DevTools connection. Cheap to clone.
#[derive(Clone)]
pub struct Connection {
    writer: Writer,
    shared: Arc<Shared>,
    next_id: Arc<AtomicU64>,
}

impl Connection {
    /// Start reading `reader` on its own thread.
    pub fn start(writer: Writer, mut reader: Reader) -> Self {
        let shared = Arc::new(Shared::default());
        let thread_shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("phazeai-devtools".into())
            .spawn(move || {
                let shared = thread_shared;
                loop {
                    match reader.read_message() {
                        Ok(Incoming::Text(text)) => {
                            if let Ok(msg) = serde_json::from_str::<Value>(&text) {
                                dispatch(&shared, msg);
                            }
                        }
                        Ok(Incoming::Binary(_)) => {}
                        Ok(Incoming::Closed) | Err(_) => break,
                    }
                }
                shared.closed.store(true, Ordering::SeqCst);
                // Everyone still waiting gets an answer.
                if let Ok(mut pending) = shared.pending.lock() {
                    for (_, tx) in pending.drain() {
                        let _ = tx.try_send(Err("the browser closed the connection".into()));
                    }
                }
                shared.arrived.notify_all();
            })
            .expect("spawn the DevTools reader");
        Self {
            writer,
            shared,
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::SeqCst)
    }

    /// Send `method` with `params` (to `session`, a page attached with
    /// `flatten`, or the browser itself) and wait up to `timeout` for the
    /// answer's `result`.
    pub fn call(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        if self.is_closed() {
            return Err("the browser is no longer running".into());
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = sync_channel(1);
        self.shared
            .pending
            .lock()
            .map_err(|_| "lock poisoned")?
            .insert(id, tx);
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        if let Err(e) = self.writer.send_text(&msg.to_string()) {
            self.forget(id);
            return Err(format!("couldn't send {method}: {e}"));
        }
        match rx.recv_timeout(timeout) {
            Ok(answer) => answer,
            Err(_) => {
                self.forget(id);
                Err(format!("{method} got no answer in {}s", timeout.as_secs()))
            }
        }
    }

    fn forget(&self, id: u64) {
        if let Ok(mut p) = self.shared.pending.lock() {
            p.remove(&id);
        }
    }

    /// Forget the events received so far (before an action whose own events
    /// are then waited for).
    pub fn clear_events(&self) {
        if let Ok(mut q) = self.shared.events.lock() {
            q.clear();
        }
    }

    /// Wait up to `timeout` for an event named `method` from `session`,
    /// taking it off the queue. `None` on timeout.
    pub fn wait_event(
        &self,
        session: Option<&str>,
        method: &str,
        timeout: Duration,
    ) -> Option<Value> {
        let deadline = Instant::now() + timeout;
        let mut queue = self.shared.events.lock().ok()?;
        loop {
            let found = queue
                .iter()
                .position(|e| e["method"] == method && session.is_none_or(|s| e["sessionId"] == s));
            if let Some(i) = found {
                return queue.remove(i);
            }
            let now = Instant::now();
            if now >= deadline || self.is_closed() {
                return None;
            }
            queue = self
                .shared
                .arrived
                .wait_timeout(queue, deadline - now)
                .ok()?
                .0;
        }
    }

    /// The console lines and page errors since the last call.
    pub fn take_console(&self) -> Vec<ConsoleLine> {
        self.shared
            .console
            .lock()
            .map(|mut c| c.drain(..).collect())
            .unwrap_or_default()
    }

    /// Close the connection.
    pub fn close(&self) {
        self.writer.close();
    }
}

fn dispatch(shared: &Shared, msg: Value) {
    if let Some(id) = msg.get("id").and_then(Value::as_u64) {
        let tx = shared.pending.lock().ok().and_then(|mut p| p.remove(&id));
        if let Some(tx) = tx {
            let answer = match msg.get("error") {
                Some(err) => Err(err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("the browser returned an error")
                    .to_string()),
                None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
            };
            let _ = tx.try_send(answer);
        }
        return;
    }
    if let Some(line) = console_line(&msg) {
        if let Ok(mut c) = shared.console.lock() {
            c.push_back(line);
            while c.len() > CONSOLE_LINES {
                c.pop_front();
            }
        }
    }
    if let Ok(mut q) = shared.events.lock() {
        q.push_back(msg);
        while q.len() > EVENT_QUEUE {
            q.pop_front();
        }
    }
    shared.arrived.notify_all();
}

/// A console call, uncaught exception or browser log entry, as one line.
pub fn console_line(event: &Value) -> Option<ConsoleLine> {
    let p = &event["params"];
    match event["method"].as_str()? {
        "Runtime.consoleAPICalled" => {
            let text = p["args"]
                .as_array()
                .map(|args| {
                    args.iter()
                        .map(|a| match &a["value"] {
                            Value::String(s) => s.clone(),
                            Value::Null => a["description"]
                                .as_str()
                                .or(a["unserializableValue"].as_str())
                                .unwrap_or("undefined")
                                .to_string(),
                            other => other.to_string(),
                        })
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            Some(ConsoleLine {
                level: p["type"].as_str().unwrap_or("log").to_string(),
                text,
            })
        }
        "Runtime.exceptionThrown" => {
            let d = &p["exceptionDetails"];
            let text = d["exception"]["description"]
                .as_str()
                .or(d["text"].as_str())
                .unwrap_or("Uncaught exception")
                .to_string();
            let at = match (d["url"].as_str(), d["lineNumber"].as_u64()) {
                (Some(url), Some(line)) if !url.is_empty() => format!(" ({url}:{})", line + 1),
                _ => String::new(),
            };
            Some(ConsoleLine {
                level: "exception".into(),
                text: format!("{text}{at}"),
            })
        }
        "Log.entryAdded" => {
            let e = &p["entry"];
            let url = e["url"].as_str().filter(|u| !u.is_empty());
            Some(ConsoleLine {
                level: e["level"].as_str().unwrap_or("info").to_string(),
                text: match url {
                    Some(u) => format!("{} ({u})", e["text"].as_str().unwrap_or("")),
                    None => e["text"].as_str().unwrap_or("").to_string(),
                },
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_events_become_one_line_each() {
        let log = json!({"method": "Runtime.consoleAPICalled", "params": {
            "type": "error", "args": [{"type": "string", "value": "failed:"},
            {"type": "number", "value": 404}, {"type": "object", "description": "Error: x"}]}});
        assert_eq!(
            console_line(&log),
            Some(ConsoleLine {
                level: "error".into(),
                text: "failed: 404 Error: x".into()
            })
        );
        let thrown = json!({"method": "Runtime.exceptionThrown", "params": {"exceptionDetails": {
            "text": "Uncaught", "url": "http://localhost:3000/app.js", "lineNumber": 9,
            "exception": {"description": "TypeError: a is undefined"}}}});
        assert_eq!(
            console_line(&thrown).unwrap().text,
            "TypeError: a is undefined (http://localhost:3000/app.js:10)"
        );
        let net = json!({"method": "Log.entryAdded", "params": {"entry": {
            "level": "error", "text": "Failed to load resource: 404", "url": "http://localhost/x.png"}}});
        assert_eq!(
            console_line(&net).unwrap().text,
            "Failed to load resource: 404 (http://localhost/x.png)"
        );
        assert_eq!(
            console_line(&json!({"method": "Page.loadEventFired"})),
            None
        );
    }
}
