use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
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

/// AppHandle-free publish path: serialize, then under one lock decide, record the
/// snapshot and hand the JSON to `sink`. Holding the lock across all three keeps
/// gate, snapshot and the emitted value consistent under concurrent emits.
struct Publisher<T> {
    event: &'static str,
    store: SnapshotStore,
    gate: Mutex<ChangeGate<T>>,
}

impl<T: Serialize + PartialEq + Clone> Publisher<T> {
    fn new(event: &'static str, store: SnapshotStore) -> Self {
        Publisher { event, store, gate: Mutex::new(ChangeGate::default()) }
    }

    /// Returns whether `value` was new (recorded and handed to `sink`).
    fn publish(&self, value: T, sink: impl FnOnce(&'static str, &serde_json::Value)) -> bool {
        let json = match serde_json::to_value(&value) {
            Ok(j) => j,
            Err(e) => {
                tracing::warn!("serialize failed for {}: {e}", self.event);
                return false;
            }
        };
        let mut gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        if !gate.should_emit(&value) {
            return false;
        }
        self.store.set(self.event, json.clone());
        sink(self.event, &json);
        true
    }
}

/// Publishes state to the frontend only when it changes, and records it in the
/// snapshot store.
pub struct ChangeEmitter<T> {
    app: AppHandle,
    publisher: Publisher<T>,
}

impl<T: Serialize + PartialEq + Clone> ChangeEmitter<T> {
    pub fn new(app: AppHandle, event: &'static str, store: SnapshotStore) -> Self {
        ChangeEmitter { app, publisher: Publisher::new(event, store) }
    }

    pub fn emit(&self, value: T) {
        self.emit_changed(value);
    }

    /// [`emit`](Self::emit), returning whether the value was new (and so emitted).
    pub fn emit_changed(&self, value: T) -> bool {
        self.publisher.publish(value, |event, json| {
            if let Err(e) = self.app.emit(event, json) {
                tracing::warn!("emit {event} failed: {e}");
            }
        })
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

    struct Unserializable;
    impl PartialEq for Unserializable {
        fn eq(&self, _: &Self) -> bool { true }
    }
    impl Clone for Unserializable {
        fn clone(&self) -> Self { Unserializable }
    }
    impl Serialize for Unserializable {
        fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("nope"))
        }
    }

    #[test]
    fn publish_stores_snapshot_emits_json_and_suppresses_repeats() {
        let store = SnapshotStore::default();
        let p = Publisher::new("widget:t", store.clone());
        let mut sent = Vec::new();
        assert!(p.publish(5, |e, j| sent.push((e, j.clone()))));
        assert!(!p.publish(5, |e, j| sent.push((e, j.clone()))), "a repeat reports no change");
        assert!(p.publish(6, |e, j| sent.push((e, j.clone()))));
        assert_eq!(sent, vec![("widget:t", serde_json::json!(5)), ("widget:t", serde_json::json!(6))]);
        assert_eq!(store.get("widget:t"), Some(serde_json::json!(6)));
    }

    #[test]
    fn serialization_failure_does_not_advance_the_gate() {
        let store = SnapshotStore::default();
        let p = Publisher::new("widget:u", store.clone());
        let mut called = false;
        assert!(!p.publish(Unserializable, |_, _| called = true));
        assert!(!called);
        assert!(store.get("widget:u").is_none());
        assert!(p.gate.lock().unwrap().last.is_none());
    }

    #[test]
    fn emitter_with_app_handle_drops_cleanly() {
        // Constructing/dropping AppHandle-dependent types in the test exe must load
        // (guards the Common-Controls manifest in build.rs).
        let e: Option<ChangeEmitter<i32>> = None;
        drop(e);
    }
}