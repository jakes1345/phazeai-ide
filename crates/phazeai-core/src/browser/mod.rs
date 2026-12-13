//! Browser use: the agent drives a real Chrome-family browser on this
//! machine (Chrome, Chromium, Edge or Brave) through the DevTools protocol,
//! to try a web app the way a person would: open a page, click, type, press
//! keys, read what the page shows and what its console printed, and save a
//! screenshot.
//!
//! The browser runs with its own profile (`~/.cache/phazeai/browser-profile`
//! on Linux), not the user's everyday one, so the agent never sees their
//! signed-in sessions; a login made there for a dev app stays for next time.
//! It shows its window when the machine has a display (`[browser]
//! show_window`), and runs headless otherwise. No new dependencies: the
//! WebSocket client is [`ws`], the protocol is [`cdp`].

pub mod cdp;
pub mod ws;

use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use cdp::{Connection, ConsoleLine};

/// How long one protocol call may take.
const CALL: Duration = Duration::from_secs(30);
/// How long a page may take to load.
const LOAD: Duration = Duration::from_secs(30);
/// How long the browser may take to start.
const START: Duration = Duration::from_secs(30);
/// The most page text a snapshot carries.
const SNAPSHOT_TEXT: usize = 6_000;
/// The most elements a snapshot lists.
const SNAPSHOT_ELEMENTS: usize = 150;

/// The `[browser]` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserSettings {
    /// The browser to run. Empty: the first Chrome, Chromium, Edge or Brave
    /// found ([`find_browser`]).
    pub path: String,
    /// Show the browser's window when the machine has a display, so you can
    /// watch. Off, or no display: it runs headless.
    pub show_window: bool,
    /// The profile folder the browser keeps its state in. Empty: the agent's
    /// own ([`profile_dir`]), never the user's everyday profile.
    pub profile: String,
}

impl Default for BrowserSettings {
    fn default() -> Self {
        Self {
            path: String::new(),
            show_window: true,
            profile: String::new(),
        }
    }
}

impl BrowserSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Executable names tried on `PATH`, in order.
const NAMES: &[&str] = &[
    "google-chrome",
    "google-chrome-stable",
    "chromium",
    "chromium-browser",
    "microsoft-edge",
    "microsoft-edge-stable",
    "brave-browser",
    "chrome",
];

/// Where browsers install outside `PATH`.
fn install_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if cfg!(target_os = "macos") {
        for app in [
            "Google Chrome.app/Contents/MacOS/Google Chrome",
            "Chromium.app/Contents/MacOS/Chromium",
            "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "Brave Browser.app/Contents/MacOS/Brave Browser",
        ] {
            out.push(Path::new("/Applications").join(app));
            if let Some(home) = dirs::home_dir() {
                out.push(home.join("Applications").join(app));
            }
        }
    }
    if cfg!(windows) {
        for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Some(base) = std::env::var_os(var) {
                let base = PathBuf::from(base);
                out.push(base.join(r"Google\Chrome\Application\chrome.exe"));
                out.push(base.join(r"Microsoft\Edge\Application\msedge.exe"));
                out.push(base.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"));
            }
        }
    }
    out
}

/// Whether `path` is Ubuntu's stand-in script that only asks for the snap.
fn is_snap_stub(path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    bytes.len() < 16 * 1024
        && bytes.starts_with(b"#!")
        && String::from_utf8_lossy(&bytes).contains("snap install")
}

/// The browser to run: `configured` when set (a path, or a name on
/// `PATH`), otherwise the first Chrome-family browser installed.
pub fn find_browser(configured: &str) -> Option<PathBuf> {
    let on_path = |name: &str| -> Option<PathBuf> {
        let exe = if cfg!(windows) && !name.ends_with(".exe") {
            format!("{name}.exe")
        } else {
            name.to_string()
        };
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join(&exe))
            .find(|p| p.is_file() && !is_snap_stub(p))
    };
    let configured = configured.trim();
    if !configured.is_empty() {
        let p = PathBuf::from(configured);
        return if p.is_file() {
            Some(p)
        } else {
            on_path(configured)
        };
    }
    NAMES
        .iter()
        .find_map(|n| on_path(n))
        .or_else(|| install_paths().into_iter().find(|p| p.is_file()))
}

