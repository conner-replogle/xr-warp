//! The glasses' control port (TCP 169.254.2.1:52999), as in xreal-spaces (`ControlProtocol.swift`,
//! `HostRenderLink.swift`).
//!
//! Framing: `u16 BE command | u32 BE length (= 4 + body) | u32 BE txid (MSB set on requests) | body`.
//! Bodies are protobuf-like: GET = `18 00`, SET = `1A <len> 08 <varint>`, response =
//! `22 <len> { 08 status | 10 value | 12 string }`.
//!
//! Never send command ids that aren't listed here: unknown ones can hang the control port (0x2711) or
//! restart the glasses (see xreal-spatial-desk's "What not to send").

use std::collections::HashMap;
use std::io::Read;
use std::net::{SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const GLASSES: &str = "169.254.2.1";
pub const CONTROL_PORT: u16 = 52999;

pub const SOFTWARE_VERSION: u16 = 0x271D;
pub const CONFIG: u16 = 0x271F;
pub const GET_ASPECT: u16 = 0x286A;
pub const SET_ASPECT: u16 = 0x286B; // the picture's shape slot; the 1S's own 16:10 (1920x1200) is 4
pub const SET_SPATIAL_MODE: u16 = 0x282C; // 0 Anchor, 1 Follow, 2 Side View, 3 UltraWide
pub const GET_SPATIAL_MODE: u16 = 0x28B5;
pub const GET_STABILIZER: u16 = 0x28A6;
pub const SET_STABILIZER: u16 = 0x28A7;

pub const ASPECT_16_10: u32 = 4;
pub const FOLLOW: u32 = 1;

pub fn encode(command: u16, tx: u32, body: &[u8]) -> Vec<u8> {
    let mut out = command.to_be_bytes().to_vec();
    out.extend_from_slice(&(4 + body.len() as u32).to_be_bytes());
    out.extend_from_slice(&(tx | 0x8000_0000).to_be_bytes());
    out.extend_from_slice(body);
    out
}

pub fn get_body() -> Vec<u8> {
    vec![0x18, 0x00]
}
/// Body for argument-less actions (and "off" for scene mode).
pub fn action_body() -> Vec<u8> {
    vec![0x1A, 0x00]
}
pub fn set_body(value: u32) -> Vec<u8> {
    let v = varint(value as u64);
    let mut out = vec![0x1A];
    out.extend(varint(1 + v.len() as u64));
    out.push(0x08);
    out.extend(v);
    out
}

pub fn varint(mut v: u64) -> Vec<u8> {
    let mut out = vec![];
    loop {
        let mut b = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            return out;
        }
    }
}

pub struct Frame {
    pub command: u16,
    pub tx: u32,
    pub body: Vec<u8>,
}

/// Splits a byte stream into frames; the frames and the bytes consumed.
pub fn decode_frames(bytes: &[u8]) -> (Vec<Frame>, usize) {
    let mut i = 0;
    let mut frames = vec![];
    while bytes.len() - i >= 10 {
        let cmd = u16::from_be_bytes([bytes[i], bytes[i + 1]]);
        let len = u32::from_be_bytes(bytes[i + 2..i + 6].try_into().unwrap()) as usize;
        if !(4..1 << 24).contains(&len) {
            return (frames, bytes.len()); // corrupt stream: drop it
        }
        if bytes.len() - i < 6 + len {
            break;
        }
        let tx = u32::from_be_bytes(bytes[i + 6..i + 10].try_into().unwrap()) & 0x7FFF_FFFF;
        frames.push(Frame { command: cmd, tx, body: bytes[i + 10..i + 6 + len].to_vec() });
        i += 6 + len;
    }
    (frames, i)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Response {
    Status(u32),
    Number(u32),
    Float(f32),
    Text(String),
    Raw(Vec<u8>),
}

impl Response {
    pub fn number(&self) -> Option<u32> {
        match self {
            Response::Number(n) => Some(*n),
            Response::Status(n) => Some(*n), // a value of 0 is left out: it reads as status 0
            _ => None,
        }
    }
}

struct Reader<'a> {
    d: &'a [u8],
    i: usize,
}
impl Reader<'_> {
    fn varint(&mut self) -> Option<u64> {
        let (mut r, mut shift) = (0u64, 0);
        while self.i < self.d.len() && shift < 64 {
            let b = self.d[self.i];
            self.i += 1;
            r |= ((b & 0x7F) as u64) << shift;
            if b & 0x80 == 0 {
                return Some(r);
            }
            shift += 7;
        }
        None
    }
    fn bytes(&mut self, n: usize) -> Option<&[u8]> {
        let s = self.d.get(self.i..self.i + n)?;
        self.i += n;
        Some(s)
    }
}

