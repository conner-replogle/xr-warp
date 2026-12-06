//! Commands for a running xr-warp (key bindings, the bar): a Unix socket at
//! `$XDG_RUNTIME_DIR/xr-warp/ctl.sock`, one line in ("send"), one line back ("ok …" or "error: …").

use anyhow::{Context, Result};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

pub struct Request {
    pub command: String,
    pub reply: Sender<String>,
}

pub fn path() -> std::path::PathBuf {
    crate::status::path().with_file_name("ctl.sock")
}

/// Listens until the process ends; each request comes out of the receiver with a way to answer it.
pub fn serve() -> Result<Receiver<Request>> {
    let p = path();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = std::fs::remove_file(&p); // left by a run that died (only one xr-warp runs at a time)
    let listener = UnixListener::bind(&p).with_context(|| format!("listening on {}", p.display()))?;
    let (tx, rx) = channel();
    std::thread::Builder::new().name("xr.ctl".into()).spawn(move || {
        for conn in listener.incoming().flatten() {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
                let mut line = String::new();
                if BufReader::new(&conn).read_line(&mut line).is_err() {
                    return;
                }
                let (reply, answer) = channel();
                if tx.send(Request { command: line.trim().to_string(), reply }).is_err() {
                    return;
                }
                let text = answer.recv_timeout(Duration::from_secs(5)).unwrap_or_else(|_| "error: no answer".into());
                let _ = (&conn).write_all(format!("{text}\n").as_bytes());
            });
        }
    })?;
    Ok(rx)
}

/// Asks the running xr-warp; its answer.
pub fn ask(command: &str) -> Result<String> {
    let mut s = UnixStream::connect(path()).context("xr-warp isn't running")?;
    s.set_read_timeout(Some(Duration::from_secs(6)))?;
    s.write_all(format!("{command}\n").as_bytes())?;
    let mut line = String::new();
    BufReader::new(&s).read_line(&mut line)?;
    Ok(line.trim().to_string())
}

pub fn remove() {
    let _ = std::fs::remove_file(path());
}