/// Whether a window can be shown here.
fn has_display() -> bool {
    if cfg!(target_os = "linux") {
        std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
    } else {
        true
    }
}

/// The profile folder the agent's browser uses.
pub fn profile_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(crate::constants::paths::CONFIG_DIR)
        .join("browser-profile")
}

/// The DevTools address a browser running on `profile` wrote down, if any.
fn devtools_url(profile: &Path) -> Option<String> {
    let text = std::fs::read_to_string(profile.join("DevToolsActivePort")).ok()?;
    let mut lines = text.lines();
    let port: u16 = lines.next()?.trim().parse().ok()?;
    let path = lines.next()?.trim();
    path.starts_with('/')
        .then(|| format!("ws://127.0.0.1:{port}{path}"))
}

/// A browser session: one tab the agent works in.
pub struct Browser {
    conn: Connection,
    session: String,
    target: String,
    /// The browser process, when this session started it.
    child: Option<Child>,
}

impl Browser {
    /// Start the browser (or join the one already running on the agent's
    /// profile) and open a tab.
    pub fn launch(settings: &BrowserSettings) -> Result<Self, String> {
        let profile = match settings.profile.trim() {
            "" => profile_dir(),
            p => PathBuf::from(p),
        };
        std::fs::create_dir_all(&profile)
            .map_err(|e| format!("couldn't create {}: {e}", profile.display()))?;

        // A browser still running on this profile (an earlier session's):
        // use it rather than start a second one, which the profile refuses.
        if let Some(url) = devtools_url(&profile) {
            if let Ok((w, r)) = ws::connect(&url, Duration::from_secs(2)) {
                return Self::open_tab(Connection::start(w, r), None);
            }
        }
        let _ = std::fs::remove_file(profile.join("DevToolsActivePort"));

        let exe = find_browser(&settings.path).ok_or_else(|| {
            "No Chrome, Chromium, Edge or Brave was found. Install one, or set \
             [browser] path in config.toml to the browser's executable."
                .to_string()
        })?;
        let mut cmd = crate::process::std_command(&exe);
        cmd.arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile.display()))
            .args([
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-sync",
                "--window-size=1280,900",
            ]);
        if !(settings.show_window && has_display()) {
            cmd.arg("--headless=new");
        }
        // A sandbox Chrome can't set up (as root, or in some containers)
        // makes it exit at once; only then is it turned off.
        if is_root() {
            cmd.arg("--no-sandbox");
        }
        // What the browser prints goes to a log beside its profile, quoted
        // when it fails to start.
        let log = profile.join("browser.log");
        let stderr = std::fs::File::create(&log)
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null());
        cmd.arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("couldn't start {}: {e}", exe.display()))?;

        let deadline = Instant::now() + START;
        let url = loop {
            if let Some(url) = devtools_url(&profile) {
                break url;
            }
            if let Ok(Some(status)) = child.try_wait() {
                return Err(format!(
                    "{} exited at start ({status}){}",
                    exe.display(),
                    log_tail(&log)
                ));
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{} did not start in time{}",
                    exe.display(),
                    log_tail(&log)
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let (w, r) = match ws::connect(&url, Duration::from_secs(10)) {
            Ok(pair) => pair,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("couldn't connect to the browser: {e}"));
            }
        };
        Self::open_tab(Connection::start(w, r), Some(child))
    }

    fn open_tab(conn: Connection, child: Option<Child>) -> Result<Self, String> {
        let target = conn.call(
            None,
            "Target.createTarget",
            json!({"url": "about:blank"}),
            CALL,
        )?;
        let target = target["targetId"]
            .as_str()
            .ok_or("the browser opened no tab")?
            .to_string();
        let attached = conn.call(
            None,
            "Target.attachToTarget",
            json!({"targetId": target, "flatten": true}),
            CALL,
        )?;
        let session = attached["sessionId"]
            .as_str()
            .ok_or("couldn't attach to the tab")?
            .to_string();
        let browser = Self {
            conn,
            session,
            target,
            child,
        };
        for domain in ["Page.enable", "Runtime.enable", "Log.enable"] {
            browser.call(domain, json!({}))?;
        }
        Ok(browser)
    }

    /// Whether the browser is still there to talk to.
    pub fn is_alive(&self) -> bool {
        !self.conn.is_closed()
    }

    fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        self.conn.call(Some(&self.session), method, params, CALL)
    }

    /// Run `expression` in the page and return its value.
    pub fn eval(&self, expression: &str) -> Result<Value, String> {
        let r = self.call(
            "Runtime.evaluate",
            json!({"expression": expression, "returnByValue": true, "awaitPromise": true}),
        )?;
        if let Some(e) = r.get("exceptionDetails") {
            let msg = e["exception"]["description"]
                .as_str()
                .or(e["text"].as_str())
                .unwrap_or("the script failed");
            return Err(msg.to_string());
        }
        Ok(r["result"]["value"].clone())
    }

    /// Go to `url` and wait for it to load.
    pub fn open(&self, url: &str) -> Result<(), String> {
        self.conn.clear_events();
        let r = self.call("Page.navigate", json!({"url": url}))?;
        if let Some(err) = r["errorText"].as_str().filter(|e| !e.is_empty()) {
            return Err(format!("couldn't open {url}: {err}"));
        }
        // A jump within the same page has no loader and fires no load event.
        if r.get("loaderId").is_some() {
            self.conn
                .wait_event(Some(&self.session), "Page.loadEventFired", LOAD);
        }
        self.settle();
        Ok(())
    }

    /// Wait for whatever the last action started (a navigation, a redraw).
    fn settle(&self) {
        std::thread::sleep(Duration::from_millis(250));
        let deadline = Instant::now() + LOAD;
        while Instant::now() < deadline {
            match self.eval("document.readyState") {
                Ok(v) if v == "complete" => return,
                // A navigation in progress replaces the page under us.
                _ => std::thread::sleep(Duration::from_millis(150)),
            }
        }
    }

    /// The page as the agent reads it: title, address, text and numbered
    /// elements it can act on.
    pub fn snapshot(&self) -> Result<String, String> {
        let v = self.eval(&snapshot_script())?;
        Ok(format_snapshot(&v))
    }

    /// The center of element `r` on screen, after scrolling it into view.
    fn element_center(&self, r: u32) -> Result<(f64, f64), String> {
        let v = self.eval(&format!(
            "(() => {{ const el = document.querySelector('[data-phaze-ref=\"{r}\"]'); \
             if (!el) return null; el.scrollIntoView({{block: 'center', inline: 'center'}}); \
             const b = el.getBoundingClientRect(); \
             return [b.left + b.width / 2, b.top + b.height / 2]; }})()"
        ))?;
        match (v[0].as_f64(), v[1].as_f64()) {
            (Some(x), Some(y)) => Ok((x, y)),
            _ => Err(format!(
                "There is no element [{r}] on the page now. Take a new snapshot and use its numbers."
            )),
        }
    }

    /// Click element `r` with the mouse, as a person would.
    pub fn click(&self, r: u32) -> Result<(), String> {
        let (x, y) = self.element_center(r)?;
        self.conn.clear_events();
        for (kind, count) in [("mouseMoved", 0), ("mousePressed", 1), ("mouseReleased", 1)] {
            self.call(
                "Input.dispatchMouseEvent",
                json!({"type": kind, "x": x, "y": y, "button": "left", "clickCount": count}),
            )?;
        }
        self.settle();
        Ok(())
    }

    /// Type `text` into element `r`, replacing what it holds unless
    /// `append`; then press Enter when `submit`.
    pub fn type_text(&self, r: u32, text: &str, append: bool, submit: bool) -> Result<(), String> {
        self.click(r)?;
        if !append {
            self.eval(&format!(
                "(() => {{ const el = document.querySelector('[data-phaze-ref=\"{r}\"]'); \
                 if (!el) return; el.focus(); \
                 if (typeof el.select === 'function') {{ el.select(); return; }} \
                 const range = document.createRange(); range.selectNodeContents(el); \
                 const s = getSelection(); s.removeAllRanges(); s.addRange(range); }})()"
            ))?;
        }
        self.call("Input.insertText", json!({"text": text}))?;
        if submit {
            self.press("Enter")?;
        } else {
            self.settle();
        }
        Ok(())
    }

    /// Press a named key (`Enter`, `Tab`, `Escape`, arrows, …).
    pub fn press(&self, key: &str) -> Result<(), String> {
        let (key, code, key_code, text) = key_info(key)
            .ok_or_else(|| format!("unknown key {key:?}; use one of {}", KEY_NAMES.join(", ")))?;
        self.conn.clear_events();
        let down = if text.is_empty() {
            "rawKeyDown"
        } else {
            "keyDown"
        };
        let mut params = json!({"type": down, "key": key, "code": code,
            "windowsVirtualKeyCode": key_code, "nativeVirtualKeyCode": key_code});
        if !text.is_empty() {
            params["text"] = json!(text);
            params["unmodifiedText"] = json!(text);
        }
        self.call("Input.dispatchKeyEvent", params)?;
        self.call(
            "Input.dispatchKeyEvent",
            json!({"type": "keyUp", "key": key, "code": code,
                "windowsVirtualKeyCode": key_code, "nativeVirtualKeyCode": key_code}),
        )?;
        self.settle();
        Ok(())
    }

    /// Go back one page.
    pub fn back(&self) -> Result<(), String> {
        self.conn.clear_events();
        self.eval("history.back()")?;
        self.settle();
        Ok(())
    }

    /// Save what the tab shows as a PNG at `path`.
    pub fn screenshot(&self, path: &Path) -> Result<(), String> {
        let r = self.call("Page.captureScreenshot", json!({"format": "png"}))?;
        let data = r["data"].as_str().ok_or("the browser sent no image")?;
        let bytes = ws::base64_decode(data).ok_or("the image data was malformed")?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        std::fs::write(path, bytes).map_err(|e| format!("couldn't save {}: {e}", path.display()))
    }

    /// The console lines and page errors since the last call.
    pub fn console(&self) -> Vec<ConsoleLine> {
        self.conn.take_console()
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.conn.call(
            None,
            "Target.closeTarget",
            json!({"targetId": self.target}),
            Duration::from_secs(2),
        );
        if let Some(mut child) = self.child.take() {
            let _ = self
                .conn
                .call(None, "Browser.close", json!({}), Duration::from_secs(2));
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = child.try_wait() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        self.conn.close();
    }
}