pub fn parse_response(body: &[u8]) -> Response {
    let mut r = Reader { d: body, i: 0 };
    let nested = match (r.varint(), r.varint()) {
        (Some(0x22), Some(n)) => match r.bytes(n as usize) {
            Some(s) => s,
            None => return Response::Raw(body.to_vec()),
        },
        _ => return Response::Raw(body.to_vec()),
    };
    if nested.is_empty() {
        return Response::Status(0);
    }
    let mut inner = Reader { d: nested, i: 0 };
    match inner.varint() {
        Some(0x08) => inner.varint().map(|v| Response::Status(v as u32)),
        Some(0x10) => inner.varint().map(|v| Response::Number(v as u32)),
        Some(0x15) => inner.bytes(4).map(|b| Response::Float(f32::from_le_bytes(b.try_into().unwrap()))),
        Some(0x12) => inner.varint().and_then(|l| inner.bytes(l as usize)).map(|s| Response::Text(String::from_utf8_lossy(s).into())),
        _ => None,
    }
    .unwrap_or_else(|| Response::Raw(body.to_vec()))
}

pub fn dial(port: u16) -> Option<TcpStream> {
    let addr: SocketAddr = format!("{GLASSES}:{port}").parse().unwrap();
    let s = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).ok()?;
    s.set_nodelay(true).ok();
    s.set_write_timeout(Some(Duration::from_secs(3))).ok();
    Some(s)
}

type Pending = HashMap<u32, mpsc::Sender<Vec<u8>>>;

/// One connection to the control port that redials when it drops, reads everything the glasses send
/// (so nothing backs up), and matches replies to requests.
pub struct Conn {
    name: &'static str,
    stream: Mutex<Option<TcpStream>>,
    pending: Mutex<Pending>,
    next_tx: AtomicU32,
    running: AtomicBool,
    /// Writes never wait: a full buffer drops the message (the pose stream, as the reference does).
    nonblocking: bool,
    pub sent: AtomicU32,
    pub dropped: AtomicU32,
    last_sent: Mutex<Option<std::time::Instant>>,
}

impl Conn {
    pub fn start(name: &'static str, nonblocking: bool) -> Arc<Conn> {
        let c = Arc::new(Conn {
            name,
            stream: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            next_tx: AtomicU32::new(0x4000_0000),
            running: AtomicBool::new(true),
            nonblocking,
            sent: AtomicU32::new(0),
            dropped: AtomicU32::new(0),
            last_sent: Mutex::new(None),
        });
        let me = c.clone();
        std::thread::Builder::new().name(format!("xr.{name}")).spawn(move || me.hold()).unwrap();
        c
    }

