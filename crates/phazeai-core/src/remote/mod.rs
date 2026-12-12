//! Phone control: drive the agent running on this computer from a phone's
//! browser on the same network. Nothing leaves the network and nothing is
//! installed on the phone.
//!
//! The computer shows an address and an 8-character pairing code. The phone
//! opens the address, types the code once, and gets a session token (kept
//! in the phone's browser) that every later request carries as
//! `Authorization: Bearer`. From then on the phone can send requests, watch
//! the reply and tool calls stream in, answer the approvals the agent asks
//! for, and stop a run.
//!
//! Security, in short:
//! - The token is 244 random bits, compared in constant time. Five wrong
//!   pairing codes lock pairing until a restart.
//! - The token travels in a header, never a cookie, and every POST must be
//!   `application/json`, so another web page the phone has open can't make
//!   requests with it (a browser asks first, and this server says no).
//! - The page is served with a strict Content-Security-Policy and only ever
//!   puts text into the page as text, so the agent's output can't run code.
//! - Plain HTTP: anyone on the same network who can watch its traffic can
//!   read it. Use it on a network you trust, or bind to localhost (`--local`)
//!   and reach it through a private tunnel such as Tailscale or SSH.

mod http;
mod hub;
mod page;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub use hub::{Batch, Busy, Gate, GateFn, Hub, PairResult, MAX_PAIR_FAILURES};

use crate::agent::Agent;
use http::{read_request, ReadError, Request, Response};

/// How long a phone's poll for events is held open when nothing happens.
const POLL_WAIT: Duration = Duration::from_secs(25);
/// How long a connection may take to send its request.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// After answering, how long and how much of what the client still sends is
/// read and thrown away before closing.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
const DRAIN_LIMIT: usize = 1024 * 1024;
/// Connections served at once; more are closed straight away.
const MAX_CONNECTIONS: usize = 64;

/// The address this computer has on its local network (the one its default
/// route goes out on), for the phone to open. `None` when offline.
///
/// No packet is sent: connecting a UDP socket only picks the route.
pub fn lan_address() -> Option<IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    // 192.0.2.1 is TEST-NET-1, reserved for documentation; never contacted.
    socket.connect("192.0.2.1:80").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_unspecified() && !ip.is_loopback()).then_some(ip)
}

/// Serve phone control on `listener` until it fails. `agent` must have been
/// built with the hub's [`Hub::cancel_token`] and [`Hub::approval_fn`].
pub async fn serve(listener: TcpListener, hub: Arc<Hub>, agent: Arc<Agent>) -> std::io::Result<()> {
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        let (stream, _peer) = listener.accept().await?;
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let hub = hub.clone();
        let agent = agent.clone();
        tokio::spawn(async move {
            handle(stream, &hub, &agent).await;
            drop(permit);
        });
    }
}

async fn handle(mut stream: TcpStream, hub: &Arc<Hub>, agent: &Arc<Agent>) {
    let response = match tokio::time::timeout(READ_TIMEOUT, read_request(&mut stream)).await {
        Ok(Ok(req)) => route(&req, hub, agent).await,
        Ok(Err(ReadError::TooLarge)) => Response::error(413, "request too large"),
        Ok(Err(ReadError::Malformed)) => Response::error(400, "bad request"),
        Ok(Err(ReadError::Closed)) | Err(_) => return,
    };
    let _ = stream.write_all(&response.to_bytes()).await;
    let _ = stream.shutdown().await;
    // Read what the client still sends (a body too large to take, say), so
    // closing doesn't reset the connection and lose the answer before the
    // client reads it.
    let mut sink = [0u8; 8192];
    let mut drained = 0usize;
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, async {
        while drained < DRAIN_LIMIT {
            match stream.read(&mut sink).await {
                Ok(0) | Err(_) => break,
                Ok(n) => drained += n,
            }
        }
    })
    .await;
}

