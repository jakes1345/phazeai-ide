//! The state phone control shares between the agent and the phone: who has
//! paired, what has happened (a numbered event log the phone polls), which
//! tool calls wait for an answer, and whether a request is running.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{oneshot, Notify};

use crate::agent::Agent;
use crate::agent_event::AgentEvent;

/// Events kept for the phone. Older ones are dropped; a phone that asks
/// for them is told it missed some (`gap`).
pub(crate) const MAX_EVENTS: usize = 4000;
/// Wrong pairing codes allowed before pairing locks until a restart.
pub const MAX_PAIR_FAILURES: u32 = 5;
/// Characters of a pairing code: no 0/O, 1/I/L, so it reads off a screen.
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
const CODE_LEN: usize = 8;
/// Streamed text is sent to the phone in pieces at most this often.
const TEXT_FLUSH: Duration = Duration::from_millis(150);
/// The most characters of a tool's result summary sent to the phone.
const SUMMARY_CHARS: usize = 300;

/// What to do with a tool call before it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    /// Run it without asking.
    Run,
    /// Ask on the phone first. `call` is one line saying what it does
    /// (`bash: cargo test`), `risk` a few words (`runs a command`).
    Ask { call: String, risk: String },
}

/// Decides, for each tool call (name, arguments), whether to ask.
pub type GateFn = Arc<dyn Fn(&str, &Value) -> Gate + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairResult {
    /// The session token the phone sends from now on.
    Paired(String),
    /// Wrong code; `left` more tries before pairing locks.
    Wrong { left: u32 },
    /// Too many wrong codes: pairing is off until the server restarts.
    Locked,
}

/// New events after a sequence number, as the phone receives them.
#[derive(Debug, Clone, PartialEq)]
pub struct Batch {
    pub events: Vec<Value>,
    /// The number to ask after next time.
    pub next: u64,
    /// Some events after the asked-for number were already dropped.
    pub gap: bool,
    pub busy: bool,
}

impl Batch {
    pub fn to_json(&self) -> Value {
        json!({
            "events": self.events,
            "next": self.next,
            "gap": self.gap,
            "busy": self.busy,
        })
    }
}

/// A request is already running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Busy;

struct Inner {
    events: VecDeque<Value>,
    /// Sequence number of `events[0]` (events are numbered from 1).
    first_seq: u64,
    next_seq: u64,
    failed_pairs: u32,
    busy: bool,
    approvals: HashMap<u64, oneshot::Sender<bool>>,
    next_approval: u64,
}

pub struct Hub {
    token: String,
    code: String,
    inner: Mutex<Inner>,
    notify: Notify,
    cancel: Arc<AtomicBool>,
}

impl Hub {
    /// A hub with a fresh random session token and pairing code.
    pub fn new() -> Arc<Self> {
        Self::with_secrets(random_token(), random_code())
    }

