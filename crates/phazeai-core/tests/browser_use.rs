//! Browser use against a real browser: a small app served on this machine is
//! opened, typed into, clicked and read back, as the agent's `browser` tool
//! does. Runs where a Chrome-family browser is installed (GitHub's Linux
//! runners have Chrome); elsewhere it says so and checks nothing more.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;

use phazeai_core::browser::{find_browser, Browser, BrowserSettings};

const PAGE: &str = r#"<!doctype html>
<html><head><title>Greeter</title></head><body>
<h1>Greeter</h1>
<label for="name">Your name</label> <input id="name" placeholder="Your name">
<input type="password" id="pw" aria-label="Secret" value="hunter2">
<button id="go" onclick="greet()">Greet</button>
<p id="out"></p>
<a href="/two">Second page</a>
<script>
function greet() {
  const n = document.getElementById('name').value;
  document.getElementById('out').textContent = 'Hello, ' + n + '!';
  console.error('greeted ' + n);
}
</script>
</body></html>"#;

const TWO: &str = "<!doctype html><title>Two</title><p>The second page</p>";

/// Serve PAGE at `/` and TWO at `/two` until the test ends.
fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            if reader.read_line(&mut first).is_err() {
                continue;
            }
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
            }
            let path = first.split_whitespace().nth(1).unwrap_or("/");
            let (status, body) = match path {
                "/" => ("200 OK", PAGE),
                "/two" => ("200 OK", TWO),
                _ => ("404 Not Found", "not found"),
            };
            let mut s = stream;
            let _ = write!(
                s,
                "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    base
}

/// The number the snapshot gives the element whose line contains `label`.
fn ref_of(snapshot: &str, label: &str) -> u32 {
    let line = snapshot
        .lines()
        .find(|l| l.starts_with('[') && l.contains(label))
        .unwrap_or_else(|| panic!("no element {label:?} in:\n{snapshot}"));
    line[1..line.find(']').unwrap()].parse().unwrap()
}

#[test]
fn the_agent_opens_types_clicks_and_reads_a_page() {
    let Some(exe) = find_browser("") else {
        eprintln!("no Chrome, Chromium, Edge or Brave installed: browser use not exercised here");
        return;
    };
    eprintln!("driving {}", exe.display());
    let profile = tempfile::tempdir().unwrap();
    let settings = BrowserSettings {
        show_window: false,
        profile: profile.path().display().to_string(),
        ..Default::default()
    };
    let base = serve();
    let browser = Browser::launch(&settings).expect("start the browser");

    browser.open(&format!("{base}/")).unwrap();
    let page = browser.snapshot().unwrap();
    assert!(
        page.starts_with(&format!("Page: Greeter ({base}/)")),
        "{page}"
    );
    // The password field is listed, its value is not.
    assert!(page.contains("\"Secret\""), "{page}");
    assert!(!page.contains("hunter2"), "{page}");

    let name = ref_of(&page, "Your name");
    browser.type_text(name, "Ada", false, false).unwrap();
    let go = ref_of(&browser.snapshot().unwrap(), "\"Greet\"");
    browser.click(go).unwrap();
    let page = browser.snapshot().unwrap();
    assert!(page.contains("Hello, Ada!"), "{page}");
    let console = browser.console();
    assert!(
        console
            .iter()
            .any(|l| l.level == "error" && l.text == "greeted Ada"),
        "{console:?}"
    );

    // Typing again replaces the field's text unless told to add to it.
    browser.type_text(name, "Grace", false, false).unwrap();
    browser.type_text(name, " Hopper", true, false).unwrap();
    assert_eq!(
        browser
            .eval("document.getElementById('name').value")
            .unwrap(),
        "Grace Hopper"
    );

    let shot = profile.path().join("shot.png");
    browser.screenshot(&shot).unwrap();
    let png = std::fs::read(&shot).unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "not a PNG");

    let link = ref_of(&page, "Second page");
    browser.click(link).unwrap();
    let two = browser.snapshot().unwrap();
    assert!(two.starts_with(&format!("Page: Two ({base}/two)")), "{two}");
    browser.back().unwrap();
    assert!(browser.snapshot().unwrap().starts_with("Page: Greeter"));

    // An address that can't load is an error, not a blank page.
    let err = browser.open("http://127.0.0.1:1/").unwrap_err();
    assert!(err.contains("couldn't open"), "{err}");

    // Dropping the session closes the browser it started.
    drop(browser);
    assert!(
        !profile.path().join("DevToolsActivePort").exists()
            || std::net::TcpStream::connect(
                std::fs::read_to_string(profile.path().join("DevToolsActivePort"))
                    .map(|t| format!("127.0.0.1:{}", t.lines().next().unwrap_or("1")))
                    .unwrap_or_default()
            )
            .is_err(),
        "the browser kept running"
    );
}
