//! A small WebSocket client (RFC 6455) over a plain TCP stream, enough to
//! speak the DevTools protocol to a browser on this machine: text frames,
//! fragmented messages, ping/pong and close. No TLS: it is only used for
//! `ws://127.0.0.1` addresses the browser itself prints.
//!
//! Blocking on purpose: the reader runs on its own thread, so a browser
//! session outlives the async runtime of whichever agent run started it.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The longest message accepted (a full-page screenshot is a few MB).
const MAX_MESSAGE: usize = 64 * 1024 * 1024;
/// The GUID RFC 6455 mixes into the handshake key.
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// What [`Reader::read_message`] returns.
#[derive(Debug, PartialEq, Eq)]
pub enum Incoming {
    Text(String),
    Binary(Vec<u8>),
    /// The other side closed the connection.
    Closed,
}

/// The sending half. Cheap to clone; frames are written whole.
#[derive(Clone)]
pub struct Writer {
    stream: Arc<Mutex<TcpStream>>,
}

/// The receiving half: one thread reads from it.
pub struct Reader {
    stream: BufReader<TcpStream>,
    writer: Writer,
}

/// Connect to `url` (`ws://host:port/path`) and complete the handshake.
pub fn connect(url: &str, timeout: Duration) -> std::io::Result<(Writer, Reader)> {
    let rest = url
        .strip_prefix("ws://")
        .ok_or_else(|| invalid(format!("not a ws:// address: {url}")))?;
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let addr = std::net::ToSocketAddrs::to_socket_addrs(host)?
        .next()
        .ok_or_else(|| invalid(format!("no address for {host}")))?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_nodelay(true)?;

    let key = base64_encode(&random_bytes::<16>());
    // One write, so the request reaches the other side whole.
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(request.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut status = String::new();
    reader.read_line(&mut status)?;
    if !status.starts_with("HTTP/1.1 101") {
        return Err(invalid(format!(
            "the browser refused the connection: {}",
            status.trim()
        )));
    }
    let mut accept = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Err(invalid("connection closed during the handshake".into()));
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("sec-websocket-accept") {
                accept = Some(value.trim().to_string());
            }
        }
    }
    if accept.as_deref() != Some(accept_key(&key).as_str()) {
        return Err(invalid("the handshake answer did not match".into()));
    }
    // Reads now wait as long as it takes; callers time out themselves.
    stream.set_read_timeout(None)?;
    let writer = Writer {
        stream: Arc::new(Mutex::new(stream)),
    };
    Ok((
        writer.clone(),
        Reader {
            stream: reader,
            writer,
        },
    ))
}

impl Writer {
    pub fn send_text(&self, text: &str) -> std::io::Result<()> {
        self.send(0x1, text.as_bytes())
    }

    /// Close the connection (best effort).
    pub fn close(&self) {
        let _ = self.send(0x8, &[]);
        if let Ok(s) = self.stream.lock() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }

    fn send(&self, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
        let frame = encode_frame(opcode, payload, random_bytes::<4>());
        let mut stream = self
            .stream
            .lock()
            .map_err(|_| invalid("connection lock poisoned".into()))?;
        stream.write_all(&frame)?;
        stream.flush()
    }
}

impl Reader {
    /// The next whole message. Pings are answered on the way.
    pub fn read_message(&mut self) -> std::io::Result<Incoming> {
        let mut message: Vec<u8> = Vec::new();
        let mut kind: Option<u8> = None;
        loop {
            let (fin, opcode, payload) = match read_frame(&mut self.stream) {
                Ok(frame) => frame,
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Ok(Incoming::Closed)
                }
                Err(e) => return Err(e),
            };
            match opcode {
                0x8 => {
                    let _ = self.writer.send(0x8, &[]);
                    return Ok(Incoming::Closed);
                }
                0x9 => {
                    self.writer.send(0xA, &payload)?;
                    continue;
                }
                0xA => continue,
                0x0 if kind.is_none() => {
                    return Err(invalid("continuation without a start".into()))
                }
                0x0 => {}
                0x1 | 0x2 if kind.is_some() => {
                    return Err(invalid("a new message inside a fragmented one".into()))
                }
                0x1 | 0x2 => kind = Some(opcode),
                other => return Err(invalid(format!("unknown frame type {other:#x}"))),
            }
            if message.len() + payload.len() > MAX_MESSAGE {
                return Err(invalid("message too large".into()));
            }
            message.extend_from_slice(&payload);
            if fin {
                return Ok(match kind {
                    Some(0x1) => Incoming::Text(
                        String::from_utf8(message).map_err(|_| invalid("text not UTF-8".into()))?,
                    ),
                    _ => Incoming::Binary(message),
                });
            }
        }
    }
}