/// Answer one request.
pub(crate) async fn route(req: &Request, hub: &Arc<Hub>, agent: &Arc<Agent>) -> Response {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") => Response::asset("text/html; charset=utf-8", page::HTML),
        ("GET", "/app.js") => Response::asset("text/javascript; charset=utf-8", page::JS),
        ("GET", "/app.css") => Response::asset("text/css; charset=utf-8", page::CSS),
        ("GET", "/manifest.json") => Response::asset("application/manifest+json", page::MANIFEST),
        ("POST", "/api/pair") => {
            let body = match json_body(req) {
                Ok(body) => body,
                Err(resp) => return resp,
            };
            let code = body.get("code").and_then(Value::as_str).unwrap_or("");
            match hub.pair(code) {
                PairResult::Paired(token) => Response::json(200, &json!({ "token": token })),
                PairResult::Wrong { left } => Response::json(
                    403,
                    &json!({ "error": "That code isn't right.", "left": left }),
                ),
                PairResult::Locked => Response::error(
                    429,
                    "Too many wrong codes. Restart phazeai remote on the computer to pair again.",
                ),
            }
        }
        (_, path) if path.starts_with("/api/") => api(req, hub, agent).await,
        (_, "/" | "/app.js" | "/app.css" | "/manifest.json") => {
            Response::error(405, "method not allowed")
        }
        _ => Response::error(404, "not found"),
    }
}

/// The requests that need the session token.
async fn api(req: &Request, hub: &Arc<Hub>, agent: &Arc<Agent>) -> Response {
    if !hub.authorized(req.header("authorization")) {
        return Response::error(401, "not paired");
    }
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/events") => {
            let since = req
                .query_value("since")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            Response::json(200, &hub.wait_events(since, POLL_WAIT).await.to_json())
        }
        ("POST", "/api/prompt") => {
            let body = match json_body(req) {
                Ok(body) => body,
                Err(resp) => return resp,
            };
            let text = body
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                return Response::error(400, "empty request");
            }
            match hub.start_run(agent.clone(), text.to_string()) {
                Ok(_) => Response::json(202, &json!({ "started": true })),
                Err(Busy) => Response::error(409, "Still working on the last request."),
            }
        }
        ("POST", "/api/approve") => {
            let body = match json_body(req) {
                Ok(body) => body,
                Err(resp) => return resp,
            };
            let (Some(id), Some(allow)) = (
                body.get("id").and_then(Value::as_u64),
                body.get("allow").and_then(Value::as_bool),
            ) else {
                return Response::error(400, "need id and allow");
            };
            if hub.answer(id, allow) {
                Response::json(200, &json!({ "ok": true }))
            } else {
                Response::error(404, "That question was already answered.")
            }
        }
        ("POST", "/api/stop") => {
            if let Err(resp) = json_body(req) {
                return resp;
            }
            Response::json(200, &json!({ "stopping": hub.stop() }))
        }
        (_, "/api/events" | "/api/prompt" | "/api/approve" | "/api/stop") => {
            Response::error(405, "method not allowed")
        }
        _ => Response::error(404, "not found"),
    }
}

/// The JSON body of a POST. Anything not sent as `application/json` is
/// refused: a browser only sends that from another site after asking this
/// server first (a CORS preflight), which it never allows.
fn json_body(req: &Request) -> Result<Value, Response> {
    let json_type = req
        .header("content-type")
        .map(|t| {
            t.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("application/json")
        })
        .unwrap_or(false);
    if !json_type {
        return Err(Response::error(415, "send application/json"));
    }
    if req.body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&req.body).map_err(|_| Response::error(400, "bad JSON"))
}

/// The address to show for the phone to open.
pub fn phone_url(addr: SocketAddr) -> String {
    match addr.ip() {
        IpAddr::V6(ip) => format!("http://[{ip}]:{}/", addr.port()),
        IpAddr::V4(ip) => format!("http://{ip}:{}/", addr.port()),
    }
}

#[cfg(test)]
mod tests;
