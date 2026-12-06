//! What xr-warp is doing, for the Omarchy bar (`omarchy/therion.xr-warp`): a small JSON file at
//! `$XDG_RUNTIME_DIR/xr-warp/status.json`, replaced whole on every change. Removed on a clean exit; a run
//! that fails leaves it with `phase: "failed"` and the error, so the bar can say why.

use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

static STATUS: Mutex<Option<Map<String, Value>>> = Mutex::new(None);

pub fn path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        // XR_WARP_DIR: somewhere else (a test beside a running xr-warp).
        let p = match std::env::var_os("XR_WARP_DIR") {
            Some(d) => PathBuf::from(d).join("status.json"),
            None => {
                let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
                base.join("xr-warp/status.json")
            }
        };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        p
    })
    .clone()
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Sets these fields and writes the file atomically (no Map clone).
pub fn set(fields: &[(&str, Value)]) {
    let bytes = {
        let mut guard = STATUS.lock().unwrap();
        let s = guard.get_or_insert_with(|| {
            let mut m = Map::new();
            m.insert("pid".into(), json!(std::process::id()));
            m.insert("started".into(), json!(unix_now()));
            m
        });
        for (k, v) in fields {
            s.insert((*k).into(), v.clone());
        }
        s.insert("updated".into(), json!(unix_now()));
        serde_json::to_vec_pretty(&*s).unwrap()
    };
    let p = path();
    let tmp = p.with_extension("json.tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
}

pub fn remove() {
    let _ = std::fs::remove_file(path());
}
