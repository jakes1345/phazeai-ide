//! Records what PhazeAI's agent sends a model, for the Phaze model's training
//! data (`training/phaze-model/`).
//!
//! Each line on stdin is one job: a folder, a prompt and the model turns to
//! play back (the text and tool calls a model would have streamed). The job
//! runs through the same agent `phazeai -p` builds ([`single_prompt_agent`],
//! with the built-in local model's settings), against a stand-in
//! OpenAI-compatible server on a local port that answers with those turns.
//! The real tools run in the folder, so every tool result, path, error and
//! cut is the one Phaze produces, and the server keeps the JSON body of every
//! request: exactly what llama-server or Ollama would be sent.
//!
//! ```text
//! stdin:  {"root": "/abs/dir", "prompt": "…", "turns": [
//!            {"content": "", "tool_calls": [{"name": "read_file", "arguments": "{\"path\": \"a.py\"}"}]},
//!            {"content": "Done."}]}
//! stdout: {"ok": true, "requests": [<request body>, …], "tool_results": [{"name": …, "success": …}],
//!          "reply": "Done."}
//! ```
//!
//! A job fails (`"ok": false` with `"error"`) when the agent asks for more
//! turns than were given, stops before using them all, or sends a request
//! that is not a streamed chat request. Nothing here reaches the network:
//! the server listens on 127.0.0.1 only and the agent has no approval
//! function, so only run it on folders made for it, with a throwaway `HOME`
//! (the privacy audit log and the memory tool write there) — `prepare_data.py`
//! does both.

use std::collections::VecDeque;
use std::io::{BufRead, Write as _};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use phazeai_cli::app::single_prompt_agent;
use phazeai_core::config::LlmProvider;
use phazeai_core::llm::{LlmClient, OpenAIClient};
use phazeai_core::{AgentEvent, Settings};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Deserialize)]
struct Job {
    root: PathBuf,
    prompt: String,
    turns: Vec<Turn>,
}

#[derive(Deserialize)]
struct Turn {
    #[serde(default)]
    content: String,
    #[serde(default)]
    tool_calls: Vec<Call>,
}

#[derive(Deserialize)]
struct Call {
    name: String,
    /// An object, or the JSON text of one. Text is streamed as it is, so the
    /// arguments keep the order a model would write them in (an object is
    /// re-serialized with its keys sorted).
    arguments: Value,
}

impl Call {
    fn arguments_text(&self) -> String {
        match &self.arguments {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        }
    }
}

/// What the stand-in server answers and what it was sent.
#[derive(Default)]
struct Script {
    replies: VecDeque<String>,
    bodies: Vec<Value>,
    /// Requests that found no reply left, or were not streamed chat requests.
    problems: Vec<String>,
}

/// One model turn as an OpenAI-style stream: the text, then each tool call.
fn sse(turn: &Turn, call_base: usize) -> String {
    let mut out = String::new();
    let mut push = |delta: Value| {
        let chunk = json!({ "choices": [{ "index": 0, "delta": delta }] });
        out.push_str(&format!("data: {chunk}\n\n"));
    };
    if !turn.content.is_empty() {
        push(json!({ "role": "assistant", "content": turn.content }));
    }
    for (i, call) in turn.tool_calls.iter().enumerate() {
        push(json!({ "tool_calls": [{
            "index": i,
            "id": format!("call_{}", call_base + i),
            "type": "function",
            "function": { "name": call.name, "arguments": call.arguments_text() },
        }]}));
    }
    let finish = if turn.tool_calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    let end = json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": finish }] });
    out.push_str(&format!("data: {end}\n\ndata: [DONE]\n\n"));
    out
}