fn invalid(msg: String) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg)
}

/// One frame from a client: always masked, as RFC 6455 requires.
fn encode_frame(opcode: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(0x80 | opcode);
    let len = payload.len();
    if len < 126 {
        out.push(0x80 | len as u8);
    } else if len <= u16::MAX as usize {
        out.push(0x80 | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    out.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    out
}

/// One frame: (fin, opcode, unmasked payload).
pub(crate) fn read_frame(r: &mut impl Read) -> std::io::Result<(bool, u8, Vec<u8>)> {
    let mut head = [0u8; 2];
    r.read_exact(&mut head)?;
    let fin = head[0] & 0x80 != 0;
    let opcode = head[0] & 0x0F;
    let masked = head[1] & 0x80 != 0;
    let len = match head[1] & 0x7F {
        126 => {
            let mut b = [0u8; 2];
            r.read_exact(&mut b)?;
            u16::from_be_bytes(b) as u64
        }
        127 => {
            let mut b = [0u8; 8];
            r.read_exact(&mut b)?;
            u64::from_be_bytes(b)
        }
        n => n as u64,
    };
    if len > MAX_MESSAGE as u64 {
        return Err(invalid("frame too large".into()));
    }
    let mask = if masked {
        let mut m = [0u8; 4];
        r.read_exact(&mut m)?;
        Some(m)
    } else {
        None
    };
    let mut payload = vec![0u8; len as usize];
    r.read_exact(&mut payload)?;
    if let Some(m) = mask {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= m[i % 4];
        }
    }
    Ok((fin, opcode, payload))
}

/// `Sec-WebSocket-Accept` for a key: base64(SHA-1(key + GUID)).
pub fn accept_key(key: &str) -> String {
    base64_encode(&sha1(format!("{key}{WS_GUID}").as_bytes()))
}

/// Bytes that differ on every call: a key or mask, which the protocol wants
/// unpredictable to a page, not secret.
fn random_bytes<const N: usize>() -> [u8; N] {
    use std::hash::{BuildHasher, Hasher};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut out = [0u8; N];
    for (i, chunk) in out.chunks_mut(8).enumerate() {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        h.write_usize(i);
        if let Ok(t) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            h.write_u128(t.as_nanos());
        }
        let v = h.finish().to_le_bytes();
        chunk.copy_from_slice(&v[..chunk.len()]);
    }
    out
}

/// SHA-1 (FIPS 180-4), for the handshake only.
pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 80];
        for (i, word) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        for (hv, v) in h.iter_mut().zip([a, b, c, d, e]) {
            *hv = hv.wrapping_add(v);
        }
    }
    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Standard base64 with padding; whitespace is ignored. `None` if malformed.
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut acc = 0u32;
    let mut bits = 0;
    let mut padding = 0;
    for c in text.bytes().filter(|c| !c.is_ascii_whitespace()) {
        if c == b'=' {
            padding += 1;
            continue;
        }
        if padding > 0 {
            return None;
        }
        let v = B64.iter().position(|&x| x == c)? as u32;
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits & 0xFF) as u8);
        }
    }
    (padding <= 2).then_some(out)
}

#[cfg(test)]
/// A server end that completes the handshake and then lets the test
/// write raw frames (unmasked, as a server sends them).
pub(crate) fn test_server() -> (String, std::thread::JoinHandle<TcpStream>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}/devtools/browser/x", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut key = String::new();
        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        assert!(
            first.starts_with("GET /devtools/browser/x HTTP/1.1"),
            "{first}"
        );
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line.trim().is_empty() {
                break;
            }
            if let Some(v) = line.strip_prefix("Sec-WebSocket-Key:") {
                key = v.trim().to_string();
            }
        }
        let mut s = stream;
        write!(
            s,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            accept_key(&key)
        )
        .unwrap();
        s
    });
    (url, handle)
}

