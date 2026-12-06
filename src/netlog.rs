//! The glasses' own log (control 0x2828): their modules connect back to 169.254.2.10:51989 and write
//! text lines. We keep them in a file and read two things out of them:
//! - button gestures: `SubmitAction key_type:<K> key_event:<E>` (the firmware has already told click,
//!   double click and long press apart);
//! - the compositor's status line: host render is held when it says `scene:1` with tracker (`percep`) 100.
//!
//! A firewall that silently drops their connection hangs the glasses' control port until a replug, so
//! the log is only turned on when nothing blocks it (`firewall_allows`).

use std::io::{BufRead, BufReader, BufWriter, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

pub const PORT: u16 = 51989;
pub const COMMAND: u16 = 0x2828;
const HOST_ADDR: &str = "169.254.2.10";
const MAX_CONNS: usize = 16;

pub enum Event {
    Key { key: u32, event: u32 },
    /// Whether the glasses hold the picture (scene 1 with our tracker), and the status line.
    Held(bool, String),
}

/// None if the glasses may connect to us on 51989; else why not.
pub fn firewall_blocks() -> Option<String> {
    let addrs = std::process::Command::new("ip").args(["-o", "-4", "addr"]).output().ok()?;
    let text = String::from_utf8_lossy(&addrs.stdout);
    let needle = format!("inet {HOST_ADDR}/");
    let Some(iface) = text.lines().find(|l| l.contains(&needle)).and_then(|l| l.split_whitespace().nth(1)) else {
        return Some(format!("no network interface has {HOST_ADDR}"));
    };
    let conf = std::fs::read_to_string("/etc/ufw/ufw.conf").unwrap_or_default();
    if !conf.lines().any(|l| l.trim() == "ENABLED=yes") {
        return None; // no ufw, or it is off
    }
    let rules = match std::fs::read_to_string("/etc/ufw/user.rules") {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return Some(format!(
                "ufw is enabled and /etc/ufw/user.rules is unreadable ({e}); ensure port {PORT} is allowed \
                 (sudo ufw allow in proto tcp from 169.254.0.0/16 to any port {PORT})"
            ));
        }
        Err(_) => String::new(),
    };
    let iface_flag = format!(" -i {iface} ");
    let allowed = rules
        .lines()
        .any(|l| l.contains("--dport 51989") && l.contains("-j ACCEPT") && (!l.contains(" -i ") || l.contains(&iface_flag)));
    if allowed {
        None
    } else {
        Some(format!(
            "ufw would drop the glasses' log connection on {iface} (that hangs them until a replug); allow it with: \
             sudo ufw allow in proto tcp from 169.254.0.0/16 to any port {PORT}  (no interface: its name changes between plug-ins)"
        ))
    }
}

fn parse_key(line: &str) -> Option<(u32, u32)> {
    const PREFIX: &str = "SubmitAction key_type:";
    let rest = &line[line.find(PREFIX)? + PREFIX.len()..];
    let (k, rest) = rest.split_once(" key_event:")?;
    let end = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    Some((k.trim().parse().ok()?, rest[..end].parse().ok()?))
}

fn field_value<'a>(line: &'a str, key_colon: &str) -> Option<&'a str> {
    let i = line.find(key_colon)? + key_colon.len();
    Some(line[i..].split(|c: char| c.is_whitespace()).next().unwrap_or(""))
}

/// `space:N scene:S plane:N percep:P ... duty:D`: (held, worn).
fn parse_status(line: &str) -> Option<(bool, bool)> {
    line.find("space:")?;
    let scene = field_value(line, "scene:")?;
    let percep = field_value(line, "percep:")?;
    let duty: f64 = field_value(line, "duty:").and_then(|d| d.parse().ok()).unwrap_or(1.0);
    Some((scene == "1" && percep == "100", duty > 0.0))
}

fn tail_chars(line: &str, max: usize) -> &str {
    match line.char_indices().rev().nth(max.saturating_sub(1)) {
        Some((i, _)) => &line[i..],
        None => line,
    }
}

/// Listens for the glasses' log; lines go to `path`, events to `events`.
pub fn listen(path: std::path::PathBuf, events: Sender<Event>) -> std::io::Result<()> {
    let server = TcpListener::bind((HOST_ADDR, PORT))?;
    let file = Arc::new(Mutex::new(BufWriter::new(std::fs::File::create(&path)?)));
    let active = Arc::new(AtomicUsize::new(0));
    std::thread::Builder::new().name("xr.netlog".into()).spawn(move || {
        for conn in server.incoming().flatten() {
            if active.load(Ordering::Relaxed) >= MAX_CONNS {
                drop(conn);
                continue;
            }
            active.fetch_add(1, Ordering::Relaxed);
            let (file, events, active) = (file.clone(), events.clone(), active.clone());
            let _ = std::thread::Builder::new().name("xr.netlog-conn".into()).spawn(move || {
                struct ActiveGuard(Arc<AtomicUsize>);
                impl Drop for ActiveGuard {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, Ordering::Relaxed);
                    }
                }
                let _guard = ActiveGuard(active);
                let mut reader = BufReader::new(conn);
                let mut line = String::new();
                let mut pending_lines = 0u32;
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    let mut flush_now = false;
                    if let Some((key, event)) = parse_key(trimmed) {
                        let _ = events.send(Event::Key { key, event });
                        flush_now = true;
                    } else if let Some((held, worn)) = parse_status(trimmed) {
                        if worn {
                            let _ = events.send(Event::Held(held, tail_chars(trimmed, 200).to_string()));
                            flush_now = true;
                        }
                    }
                    if let Ok(mut w) = file.lock() {
                        let _ = writeln!(w, "{trimmed}");
                        pending_lines += 1;
                        if flush_now || pending_lines >= 32 {
                            let _ = w.flush();
                            pending_lines = 0;
                        }
                    }
                }
                if let Ok(mut w) = file.lock() {
                    let _ = w.flush();
                }
            });
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(parse_key("[2027-01-25 00:01:22.904] [607] [INFO] [Dove] SubmitAction key_type:1 key_event:3"), Some((1, 3)));
        assert_eq!(parse_key("SubmitAction key_type:2 key_event:1\r"), Some((2, 1)));
        assert_eq!(parse_key("NRKeySubmitState_DispatchCallback, data_size=64, data=[ key_type:1, key_state:1"), None);
    }

    #[test]
    fn status() {
        let held = "[pilot] space:0 scene:1 plane:0 percep:100 fps:60 duty:0.42 src/read_0/1:1920x1200";
        assert_eq!(parse_status(held), Some((true, true)));
        let not = "[pilot] space:0 scene:0 plane:0 percep:2 fps:60 duty:0.00";
        assert_eq!(parse_status(not), Some((false, false)));
        assert_eq!(parse_status("something else"), None);
    }
}
