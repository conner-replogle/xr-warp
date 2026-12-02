//! The glasses' own log (control 0x2828): their modules connect back to 169.254.2.10:51989 and write
//! text lines. We keep them in a file and read two things out of them:
//! - button gestures: `SubmitAction key_type:<K> key_event:<E>` (the firmware has already told click,
//!   double click and long press apart);
//! - the compositor's status line: host render is held when it says `scene:1` with tracker (`percep`) 100.
//!
//! A firewall that silently drops their connection hangs the glasses' control port until a replug, so
//! the log is only turned on when nothing blocks it (`firewall_allows`).

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::mpsc::Sender;

pub const PORT: u16 = 51989;
pub const COMMAND: u16 = 0x2828;
const HOST_ADDR: &str = "169.254.2.10";

pub enum Event {
    Key { key: u32, event: u32 },
    /// Whether the glasses hold the picture (scene 1 with our tracker), and the status line.
    Held(bool, String),
}

/// None if the glasses may connect to us on 51989; else why not.
pub fn firewall_blocks() -> Option<String> {
    let addrs = std::process::Command::new("ip").args(["-o", "-4", "addr"]).output().ok()?;
    let text = String::from_utf8_lossy(&addrs.stdout);
    let Some(iface) = text.lines().find(|l| l.contains(&format!("inet {HOST_ADDR}/"))).and_then(|l| l.split_whitespace().nth(1)) else {
        return Some(format!("no network interface has {HOST_ADDR}"));
    };
    let conf = std::fs::read_to_string("/etc/ufw/ufw.conf").unwrap_or_default();
    if !conf.lines().any(|l| l.trim() == "ENABLED=yes") {
        return None; // no ufw, or it is off
    }
    let rules = std::fs::read_to_string("/etc/ufw/user.rules").unwrap_or_default();
    let allowed = rules.lines().any(|l| {
        l.contains("--dport 51989") && l.contains("-j ACCEPT") && (!l.contains(" -i ") || l.contains(&format!(" -i {iface} ")))
    });
    if allowed {
        None
    } else {
        Some(format!(
            "ufw would drop the glasses' log connection on {iface} (that hangs them until a replug); allow it with: \
             sudo ufw allow in on {iface} proto tcp from 169.254.0.0/16 to any port {PORT}"
        ))
    }
}

fn parse_key(line: &str) -> Option<(u32, u32)> {
    let rest = &line[line.find("SubmitAction key_type:")? + "SubmitAction key_type:".len()..];
    let (k, rest) = rest.split_once(" key_event:")?;
    let e: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    Some((k.trim().parse().ok()?, e.parse().ok()?))
}

/// `space:N scene:S plane:N percep:P ... duty:D`: (held, worn).
fn parse_status(line: &str) -> Option<(bool, bool)> {
    let field = |name: &str| -> Option<&str> {
        let i = line.find(&format!("{name}:"))? + name.len() + 1;
        Some(line[i..].split(|c: char| c.is_whitespace()).next().unwrap_or(""))
    };
    line.find("space:")?;
    let scene = field("scene")?;
    let percep = field("percep")?;
    let duty: f64 = field("duty").and_then(|d| d.parse().ok()).unwrap_or(1.0);
    Some((scene == "1" && percep == "100", duty > 0.0))
}

/// Listens for the glasses' log; lines go to `path`, events to `events`.
pub fn listen(path: std::path::PathBuf, events: Sender<Event>) -> std::io::Result<()> {
    let server = TcpListener::bind(("0.0.0.0", PORT))?;
    let file = std::sync::Arc::new(std::sync::Mutex::new(std::fs::File::create(&path)?));
    std::thread::Builder::new().name("xr.netlog".into()).spawn(move || {
        for conn in server.incoming().flatten() {
            let (file, events) = (file.clone(), events.clone());
            std::thread::spawn(move || {
                for line in BufReader::new(conn).lines().map_while(Result::ok) {
                    let _ = writeln!(file.lock().unwrap(), "{line}");
                    if let Some((key, event)) = parse_key(&line) {
                        let _ = events.send(Event::Key { key, event });
                    } else if let Some((held, worn)) = parse_status(&line) {
                        if worn {
                            let _ = events.send(Event::Held(held, line.chars().rev().take(200).collect::<String>().chars().rev().collect()));
                        }
                    }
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
