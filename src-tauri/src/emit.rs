use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, State};

/// Latest published payload per event name, so a window that opens late can
/// fetch current state via the `snapshot` command.
#[derive(Clone, Default)]
pub struct SnapshotStore(Arc<Mutex<HashMap<&'static str, serde_json::Value>>>);

impl SnapshotStore {
    pub fn set(&self, event: &'static str, value: serde_json::Value) {
        if let Ok(mut m) = self.0.lock() {
            m.insert(event, value);
        }
    }

    pub fn get(&self, event: &str) -> Option<serde_json::Value> {
        self.0.lock().ok().and_then(|m| m.get(event).cloned())
    }
}

#[tauri::command]
pub fn snapshot(event: String, store: State<SnapshotStore>) -> Option<serde_json::Value> {
    store.get(&event)
}

/// Pure change detector: reports whether a value differs from the last one seen.
pub struct ChangeGate<T> {
    last: Option<T>,
}

impl<T> Default for ChangeGate<T> {
    fn default() -> Self {
        ChangeGate { last: None }
    }
}

impl<T: PartialEq + Clone> ChangeGate<T> {
    pub fn should_emit(&mut self, v: &T) -> bool {
        if self.last.as_ref() == Some(v) {
            false
        } else {
            self.last = Some(v.clone());
            true
        }
    }
}

/// Publishes state to the frontend only when it changes, and records it in the
/// snapshot store.
pub struct ChangeEmitter<T> {
    app: AppHandle,
    event: &'static str,
    store: SnapshotStore,
    gate: Mutex<ChangeGate<T>>,
}

impl<T: Serialize + PartialEq + Clone> ChangeEmitter<T> {
    pub fn new(app: AppHandle, event: &'static str, store: SnapshotStore) -> Self {
        ChangeEmitter { app, event, store, gate: Mutex::new(ChangeGate::default()) }
    }

    pub fn emit(&self, value: T) {
        let changed = match self.gate.lock() {
            Ok(mut g) => g.should_emit(&value),
            Err(_) => true,
        };
        if !changed {
            return;
        }
        match serde_json::to_value(&value) {
            Ok(json) => self.store.set(self.event, json),
            Err(e) => {
                tracing::warn!("snapshot serialize failed for {}: {e}", self.event);
                return;
            }
        }
        if let Err(e) = self.app.emit(self.event, &value) {
            tracing::warn!("emit {} failed: {e}", self.event);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_value_emits() {
        let mut g = ChangeGate::default();
        assert!(g.should_emit(&1));
    }
    #[test]
    fn equal_value_is_suppressed() {
        let mut g = ChangeGate::default();
        g.should_emit(&1);
        assert!(!g.should_emit(&1));
    }
    #[test]
    fn changed_value_emits() {
        let mut g = ChangeGate::default();
        g.should_emit(&1);
        assert!(g.should_emit(&2));
    }
    #[test]
    fn snapshot_store_round_trips() {
        let s = SnapshotStore::default();
        assert!(s.get("widget:x").is_none());
        s.set("widget:x", serde_json::json!({"a": 1}));
        assert_eq!(s.get("widget:x"), Some(serde_json::json!({"a": 1})));
    }
}
