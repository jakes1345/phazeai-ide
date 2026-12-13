//! The `browser` tool: the agent tries a web app in a real browser on this
//! machine ([`crate::browser`]). One tab is kept for the whole process, so a
//! login or a filled form carries on from one call, and one agent run, to
//! the next. Every action that changes the page answers with a fresh
//! snapshot and any new console errors, so the model rarely needs a second
//! call to see what happened.

use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::{json, Value};

use crate::browser::{Browser, BrowserSettings, KEY_NAMES};
use crate::error::PhazeError;
use crate::tools::traits::{Tool, ToolResult};

/// The agent's browser tab, started on first use.
static BROWSER: Mutex<Option<Browser>> = Mutex::new(None);

pub struct BrowserTool;

/// The actions that only look at the page.
pub const READ_ACTIONS: &[&str] = &["snapshot", "console", "screenshot"];

fn tool_error(msg: impl Into<String>) -> PhazeError {
    PhazeError::tool("browser", msg.into())
}

/// Refuse a `file://` address the privacy policy denies, so the browser
/// can't be used to read what the file tools may not.
fn check_url(url: &str, policy: &crate::privacy::PrivacyPolicy) -> Result<(), String> {
    let lower = url.trim().to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("file://") {
        let raw = &url.trim()[url.trim().len() - rest.len()..];
        let path = PathBuf::from(percent_decode(raw.split(['?', '#']).next().unwrap_or("")));
        if policy.is_denied(&path) {
            return Err(format!(
                "{} is denied by the privacy policy (.phazeai/privacy.toml)",
                path.display()
            ));
        }
        return Ok(());
    }
    let ok = ["http://", "https://", "about:", "data:"]
        .iter()
        .any(|p| lower.starts_with(p));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "{url} is not a web address; use http://, https:// or file://"
        ))
    }
}

/// `%XX` escapes in a `file://` path.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Where screenshots go.
fn screenshot_path() -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    std::env::temp_dir()
        .join("phazeai-browser")
        .join(format!("shot-{stamp}.png"))
}

/// The console lines since the last call, as text (`None` when there are none).
fn console_text(browser: &Browser, only_problems: bool) -> Option<String> {
    let lines: Vec<String> = browser
        .console()
        .into_iter()
        .filter(|l| !only_problems || matches!(l.level.as_str(), "error" | "exception" | "warning"))
        .map(|l| format!("[{}] {}", l.level, l.text))
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Run `action` with `params` on the agent's tab, starting the browser when
/// needed. Blocking: called off the async runtime.
fn run(action: &str, params: &Value) -> Result<Value, String> {
    let mut slot = BROWSER
        .lock()
        .map_err(|_| "the browser lock was poisoned")?;
    if action == "close" {
        let was_open = slot.take().is_some();
        return Ok(json!({"closed": was_open}));
    }
    if slot.as_ref().is_some_and(|b| !b.is_alive()) {
        *slot = None;
    }
    if slot.is_none() {
        let settings: BrowserSettings = crate::config::Settings::load().browser;
        *slot = Some(Browser::launch(&settings)?);
    }
    let browser = slot.as_ref().expect("set above");
    let reference = || -> Result<u32, String> {
        params["ref"]
            .as_u64()
            .and_then(|r| u32::try_from(r).ok())
            .ok_or_else(|| format!("{action} needs `ref`, an element number from the snapshot"))
    };
    match action {
        "open" => {
            let url = params["url"].as_str().ok_or("open needs `url`")?;
            check_url(url, &crate::privacy::active())?;
            browser.open(url)?;
        }
        "click" => browser.click(reference()?)?,
        "type" => {
            let text = params["text"].as_str().ok_or("type needs `text`")?;
            let append = params["append"].as_bool().unwrap_or(false);
            let submit = params["submit"].as_bool().unwrap_or(false);
            browser.type_text(reference()?, text, append, submit)?;
        }
        "press" => browser.press(params["key"].as_str().ok_or("press needs `key`")?)?,
        "back" => browser.back()?,
        "snapshot" => {}
        "console" => {
            return Ok(json!({
                "console": console_text(browser, false)
                    .unwrap_or_else(|| "(nothing printed since the last look)".into())
            }))
        }
        "screenshot" => {
            let path = screenshot_path();
            browser.screenshot(&path)?;
            return Ok(json!({
                "saved": path.display().to_string(),
                "note": "Saved for the user to look at; describe the page from a snapshot."
            }));
        }
        other => {
            return Err(format!(
                "unknown action {other:?}; use open, snapshot, click, type, press, back, console, screenshot or close"
            ))
        }
    }
    let mut out = json!({ "page": browser.snapshot()? });
    if let Some(problems) = console_text(browser, true) {
        out["console_problems"] = json!(problems);
    }
    Ok(out)
}

#[async_trait::async_trait]
impl Tool for BrowserTool {
    fn name(&self) -> &str {
        "browser"
    }

    fn summary(&self) -> Option<&str> {
        Some("Try a web app in a real browser: open, click, type, read the console")
    }

    fn description(&self) -> &str {
        "Drive a real Chrome-family browser on this machine to try a web page the way a person \
         would, e.g. the app you are building at http://localhost. `open` a URL, then act on \
         elements by the numbers the snapshot lists: `click`, `type` (replaces the field's text; \
         `submit` presses Enter after), `press` a key, `back`. Each of those answers with the page \
         again and any new console errors. `snapshot` re-reads the page, `console` returns \
         everything the page logged since the last look, `screenshot` saves a PNG for the user, \
         `close` closes the browser. The browser keeps its own profile, separate from the user's."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["open", "snapshot", "click", "type", "press", "back",
                             "console", "screenshot", "close"]
                },
                "url": {"type": "string", "description": "For open: http://, https:// or file://"},
                "ref": {"type": "integer", "description": "For click and type: the element's number in the latest snapshot"},
                "text": {"type": "string", "description": "For type"},
                "submit": {"type": "boolean", "description": "For type: press Enter afterwards"},
                "append": {"type": "boolean", "description": "For type: add to the field's text instead of replacing it"},
                "key": {"type": "string", "description": format!("For press: one of {}", KEY_NAMES.join(", "))}
            },
            "required": ["action"]
        })
    }

    async fn execute(&self, params: Value) -> ToolResult {
        let action = params["action"]
            .as_str()
            .ok_or_else(|| tool_error("Missing required parameter: action"))?
            .to_string();
        tokio::task::spawn_blocking(move || run(&action, &params))
            .await
            .map_err(|e| tool_error(format!("the browser task failed: {e}")))?
            .map_err(tool_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_addresses_and_allowed_files_are_opened() {
        let dir = tempfile::tempdir().unwrap();
        let policy =
            crate::privacy::PrivacyPolicy::parse(dir.path(), "deny = [\"secret/**\"]\n").unwrap();
        let root = policy.root().unwrap().to_path_buf();
        let ok = |u: &str| check_url(u, &policy).is_ok();
        assert!(ok("http://localhost:3000/"));
        assert!(ok("https://example.com"));
        assert!(ok("about:blank"));
        assert!(!ok("javascript:alert(1)"));
        assert!(!ok("chrome://settings"));
        assert!(!ok("ftp://x"));
        let file = |p: &str| format!("file://{}", root.join(p).display());
        assert!(ok(&file("site/index.html")));
        assert!(!ok(&file("secret/keys.html")));
        assert!(!ok(&file("secret/keys.html").replace("keys", "k%65ys")));
        assert_eq!(percent_decode("/a%20b/c%2Fd"), "/a b/c/d");
        assert_eq!(percent_decode("/100%"), "/100%");
    }
}
