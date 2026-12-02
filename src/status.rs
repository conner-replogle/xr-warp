//! What xr-warp is doing, for the Omarchy bar (`omarchy/therion.xr-warp`): a small JSON file at
//! `$XDG_RUNTIME_DIR/xr-warp/status.json`, replaced whole on every change. Removed on a clean exit; a run
//! that fails leaves it with `phase: "failed"` and the error, so the bar can say why.

use serde_json::{json, Map, Value};
use std::sync::Mutex;

static STATUS: Mutex<Option<Map<String, Value>>> = Mutex::new(None);

pub fn path() -> std::path::PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(Into::into).unwrap_or_else(std::env::temp_dir);
    base.join("xr-warp/status.json")
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Sets these fields and writes the file.
pub fn set(fields: &[(&str, Value)]) {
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
    let p = path();
    let _ = std::fs::create_dir_all(p.parent().unwrap());
    let tmp = p.with_extension("json.tmp");
    if std::fs::write(&tmp, serde_json::to_vec_pretty(&Value::Object(s.clone())).unwrap()).is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
}

pub fn remove() {
    let _ = std::fs::remove_file(path());
}
