//! The last live session snapshot, scoped to one Herdr server.

use crate::mru::write_atomic;
use crate::pyjson::{self, Value};
use std::path::PathBuf;

pub fn path() -> Option<PathBuf> {
    let state = std::env::var_os("HERDR_PLUGIN_STATE_DIR").filter(|v| !v.is_empty())?;
    let socket = std::env::var_os("HERDR_SOCKET_PATH").filter(|v| !v.is_empty());
    let key = socket
        .map(|value| crate::sha256::hexdigest(crate::pyos::abspath(&value.to_string_lossy()).as_bytes()))
        .unwrap_or_else(|| "default".into());
    Some(PathBuf::from(state).join("snapshots").join(format!("{}.json", &key[..key.len().min(24)])))
}

pub fn load() -> Option<Value> {
    match pyjson::read_file(&path()?)? {
        snapshot @ Value::Dict(_) => Some(snapshot),
        _ => None,
    }
}

pub fn save(snapshot: &Value) {
    let Some(path) = path() else { return };
    let _ = write_atomic(&path, ".snapshot-", ".json", pyjson::dumps(snapshot, false).as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{env_lock, EnvVars, TempDir};

    #[test]
    fn snapshot_round_trips_in_server_scoped_state() {
        let _env = env_lock();
        let dir = TempDir::new();
        let mut vars = EnvVars::new();
        vars.set("HERDR_PLUGIN_STATE_DIR", dir.path()).set("HERDR_SOCKET_PATH", "/tmp/herdr-arun.sock");
        let snapshot = pyjson::loads(r#"{"tabs":[{"tab_id":"t1"}]}"#).unwrap();
        save(&snapshot);
        assert!(pyjson::py_eq(&load().unwrap(), &snapshot));
        vars.set("HERDR_SOCKET_PATH", "/tmp/herdr-meta.sock");
        assert!(load().is_none());
    }
}