/// The last lines the browser printed, for an error message.
fn log_tail(log: &Path) -> String {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = &lines[lines.len().saturating_sub(5)..];
    if tail.is_empty() {
        String::new()
    } else {
        format!(": {}", tail.join(" | "))
    }
}

fn is_root() -> bool {
    #[cfg(unix)]
    {
        extern "C" {
            fn geteuid() -> u32;
        }
        // SAFETY: geteuid takes no arguments, cannot fail and touches no memory.
        unsafe { geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Key names [`Browser::press`] knows.
pub const KEY_NAMES: &[&str] = &[
    "Enter",
    "Tab",
    "Escape",
    "Backspace",
    "Delete",
    "ArrowUp",
    "ArrowDown",
    "ArrowLeft",
    "ArrowRight",
    "Home",
    "End",
    "PageUp",
    "PageDown",
    "Space",
];

/// (key, code, Windows key code, text typed) for a key name.
fn key_info(name: &str) -> Option<(&'static str, &'static str, u32, &'static str)> {
    Some(match name.trim() {
        n if n.eq_ignore_ascii_case("enter") || n.eq_ignore_ascii_case("return") => {
            ("Enter", "Enter", 13, "\r")
        }
        n if n.eq_ignore_ascii_case("tab") => ("Tab", "Tab", 9, ""),
        n if n.eq_ignore_ascii_case("escape") || n.eq_ignore_ascii_case("esc") => {
            ("Escape", "Escape", 27, "")
        }
        n if n.eq_ignore_ascii_case("backspace") => ("Backspace", "Backspace", 8, ""),
        n if n.eq_ignore_ascii_case("delete") => ("Delete", "Delete", 46, ""),
        n if n.eq_ignore_ascii_case("arrowup") => ("ArrowUp", "ArrowUp", 38, ""),
        n if n.eq_ignore_ascii_case("arrowdown") => ("ArrowDown", "ArrowDown", 40, ""),
        n if n.eq_ignore_ascii_case("arrowleft") => ("ArrowLeft", "ArrowLeft", 37, ""),
        n if n.eq_ignore_ascii_case("arrowright") => ("ArrowRight", "ArrowRight", 39, ""),
        n if n.eq_ignore_ascii_case("home") => ("Home", "Home", 36, ""),
        n if n.eq_ignore_ascii_case("end") => ("End", "End", 35, ""),
        n if n.eq_ignore_ascii_case("pageup") => ("PageUp", "PageUp", 33, ""),
        n if n.eq_ignore_ascii_case("pagedown") => ("PageDown", "PageDown", 34, ""),
        n if n.eq_ignore_ascii_case("space") => (" ", "Space", 32, " "),
        _ => return None,
    })
}

/// The page script behind [`Browser::snapshot`]: it numbers the visible
/// elements one can act on (`data-phaze-ref`) and returns them with the
/// page's text. Password fields never give their value.
fn snapshot_script() -> String {
    format!(
        r#"(() => {{
  const MAX = {SNAPSHOT_ELEMENTS}, TEXT = {SNAPSHOT_TEXT};
  const sel = 'a[href], button, input:not([type=hidden]), select, textarea, summary, ' +
    '[role=button], [role=link], [role=checkbox], [role=radio], [role=tab], [role=menuitem], ' +
    '[role=option], [role=switch], [contenteditable=""], [contenteditable=true], [onclick]';
  const shown = el => {{
    const r = el.getBoundingClientRect(), s = getComputedStyle(el);
    return r.width > 0 && r.height > 0 && s.visibility !== 'hidden' && s.display !== 'none';
  }};
  const clean = t => String(t || '').replace(/\s+/g, ' ').trim().slice(0, 80);
  document.querySelectorAll('[data-phaze-ref]').forEach(e => e.removeAttribute('data-phaze-ref'));
  const elements = []; let total = 0;
  for (const el of document.querySelectorAll(sel)) {{
    if (!shown(el) || el.disabled) continue;
    total++;
    if (elements.length >= MAX) continue;
    const ref = elements.length + 1;
    el.setAttribute('data-phaze-ref', String(ref));
    const tag = el.tagName.toLowerCase();
    const label = clean(el.getAttribute('aria-label') || (el.labels && el.labels[0] && el.labels[0].innerText)
      || el.getAttribute('placeholder') || el.getAttribute('title') || el.innerText || el.getAttribute('alt')
      || el.getAttribute('name') || (tag === 'input' && el.type !== 'password' ? el.value : ''));
    const item = {{ ref, tag, label, role: el.getAttribute('role') || '' }};
    if (tag === 'input') item.type = el.type;
    if (tag === 'a') item.href = el.getAttribute('href');
    if ((tag === 'input' || tag === 'textarea' || tag === 'select') && el.type !== 'password')
      item.value = clean(el.value);
    if (el.type === 'checkbox' || el.type === 'radio') item.checked = el.checked;
    elements.push(item);
  }}
  const body = document.body ? document.body.innerText : '';
  return {{ url: location.href, title: document.title,
    text: body.replace(/\n{{3,}}/g, '\n\n').slice(0, TEXT), textCut: body.length > TEXT,
    elements, more: total - elements.length }};
}})()"#
    )
}

