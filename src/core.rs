//! Shared wiring: one `Core` per daemon, handed to every MCP connection.
use crate::manager::Manager;
use crate::store::Store;
use crate::upgrade::Updates;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

pub struct Core {
    pub store: Arc<Store>,
    pub data_dir: PathBuf,
    pub manager: Arc<Manager>,
    pub updates: Updates,
}

/// Mirrors Dart `toolError`: `{"error": {"code", "message", ...extra}}`.
pub fn tool_error(code: &str, message: &str, extra: Value) -> Value {
    let mut e = json!({"code": code, "message": message});
    if let (Some(o), Value::Object(x)) = (e.as_object_mut(), extra) {
        o.extend(x);
    }
    json!({"error": e})
}