/// Serves `script` on a free local port and returns its address.
async fn serve(script: Arc<Mutex<Script>>) -> std::io::Result<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut request = Vec::new();
            let mut chunk = [0u8; 64 * 1024];
            let mut body_at = None;
            loop {
                let Ok(n) = sock.read(&mut chunk).await else {
                    break;
                };
                request.extend_from_slice(&chunk[..n]);
                if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                    let len: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse().ok())
                        .unwrap_or(0);
                    if request.len() >= end + 4 + len {
                        body_at = Some((end + 4, len));
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let reply = {
                let mut script = script.lock().unwrap();
                match body_at.and_then(|(start, len)| {
                    serde_json::from_slice::<Value>(&request[start..start + len]).ok()
                }) {
                    Some(body) => {
                        let streamed = body["stream"] == json!(true);
                        script.bodies.push(body);
                        match script.replies.pop_front() {
                            Some(reply) if streamed => reply,
                            Some(_) => {
                                script
                                    .problems
                                    .push("a request that was not streamed".into());
                                String::new()
                            }
                            None => {
                                script
                                    .problems
                                    .push("the agent asked for more turns than the job has".into());
                                String::new()
                            }
                        }
                    }
                    None => {
                        script.problems.push("a request with no JSON body".into());
                        String::new()
                    }
                }
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            );
            let _ = sock.write_all(response.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    Ok(url)
}

/// The settings a new user of the built-in local model has: nothing read
/// from this machine's config.
fn settings() -> Settings {
    let mut settings = Settings::default();
    settings.llm.provider = LlmProvider::BuiltIn;
    settings
}

async fn run_job(job: Job, script: &Arc<Mutex<Script>>, url: &str) -> Value {
    let root = match job.root.canonicalize() {
        Ok(root) if root.is_dir() => root,
        _ => return json!({ "ok": false, "error": format!("no folder {}", job.root.display()) }),
    };
    if job.turns.is_empty() || !job.turns.last().unwrap().tool_calls.is_empty() {
        return json!({ "ok": false, "error": "the last turn must be text with no tool calls" });
    }
    {
        let mut s = script.lock().unwrap();
        *s = Script::default();
        let mut base = 0;
        for turn in &job.turns {
            s.replies.push_back(sse(turn, base));
            base += turn.tool_calls.len();
        }
    }
    // What `phazeai -p` does before it builds the agent.
    if let Err(e) = std::env::set_current_dir(&root) {
        return json!({ "ok": false, "error": format!("cd {}: {e}", root.display()) });
    }
    phazeai_core::tools::sandbox::set_workspace_root(Some(root.clone()));
    phazeai_core::privacy::set_active_project(&root);

    let llm: Box<dyn LlmClient> = Box::new(
        OpenAIClient::new("")
            .with_model(phazeai_core::local_ai::catalog::DEFAULT_MODEL_ID)
            .with_base_url(url)
            .without_proxy(),
    );
    let agent = single_prompt_agent(&settings(), llm, &root, None);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let outcome = agent.run_with_events(job.prompt, tx).await;
    let mut tool_results = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let AgentEvent::ToolResult { name, success, .. } = event {
            tool_results.push(json!({ "name": name, "success": success }));
        }
    }
    let s = std::mem::take(&mut *script.lock().unwrap());
    let mut problems = s.problems;
    if !s.replies.is_empty() {
        problems.push(format!(
            "the agent stopped with {} turns unused",
            s.replies.len()
        ));
    }
    match outcome {
        Ok(reply) if problems.is_empty() => json!({
            "ok": true,
            "requests": s.bodies,
            "tool_results": tool_results,
            "reply": reply.content,
        }),
        Ok(_) => json!({ "ok": false, "error": problems.join("; ") }),
        Err(e) => json!({ "ok": false, "error": e.to_string() }),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let script = Arc::new(Mutex::new(Script::default()));
    let url = serve(script.clone()).await?;
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let result = match serde_json::from_str::<Job>(&line) {
            Ok(job) => run_job(job, &script, &url).await,
            Err(e) => json!({ "ok": false, "error": format!("bad job: {e}") }),
        };
        writeln!(stdout, "{result}")?;
        stdout.flush()?;
    }
    Ok(())
}