/// The snapshot's value as text for the model.
pub fn format_snapshot(v: &Value) -> String {
    let mut out = format!(
        "Page: {} ({})\n",
        v["title"]
            .as_str()
            .filter(|t| !t.is_empty())
            .unwrap_or("(no title)"),
        v["url"].as_str().unwrap_or("")
    );
    let text = v["text"].as_str().unwrap_or("").trim();
    if !text.is_empty() {
        out.push_str("\nText:\n");
        out.push_str(text);
        if v["textCut"].as_bool() == Some(true) {
            out.push_str("\n…(page text cut)");
        }
        out.push('\n');
    }
    let elements = v["elements"].as_array().cloned().unwrap_or_default();
    if elements.is_empty() {
        out.push_str("\nNo elements to act on.\n");
        return out;
    }
    out.push_str("\nElements (pass the number as `ref`):\n");
    for e in &elements {
        let tag = e["tag"].as_str().unwrap_or("");
        let role = e["role"].as_str().unwrap_or("");
        let kind = match (tag, e["type"].as_str()) {
            ("a", _) => "link".to_string(),
            ("input", Some(t)) => format!("input type={t}"),
            _ if !role.is_empty() => role.to_string(),
            _ => tag.to_string(),
        };
        out.push_str(&format!("[{}] {kind}", e["ref"]));
        if let Some(label) = e["label"].as_str().filter(|l| !l.is_empty()) {
            out.push_str(&format!(" \"{label}\""));
        }
        if let Some(value) = e["value"].as_str() {
            out.push_str(&format!(" value=\"{value}\""));
        }
        if let Some(checked) = e["checked"].as_bool() {
            out.push_str(if checked {
                " (checked)"
            } else {
                " (not checked)"
            });
        }
        if let Some(href) = e["href"].as_str() {
            out.push_str(&format!(" -> {href}"));
        }
        out.push('\n');
    }
    if let Some(more) = v["more"].as_u64().filter(|m| *m > 0) {
        out.push_str(&format!("…and {more} more not listed.\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A stand-in for the browser's DevTools end, answering the calls a
    /// session makes the way Chrome does (events before the answer).
    fn fake_devtools(mut s: std::net::TcpStream) -> std::thread::JoinHandle<Vec<String>> {
        std::thread::spawn(move || {
            let mut methods = Vec::new();
            while let Ok((_, op, payload)) = ws::read_frame(&mut s) {
                if op == 0x8 {
                    break;
                }
                let msg: Value = serde_json::from_slice(&payload).unwrap();
                let method = msg["method"].as_str().unwrap().to_string();
                methods.push(method.clone());
                let in_tab = msg["sessionId"] == "S1";
                let mut events = Vec::new();
                let result = match method.as_str() {
                    "Target.createTarget" => json!({"targetId": "T1"}),
                    "Target.attachToTarget" => {
                        assert_eq!(msg["params"]["flatten"], true);
                        json!({"sessionId": "S1"})
                    }
                    "Page.enable" | "Runtime.enable" | "Log.enable" => {
                        assert!(in_tab, "{method} sent to the browser, not the tab");
                        json!({})
                    }
                    "Page.navigate" => {
                        assert!(in_tab);
                        if msg["params"]["url"].as_str().unwrap().contains(":1/") {
                            json!({"frameId": "F", "errorText": "net::ERR_CONNECTION_REFUSED"})
                        } else {
                            events.push(json!({"method": "Runtime.consoleAPICalled",
                                "sessionId": "S1", "params": {"type": "error",
                                "args": [{"type": "string", "value": "boom"}]}}));
                            events.push(json!({"method": "Page.loadEventFired",
                                "sessionId": "S1", "params": {}}));
                            json!({"frameId": "F", "loaderId": "L"})
                        }
                    }
                    "Runtime.evaluate" => {
                        let e = msg["params"]["expression"].as_str().unwrap();
                        if e == "document.readyState" {
                            json!({"result": {"type": "string", "value": "complete"}})
                        } else if e.contains("data-phaze-ref") && e.contains("elements") {
                            json!({"result": {"type": "object", "value": {
                                "url": "http://app/", "title": "App", "text": "Hi", "more": 0,
                                "elements": [{"ref": 1, "tag": "button", "label": "Go", "role": ""}]}}})
                        } else if e == "throw" {
                            json!({"result": {}, "exceptionDetails": {"text": "Uncaught",
                                "exception": {"description": "Error: nope"}}})
                        } else {
                            json!({"result": {"type": "undefined"}})
                        }
                    }
                    "Target.closeTarget" => json!({}),
                    other => panic!("unexpected call {other}"),
                };
                for ev in events {
                    s.write_all(&ws::server_text_frame(ev.to_string().as_bytes()))
                        .unwrap();
                }
                let answer = json!({"id": msg["id"], "result": result});
                s.write_all(&ws::server_text_frame(answer.to_string().as_bytes()))
                    .unwrap();
            }
            methods
        })
    }

    #[test]
    fn a_session_opens_its_own_tab_loads_pages_and_reads_them() {
        let (url, server) = ws::test_server();
        let (w, r) = ws::connect(&url, Duration::from_secs(5)).unwrap();
        let fake = fake_devtools(server.join().unwrap());
        let browser = Browser::open_tab(cdp::Connection::start(w, r), None).unwrap();

        browser.open("http://app/").unwrap();
        assert_eq!(
            browser.snapshot().unwrap(),
            "Page: App (http://app/)\n\nText:\nHi\n\nElements (pass the number as `ref`):\n[1] button \"Go\"\n"
        );
        let console = browser.console();
        assert_eq!(console.len(), 1, "{console:?}");
        assert_eq!(
            (console[0].level.as_str(), console[0].text.as_str()),
            ("error", "boom")
        );
        assert!(browser.console().is_empty(), "the console is read once");

        let err = browser.open("http://127.0.0.1:1/").unwrap_err();
        assert!(err.contains("ERR_CONNECTION_REFUSED"), "{err}");
        assert_eq!(browser.eval("throw").unwrap_err(), "Error: nope");

        drop(browser);
        let methods = fake.join().unwrap();
        assert_eq!(
            methods[..5],
            [
                "Target.createTarget",
                "Target.attachToTarget",
                "Page.enable",
                "Runtime.enable",
                "Log.enable"
            ]
        );
        assert_eq!(
            methods.last().map(String::as_str),
            Some("Target.closeTarget")
        );
    }

    #[test]
    fn a_snapshot_reads_as_a_numbered_list_without_secrets() {
        let v = json!({
            "url": "http://localhost:3000/login", "title": "Sign in",
            "text": "Welcome back", "textCut": false, "more": 2,
            "elements": [
                {"ref": 1, "tag": "input", "type": "email", "label": "Email", "value": "a@b.c", "role": ""},
                {"ref": 2, "tag": "input", "type": "password", "label": "Password", "role": ""},
                {"ref": 3, "tag": "input", "type": "checkbox", "label": "Remember me", "value": "on", "checked": false, "role": ""},
                {"ref": 4, "tag": "button", "label": "Sign in", "role": ""},
                {"ref": 5, "tag": "a", "label": "Forgot?", "href": "/reset", "role": ""},
                {"ref": 6, "tag": "div", "label": "Menu", "role": "button"}
            ]
        });
        let text = format_snapshot(&v);
        assert!(
            text.starts_with("Page: Sign in (http://localhost:3000/login)\n"),
            "{text}"
        );
        assert!(text.contains("Text:\nWelcome back\n"));
        assert!(text.contains("[1] input type=email \"Email\" value=\"a@b.c\"\n"));
        assert!(
            text.contains("[2] input type=password \"Password\"\n"),
            "{text}"
        );
        assert!(
            text.contains("[3] input type=checkbox \"Remember me\" value=\"on\" (not checked)\n")
        );
        assert!(text.contains("[4] button \"Sign in\"\n"));
        assert!(text.contains("[5] link \"Forgot?\" -> /reset\n"));
        assert!(text.contains("[6] button \"Menu\"\n"));
        assert!(text.ends_with("…and 2 more not listed.\n"));
        // The page script itself never reads a password field's value.
        assert!(snapshot_script().contains("el.type !== 'password'"));
    }

    #[test]
    fn keys_are_named_as_the_protocol_wants() {
        assert_eq!(key_info("enter"), Some(("Enter", "Enter", 13, "\r")));
        assert_eq!(key_info("Esc").unwrap().0, "Escape");
        assert_eq!(key_info("space"), Some((" ", "Space", 32, " ")));
        assert_eq!(key_info("F13"), None);
        for name in KEY_NAMES {
            assert!(key_info(name).is_some(), "{name}");
        }
    }

    #[test]
    fn the_running_browsers_address_is_read_from_its_profile() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(devtools_url(dir.path()), None);
        std::fs::write(
            dir.path().join("DevToolsActivePort"),
            "9333\n/devtools/browser/abc-123\n",
        )
        .unwrap();
        assert_eq!(
            devtools_url(dir.path()).as_deref(),
            Some("ws://127.0.0.1:9333/devtools/browser/abc-123")
        );
        std::fs::write(dir.path().join("DevToolsActivePort"), "x\n/").unwrap();
        assert_eq!(devtools_url(dir.path()), None);
    }

    #[test]
    fn ubuntus_snap_stand_in_is_not_taken_for_a_browser() {
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("chromium-browser");
        std::fs::write(
            &stub,
            "#!/bin/sh\necho \"Command '/usr/bin/chromium-browser' requires the chromium snap\"\necho 'Please install it with: snap install chromium'\n",
        )
        .unwrap();
        assert!(is_snap_stub(&stub));
        let real = dir.path().join("chrome");
        std::fs::write(&real, [0x7f, b'E', b'L', b'F', 0, 0]).unwrap();
        assert!(!is_snap_stub(&real));
        // A configured path is used as given.
        assert_eq!(find_browser(real.to_str().unwrap()), Some(real));
    }
}