    fn hold(self: Arc<Self>) {
        let mut said = false;
        while self.running.load(Ordering::Relaxed) {
            let Some(s) = dial(CONTROL_PORT) else {
                if !said {
                    eprintln!("[{}] no connection to the glasses yet", self.name);
                    said = true;
                }
                std::thread::sleep(Duration::from_secs(1));
                continue;
            };
            said = false;
            let mut reader = s.try_clone().unwrap();
            *self.stream.lock().unwrap() = Some(s);
            let mut buf = vec![];
            let mut chunk = vec![0u8; 65536];
            loop {
                let n = match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                buf.extend_from_slice(&chunk[..n]);
                let (frames, used) = decode_frames(&buf);
                buf.drain(..used);
                for f in frames {
                    if f.command == crate::hostrender::HEARTBEAT {
                        continue;
                    }
                    if f.command == 0xFFDE {
                        eprintln!("[{}] the glasses don't support a command: {:02x?}", self.name, f.body);
                    }
                    if let Some(tx) = self.pending.lock().unwrap().remove(&f.tx) {
                        let _ = tx.send(f.body);
                    }
                }
                if buf.len() > 1 << 22 {
                    break;
                }
            }
            *self.stream.lock().unwrap() = None;
            if self.running.load(Ordering::Relaxed) {
                eprintln!("[{}] connection closed; dialling again", self.name);
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }

    pub fn connected(&self) -> bool {
        self.stream.lock().unwrap().is_some()
    }

    /// Waits up to `timeout` for the connection.
    pub fn wait_connected(&self, timeout: Duration) -> bool {
        let end = std::time::Instant::now() + timeout;
        while !self.connected() {
            if std::time::Instant::now() > end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    /// A message was sent in the last 100 ms.
    pub fn fed(&self) -> bool {
        self.last_sent.lock().unwrap().is_some_and(|t| t.elapsed() < Duration::from_millis(100))
    }

    pub fn send(&self, bytes: &[u8]) -> bool {
        let guard = self.stream.lock().unwrap();
        let Some(s) = guard.as_ref() else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        let flags = libc::MSG_NOSIGNAL | if self.nonblocking { libc::MSG_DONTWAIT } else { 0 };
        let n = unsafe { libc::send(s.as_raw_fd(), bytes.as_ptr().cast(), bytes.len(), flags) };
        if n == bytes.len() as isize {
            self.sent.fetch_add(1, Ordering::Relaxed);
            *self.last_sent.lock().unwrap() = Some(std::time::Instant::now());
            true
        } else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            let e = std::io::Error::last_os_error().raw_os_error();
            // Nothing sent for a full buffer leaves the stream whole; part of a message, or an error, doesn't.
            if n >= 0 || (e != Some(libc::EAGAIN) && e != Some(libc::EWOULDBLOCK)) {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
            false
        }
    }

    /// Sends a request and waits for its reply body (None after `timeout`).
    pub fn transact(&self, command: u16, body: &[u8], timeout: Duration) -> Option<Vec<u8>> {
        if !self.wait_connected(Duration::from_secs(3)) {
            return None;
        }
        let tx = self.next_tx.fetch_add(1, Ordering::Relaxed) & 0x7FFF_FFFF;
        let (send, recv) = mpsc::channel();
        self.pending.lock().unwrap().insert(tx, send);
        self.send(&encode(command, tx, body));
        let r = recv.recv_timeout(timeout).ok();
        if r.is_none() {
            self.pending.lock().unwrap().remove(&tx);
            eprintln!("[{}] no reply to 0x{command:04X}", self.name);
        }
        r
    }

    pub fn get(&self, command: u16) -> Option<Response> {
        self.transact(command, &get_body(), Duration::from_secs(3)).map(|b| parse_response(&b))
    }

    pub fn set(&self, command: u16, value: u32) -> Option<Response> {
        self.transact(command, &set_body(value), Duration::from_secs(3)).map(|b| parse_response(&b))
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(s) = self.stream.lock().unwrap().take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        self.pending.lock().unwrap().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_round_trip() {
        let bytes = encode(0x271D, 7, &get_body());
        let (frames, used) = decode_frames(&bytes);
        assert_eq!(used, bytes.len());
        assert_eq!(frames[0].command, 0x271D);
        assert_eq!(frames[0].tx, 7);
        assert_eq!(frames[0].body, vec![0x18, 0x00]);
        assert_eq!(set_body(1), vec![0x1A, 0x02, 0x08, 0x01]);
        assert_eq!(set_body(300), vec![0x1A, 0x03, 0x08, 0xAC, 0x02]);
    }

    #[test]
    fn responses() {
        assert_eq!(parse_response(&[0x22, 0x00]), Response::Status(0));
        assert_eq!(parse_response(&[0x22, 0x02, 0x08, 0x05]), Response::Status(5));
        assert_eq!(parse_response(&[0x22, 0x02, 0x10, 0x04]), Response::Number(4));
        assert_eq!(parse_response(&[0x22, 0x05, 0x12, 0x03, b'2', b'.', b'1']), Response::Text("2.1".into()));
    }
}
