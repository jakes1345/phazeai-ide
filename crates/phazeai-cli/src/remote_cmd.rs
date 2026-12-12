//! `phazeai remote`: control the agent on this computer from a phone.
//!
//! Starts the agent in the current project and a small web server on the
//! local network. Open the address it prints on the phone, type the pairing
//! code once, and the phone can send requests, watch the reply and tool calls
//! as they happen, allow or deny the calls that need asking, and stop a run.
//! The model, keys and files stay on this computer; the phone only sees the
//! conversation.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use phazeai_core::remote::{self, Gate, GateFn, Hub};
use phazeai_core::tools::ToolApprovalManager;
use phazeai_core::Settings;
use serde_json::Value;

use crate::oneshot::{describe_call, risk_label, Allow};
use crate::setup;

#[derive(clap::Args, Debug)]
pub struct RemoteArgs {
    /// The port to listen on.
    #[arg(long, default_value_t = 7878)]
    pub port: u16,

    /// Listen on this computer only (127.0.0.1), to reach it through a
    /// private tunnel such as Tailscale or SSH instead of the local network.
    #[arg(long)]
    pub local: bool,

    /// What runs without asking on the phone: read (default; files and
    /// read-only commands), edit (also the file tools) or all (also any
    /// command). Everything else waits for Allow on the phone.
    #[arg(long, value_enum, default_value_t = Allow::Read)]
    pub allow: Allow,
}

/// Which tool calls run unasked at `allow`, and how the rest read on the
/// phone. An `ask` permission rule always asks.
pub fn gate(allow: Allow) -> GateFn {
    Arc::new(move |name: &str, params: &Value| {
        let permission = ToolApprovalManager::default().classify_tool(name, params);
        if !phazeai_core::permissions::rule_says_ask() && allow.permits(name, permission) {
            Gate::Run
        } else {
            Gate::Ask {
                call: describe_call(name, params),
                risk: risk_label(permission).to_string(),
            }
        }
    })
}

pub async fn run(
    args: RemoteArgs,
    settings: &Settings,
    extra_instructions: Option<&str>,
) -> Result<()> {
    let llm = settings.build_llm_client().map_err(|e| {
        anyhow!(setup::explain_build_error(
            settings,
            &e.to_string(),
            setup::Surface::OneShot
        ))
    })?;
    let cwd = std::env::current_dir().context("couldn't read the current folder")?;

    let hub = Hub::new();
    let agent = Arc::new(
        crate::app::single_prompt_agent(settings, llm, &cwd, extra_instructions)
            .with_cancel_token(hub.cancel_token())
            .with_approval(hub.approval_fn(gate(args.allow))),
    );

    let bind_ip = if args.local {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    };
    let listener = tokio::net::TcpListener::bind(SocketAddr::new(bind_ip, args.port))
        .await
        .with_context(|| {
            format!(
                "couldn't listen on port {} (is phazeai remote already running? try --port {})",
                args.port,
                args.port.wrapping_add(1).max(1024)
            )
        })?;
    let port = listener.local_addr()?.port();

    let address = if args.local {
        remote::phone_url(SocketAddr::new(bind_ip, port))
    } else {
        match remote::lan_address() {
            Some(ip) => remote::phone_url(SocketAddr::new(ip, port)),
            None => format!("http://<this computer's address>:{port}/"),
        }
    };
    let code = hub.pairing_code();
    println!();
    println!("  Phaze remote is running in {}", cwd.display());
    println!(
        "  Model: {} ({})",
        settings.llm.model,
        settings.llm.provider.slug()
    );
    println!();
    println!("  On your phone, open   {address}");
    println!("  and type the code     {} {}", &code[..4], &code[4..]);
    println!();
    if args.local {
        println!("  Listening on this computer only; reach it through your tunnel.");
    } else {
        println!("  The phone must be on the same network. The connection is not");
        println!("  encrypted, so use a network you trust (or --local with a tunnel).");
    }
    println!(
        "  Runs without asking: {}. Everything else waits for Allow on the phone.",
        match args.allow {
            Allow::Read => "reading files and read-only commands",
            Allow::Edit => "reading and editing files",
            Allow::All => "everything",
        }
    );
    println!(
        "  {}",
        phazeai_core::tools::command_sandbox::describe(&settings.sandbox)
    );
    println!("  Press Ctrl+C to stop.");
    println!();

    let echo = tokio::spawn(echo_events(hub.clone()));
    let result = tokio::select! {
        served = remote::serve(listener, hub.clone(), agent) => served.map_err(anyhow::Error::from),
        _ = tokio::signal::ctrl_c() => {
            hub.stop();
            println!("\n  Stopped phone control.");
            Ok(())
        }
    };
    echo.abort();
    result
}