    pub(crate) fn with_secrets(token: String, code: String) -> Arc<Self> {
        Arc::new(Self {
            token,
            code,
            inner: Mutex::new(Inner {
                events: VecDeque::new(),
                first_seq: 1,
                next_seq: 1,
                failed_pairs: 0,
                busy: false,
                approvals: HashMap::new(),
                next_approval: 1,
            }),
            notify: Notify::new(),
            cancel: Arc::new(AtomicBool::new(false)),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The code shown on the computer, typed on the phone to pair it.
    pub fn pairing_code(&self) -> &str {
        &self.code
    }

    /// Give this to the agent ([`Agent::with_cancel_token`]) so Stop on the
    /// phone stops the running request.
    pub fn cancel_token(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    pub fn is_busy(&self) -> bool {
        self.lock().busy
    }

    /// Check a pairing code typed on a phone. Case and spaces don't matter.
    pub fn pair(&self, typed: &str) -> PairResult {
        let typed: String = typed
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .map(|c| c.to_ascii_uppercase())
            .collect();
        let mut inner = self.lock();
        if inner.failed_pairs >= MAX_PAIR_FAILURES {
            return PairResult::Locked;
        }
        if same_secret(typed.as_bytes(), self.code.as_bytes()) {
            return PairResult::Paired(self.token.clone());
        }
        inner.failed_pairs += 1;
        let left = MAX_PAIR_FAILURES - inner.failed_pairs;
        drop(inner);
        self.push("pair_failed", json!({ "left": left }));
        if left == 0 {
            PairResult::Locked
        } else {
            PairResult::Wrong { left }
        }
    }

    /// Whether an `Authorization` header carries this session's token.
    pub fn authorized(&self, header: Option<&str>) -> bool {
        let Some(token) = header.and_then(|h| h.strip_prefix("Bearer ")) else {
            return false;
        };
        same_secret(token.trim().as_bytes(), self.token.as_bytes())
    }

    /// Add an event of `kind` with `fields` (an object) to the log.
    pub fn push(&self, kind: &str, fields: Value) {
        {
            let mut inner = self.lock();
            let seq = inner.next_seq;
            inner.next_seq += 1;
            let mut event = json!({ "seq": seq, "type": kind });
            if let (Some(obj), Value::Object(extra)) = (event.as_object_mut(), fields) {
                obj.extend(extra);
            }
            inner.events.push_back(event);
            while inner.events.len() > MAX_EVENTS {
                inner.events.pop_front();
                inner.first_seq += 1;
            }
        }
        self.notify.notify_waiters();
    }

    /// The events numbered after `since`.
    pub fn events_since(&self, since: u64) -> Batch {
        let inner = self.lock();
        let start = since.saturating_add(1).max(inner.first_seq);
        let skip = (start - inner.first_seq) as usize;
        Batch {
            events: inner.events.iter().skip(skip).cloned().collect(),
            next: inner.next_seq - 1,
            gap: since.saturating_add(1) < inner.first_seq,
            busy: inner.busy,
        }
    }

    /// [`Self::events_since`], waiting up to `wait` for one to happen if
    /// there is none yet.
    pub async fn wait_events(&self, since: u64, wait: Duration) -> Batch {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let batch = self.events_since(since);
            if !batch.events.is_empty() || batch.gap {
                return batch;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.events_since(since);
            }
        }
    }

    /// The approval callback for the agent: calls `gate` says to run go
    /// ahead; the rest are shown on the phone and wait for Allow or Deny.
    /// While a stop is under way, every call that would ask is refused.
    pub fn approval_fn(self: &Arc<Self>, gate: GateFn) -> crate::ApprovalFn {
        let hub = self.clone();
        Box::new(move |name, params| {
            let hub = hub.clone();
            let gate = gate.clone();
            Box::pin(async move {
                let (call, risk) = match gate(&name, &params) {
                    Gate::Run => return true,
                    Gate::Ask { call, risk } => (call, risk),
                };
                if hub.cancel.load(Ordering::SeqCst) {
                    return false;
                }
                let (tx, rx) = oneshot::channel();
                let id = {
                    let mut inner = hub.lock();
                    let id = inner.next_approval;
                    inner.next_approval += 1;
                    inner.approvals.insert(id, tx);
                    id
                };
                hub.push(
                    "approval",
                    json!({ "id": id, "tool": name, "call": call, "risk": risk }),
                );
                rx.await.unwrap_or(false)
            })
        })
    }

    /// The phone's answer to approval `id`. False when nothing waits on it.
    pub fn answer(&self, id: u64, allow: bool) -> bool {
        let Some(tx) = self.lock().approvals.remove(&id) else {
            return false;
        };
        let _ = tx.send(allow);
        self.push("approval_done", json!({ "id": id, "allowed": allow }));
        true
    }

    /// Stop the running request: refuse what waits for an answer and tell
    /// the agent to stop. Does nothing when idle.
    pub fn stop(&self) -> bool {
        if !self.is_busy() {
            return false;
        }
        self.cancel.store(true, Ordering::SeqCst);
        self.push("stopping", json!({}));
        self.refuse_waiting();
        true
    }

    fn refuse_waiting(&self) {
        let waiting: Vec<(u64, oneshot::Sender<bool>)> = self.lock().approvals.drain().collect();
        for (id, tx) in waiting {
            let _ = tx.send(false);
            self.push("approval_done", json!({ "id": id, "allowed": false }));
        }
    }

    /// Run `prompt` on `agent` in the background, sending what happens to
    /// the phone. `agent` must use [`Self::cancel_token`] and
    /// [`Self::approval_fn`]. Refused while another request runs.
    pub fn start_run(
        self: &Arc<Self>,
        agent: Arc<Agent>,
        prompt: String,
    ) -> Result<tokio::task::JoinHandle<()>, Busy> {
        {
            let mut inner = self.lock();
            if inner.busy {
                return Err(Busy);
            }
            inner.busy = true;
        }
        self.cancel.store(false, Ordering::SeqCst);
        self.push("prompt", json!({ "text": prompt }));
        self.push("state", json!({ "busy": true }));
        let hub = self.clone();
        Ok(tokio::spawn(async move {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let forward = tokio::spawn(forward_events(hub.clone(), rx));
            let result = agent.run_with_events(prompt, tx).await;
            let last_error = forward.await.unwrap_or(None);
            let stopped = hub.cancel.load(Ordering::SeqCst);
            match result {
                Ok(resp) => hub.push(
                    "done",
                    json!({
                        "ok": true,
                        "stopped": stopped,
                        "input_tokens": resp.total_input_tokens,
                        "output_tokens": resp.total_output_tokens,
                    }),
                ),
                Err(e) => {
                    // Already shown when the agent reported it as it happened.
                    let error = e.to_string();
                    let error = (last_error.as_deref() != Some(error.as_str())).then_some(error);
                    hub.push(
                        "done",
                        json!({ "ok": false, "stopped": stopped, "error": error }),
                    )
                }
            }
            hub.refuse_waiting();
            hub.lock().busy = false;
            hub.push("state", json!({ "busy": false }));
        }))
    }
}

/// Pass the agent's events to the phone, joining streamed text into pieces
/// sent at most every [`TEXT_FLUSH`] (a reply is hundreds of tiny deltas).
/// Returns the last error the agent reported.
async fn forward_events(
    hub: Arc<Hub>,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
) -> Option<String> {
    let mut last_error = None;
    let mut text = String::new();
    let mut tick = tokio::time::interval(TEXT_FLUSH);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let flush = |hub: &Hub, text: &mut String| {
        if !text.is_empty() {
            hub.push("text", json!({ "text": std::mem::take(text) }));
        }
    };
    loop {
        tokio::select! {
            ev = rx.recv() => match ev {
                Some(AgentEvent::TextDelta(delta)) => text.push_str(&delta),
                Some(ev) => {
                    if let AgentEvent::Error(message) = &ev {
                        last_error = Some(message.clone());
                    }
                    if let Some((kind, fields)) = phone_event(ev) {
                        flush(&hub, &mut text);
                        hub.push(kind, fields);
                    }
                }
                None => break,
            },
            _ = tick.tick() => flush(&hub, &mut text),
        }
    }
    flush(&hub, &mut text);
    last_error
}

/// What the phone shows for an agent event; `None` for the ones it doesn't.
pub(crate) fn phone_event(ev: AgentEvent) -> Option<(&'static str, Value)> {
    Some(match ev {
        AgentEvent::TextDelta(text) => ("text", json!({ "text": text })),
        AgentEvent::ToolStart { name } => ("tool_start", json!({ "name": name })),
        AgentEvent::ToolResult {
            name,
            success,
            summary,
        } => (
            "tool_result",
            json!({ "name": name, "ok": success, "summary": clip(&summary, SUMMARY_CHARS) }),
        ),
        AgentEvent::Error(message) => ("error", json!({ "message": message })),
        AgentEvent::ContextCompacted { .. } => (
            "note",
            json!({ "text": "Older messages were summarized to keep the conversation small." }),
        ),
        _ => return None,
    })
}

fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// Compare two secrets in time that depends only on their lengths.
fn same_secret(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// 64 hex characters from two random (v4) UUIDs: 244 random bits.
fn random_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// An 8-character code from [`CODE_ALPHABET`] (about 39 random bits; with
/// [`MAX_PAIR_FAILURES`] tries a guess has about a 1 in 100 billion chance).
fn random_code() -> String {
    let mut code = String::with_capacity(CODE_LEN);
    while code.len() < CODE_LEN {
        for b in uuid::Uuid::new_v4().as_bytes() {
            // Reject the top values so every character is equally likely.
            let limit = 256 - 256 % CODE_ALPHABET.len();
            if (*b as usize) < limit && code.len() < CODE_LEN {
                code.push(CODE_ALPHABET[*b as usize % CODE_ALPHABET.len()] as char);
            }
        }
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hub() -> Arc<Hub> {
        Hub::with_secrets("t0ken".into(), "ABCD2345".into())
    }

    #[test]
    fn pairing_takes_the_code_in_any_case_and_locks_after_five_misses() {
        let hub = hub();
        assert_eq!(hub.pair("abcd-2345"), PairResult::Paired("t0ken".into()));
        assert_eq!(hub.pair(" ABCD 2345 "), PairResult::Paired("t0ken".into()));
        for left in (1..MAX_PAIR_FAILURES).rev() {
            assert_eq!(hub.pair("WRONG000"), PairResult::Wrong { left });
        }
        assert_eq!(hub.pair("WRONG000"), PairResult::Locked);
        // Locked even for the right code now.
        assert_eq!(hub.pair("ABCD2345"), PairResult::Locked);
    }

    #[test]
    fn only_the_session_token_is_authorized() {
        let hub = hub();
        assert!(hub.authorized(Some("Bearer t0ken")));
        assert!(!hub.authorized(Some("Bearer t0ke")));
        assert!(!hub.authorized(Some("Bearer t0kenn")));
        assert!(!hub.authorized(Some("t0ken")));
        assert!(!hub.authorized(Some("Basic t0ken")));
        assert!(!hub.authorized(None));
    }

    #[test]
    fn fresh_secrets_are_random_and_readable() {
        let a = Hub::new();
        let b = Hub::new();
        assert_ne!(a.token, b.token);
        assert_ne!(a.code, b.code);
        assert_eq!(a.token.len(), 64);
        assert_eq!(a.code.len(), CODE_LEN);
        assert!(a.code.bytes().all(|c| CODE_ALPHABET.contains(&c)));
    }

    #[test]
    fn events_are_numbered_and_old_ones_drop_with_a_gap() {
        let hub = hub();
        hub.push("note", json!({ "text": "a" }));
        hub.push("note", json!({ "text": "b" }));
        let batch = hub.events_since(0);
        assert_eq!(batch.next, 2);
        assert_eq!(batch.events[0]["seq"], 1);
        assert_eq!(batch.events[1]["text"], "b");
        assert!(!batch.gap);
        assert!(hub.events_since(2).events.is_empty());

        for i in 0..MAX_EVENTS {
            hub.push("note", json!({ "n": i }));
        }
        let batch = hub.events_since(0);
        assert!(batch.gap);
        assert_eq!(batch.events.len(), MAX_EVENTS);
        assert_eq!(batch.events[0]["seq"], 3);
        assert_eq!(batch.next, (MAX_EVENTS + 2) as u64);
    }

    #[tokio::test]
    async fn waiting_returns_as_soon_as_an_event_arrives_or_after_the_wait() {
        let hub = hub();
        let empty = hub.wait_events(0, Duration::from_millis(20)).await;
        assert!(empty.events.is_empty());

        let waiter = tokio::spawn({
            let hub = hub.clone();
            async move { hub.wait_events(0, Duration::from_secs(30)).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        hub.push("note", json!({ "text": "hello" }));
        let batch = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("woken")
            .unwrap();
        assert_eq!(batch.events[0]["text"], "hello");
    }

    #[tokio::test]
    async fn approvals_wait_for_the_phone_and_stop_refuses_them() {
        let hub = hub();
        let gate: GateFn = Arc::new(|name: &str, _: &Value| {
            if name == "read_file" {
                Gate::Run
            } else {
                Gate::Ask {
                    call: format!("{name}: rm -rf build"),
                    risk: "runs a command".into(),
                }
            }
        });
        let approve = hub.approval_fn(gate);
        assert!(approve("read_file".into(), json!({})).await);

        let pending = tokio::spawn(approve("bash".into(), json!({})));
        let id = loop {
            let batch = hub.events_since(0);
            if let Some(ev) = batch.events.iter().find(|e| e["type"] == "approval") {
                assert_eq!(ev["call"], "bash: rm -rf build");
                break ev["id"].as_u64().unwrap();
            }
            tokio::task::yield_now().await;
        };
        assert!(hub.answer(id, true));
        assert!(pending.await.unwrap());
        assert!(!hub.answer(id, true), "answered once only");

        // Stop (while a run is going) refuses what still waits.
        hub.lock().busy = true;
        let pending = tokio::spawn(approve("bash".into(), json!({})));
        while hub.lock().approvals.is_empty() {
            tokio::task::yield_now().await;
        }
        assert!(hub.stop());
        assert!(!pending.await.unwrap());
        // And refuses at once what asks while stopping.
        assert!(!approve("bash".into(), json!({})).await);
    }

    #[test]
    fn phone_events_clip_long_summaries_and_skip_internal_ones() {
        let (kind, ev) = phone_event(AgentEvent::ToolResult {
            name: "bash".into(),
            success: true,
            summary: "é".repeat(SUMMARY_CHARS + 5),
        })
        .unwrap();
        assert_eq!(kind, "tool_result");
        assert_eq!(
            ev["summary"].as_str().unwrap().chars().count(),
            SUMMARY_CHARS + 1
        );
        assert!(phone_event(AgentEvent::Thinking { iteration: 1 }).is_none());
    }
}