/// An unmasked text frame, as a server sends it.
#[cfg(test)]
pub(crate) fn server_text_frame(payload: &[u8]) -> Vec<u8> {
    let mut f = encode_frame(0x1, payload, [0; 4]);
    // Drop the mask bit and the (zero) mask: servers send frames unmasked.
    f[1] &= 0x7F;
    let mask_at = match f[1] {
        126 => 4,
        127 => 10,
        _ => 2,
    };
    f.drain(mask_at..mask_at + 4);
    f
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn sha1_and_base64_match_known_values() {
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(
            hex(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        let long = vec![b'a'; 1000];
        assert_eq!(
            hex(&sha1(&long)),
            "291e9a6c66994949b57ba5e650361e98fc36b1ba"
        );
        // RFC 6455's own example.
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        for (raw, enc) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(raw.as_bytes()), enc);
            assert_eq!(base64_decode(enc).unwrap(), raw.as_bytes());
        }
        assert_eq!(base64_decode("Zm9v\nYmFy").unwrap(), b"foobar");
        assert_eq!(base64_decode("Zm=9"), None);
        assert_eq!(base64_decode("Z!=="), None);
    }

    #[test]
    fn frames_round_trip_at_every_length_size() {
        for len in [0usize, 5, 125, 126, 65_535, 65_536, 200_000] {
            let payload: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let frame = encode_frame(0x2, &payload, [1, 2, 3, 4]);
            let (fin, op, back) = read_frame(&mut frame.as_slice()).unwrap();
            assert!(fin);
            assert_eq!(op, 0x2);
            assert_eq!(back, payload, "length {len}");
        }
    }

    fn server_frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mut f = vec![if fin { 0x80 } else { 0 } | opcode];
        assert!(payload.len() < 126);
        f.push(payload.len() as u8);
        f.extend_from_slice(payload);
        f
    }

    #[test]
    fn a_session_handshakes_reassembles_fragments_and_answers_pings() {
        let (url, server) = test_server();
        let (writer, mut reader) = connect(&url, Duration::from_secs(5)).unwrap();
        let mut s = server.join().unwrap();

        // Client → server: a masked text frame the server can read back.
        writer.send_text("{\"id\":1}").unwrap();
        let (fin, op, payload) = read_frame(&mut s).unwrap();
        assert_eq!(
            (fin, op, payload.as_slice()),
            (true, 0x1, &b"{\"id\":1}"[..])
        );

        // Server → client: a ping in the middle of a fragmented message.
        s.write_all(&server_frame(false, 0x1, b"hel")).unwrap();
        s.write_all(&server_frame(true, 0x9, b"p")).unwrap();
        s.write_all(&server_frame(true, 0x0, b"lo")).unwrap();
        assert_eq!(
            reader.read_message().unwrap(),
            Incoming::Text("hello".into())
        );
        let (_, op, payload) = read_frame(&mut s).unwrap();
        assert_eq!(
            (op, payload.as_slice()),
            (0xA, &b"p"[..]),
            "pong echoes the ping"
        );

        // A close ends the session.
        s.write_all(&server_frame(true, 0x8, b"")).unwrap();
        assert_eq!(reader.read_message().unwrap(), Incoming::Closed);
    }

    #[test]
    fn a_wrong_handshake_answer_is_refused() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/", listener.local_addr().unwrap());
        let t = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 1024];
            while !seen.ends_with(b"\r\n\r\n") {
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0);
                seen.extend_from_slice(&buf[..n]);
            }
            s.write_all(b"HTTP/1.1 101 Switching Protocols\r\nSec-WebSocket-Accept: nope\r\n\r\n")
                .unwrap();
        });
        let err = connect(&url, Duration::from_secs(5)).err().unwrap();
        assert!(err.to_string().contains("did not match"), "{err}");
        t.join().unwrap();
        assert!(connect("http://127.0.0.1:1/", Duration::from_secs(1)).is_err());
    }
}