/// Show on the computer what the phone does, one line each.
async fn echo_events(hub: Arc<Hub>) {
    let mut since = 0;
    let mut replying = false;
    loop {
        let batch = hub.wait_events(since, Duration::from_secs(60)).await;
        since = batch.next;
        for ev in batch.events {
            if let Some(line) = echo_line(&ev, &mut replying) {
                println!("{line}");
            }
        }
    }
}

/// The terminal line for a phone event; streamed text shows as one line per
/// reply, not every piece.
pub fn echo_line(ev: &Value, replying: &mut bool) -> Option<String> {
    let s = |k: &str| crate::text::sanitize(ev.get(k).and_then(Value::as_str).unwrap_or(""));
    let kind = ev.get("type").and_then(Value::as_str).unwrap_or("");
    let was_replying = std::mem::replace(replying, kind == "text");
    Some(match kind {
        "prompt" => format!("  phone › {}", one_line(&s("text"))),
        "text" if was_replying => return None,
        "text" => "  agent is replying…".to_string(),
        "tool_start" => format!("    ▸ {}", s("name")),
        "tool_result" if ev.get("ok") == Some(&Value::Bool(false)) => {
            format!("    ✗ {} failed", s("name"))
        }
        "approval" => format!("    ? waiting for the phone: {}", s("call")),
        "approval_done" => {
            let allowed = ev.get("allowed") == Some(&Value::Bool(true));
            format!(
                "    {} on the phone",
                if allowed { "✓ allowed" } else { "✗ denied" }
            )
        }
        "pair_failed" => format!(
            "  ! a wrong pairing code was typed ({} tries left)",
            ev.get("left").and_then(Value::as_u64).unwrap_or(0)
        ),
        "stopping" => "  stopping (asked on the phone)".to_string(),
        "error" => format!("  error: {}", one_line(&s("message"))),
        "done" if ev.get("ok") == Some(&Value::Bool(true)) => "  done".to_string(),
        "done" if s("error").is_empty() => "  stopped by the error above".to_string(),
        "done" => format!("  failed: {}", one_line(&s("error"))),
        _ => return None,
    })
}

fn one_line(text: &str) -> String {
    let first = text.lines().next().unwrap_or("");
    let clipped: String = first.chars().take(100).collect();
    if clipped.len() < text.len() {
        format!("{clipped}…")
    } else {
        clipped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_allow_level_decides_what_runs_unasked() {
        let read = gate(Allow::Read);
        assert_eq!(
            read("read_file", &json!({ "path": "src/main.rs" })),
            Gate::Run
        );
        assert_eq!(
            read("edit_file", &json!({ "path": "src/main.rs" })),
            Gate::Ask {
                call: "edit_file: src/main.rs".into(),
                risk: "changes files".into()
            }
        );
        let edit = gate(Allow::Edit);
        assert_eq!(
            edit("edit_file", &json!({ "path": "src/main.rs" })),
            Gate::Run
        );
        assert!(matches!(
            edit("bash", &json!({ "command": "cargo publish" })),
            Gate::Ask { .. }
        ));
        let all = gate(Allow::All);
        assert_eq!(
            all("bash", &json!({ "command": "cargo publish" })),
            Gate::Run
        );
    }

    #[test]
    fn the_phone_question_is_one_clean_line() {
        let Gate::Ask { call, .. } = gate(Allow::Read)(
            "bash",
            &json!({ "command": "rm -rf build\x1b[2J\necho more" }),
        ) else {
            panic!("a command that deletes asks");
        };
        assert_eq!(call, "bash: rm -rf build …");
    }

    #[test]
    fn the_terminal_shows_one_line_per_step() {
        let mut replying = false;
        let lines: Vec<String> = [
            json!({ "type": "prompt", "text": "fix the tests\nplease" }),
            json!({ "type": "text", "text": "Looking" }),
            json!({ "type": "text", "text": " now" }),
            json!({ "type": "tool_start", "name": "bash" }),
            json!({ "type": "approval", "call": "bash: cargo test" }),
            json!({ "type": "approval_done", "allowed": true }),
            json!({ "type": "text", "text": "Fixed." }),
            json!({ "type": "state", "busy": false }),
            json!({ "type": "done", "ok": true }),
        ]
        .iter()
        .filter_map(|ev| echo_line(ev, &mut replying))
        .collect();
        assert_eq!(
            lines,
            [
                "  phone › fix the tests…",
                "  agent is replying…",
                "    ▸ bash",
                "    ? waiting for the phone: bash: cargo test",
                "    ✓ allowed on the phone",
                "  agent is replying…",
                "  done",
            ]
        );
    }
}
