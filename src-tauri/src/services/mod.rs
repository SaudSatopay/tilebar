pub mod audio;
pub mod battery;
pub mod claude;
pub mod media;
pub mod radios;
pub mod screentime;
pub mod weather;

use crate::emit::SnapshotStore;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tauri::AppHandle;

/// A background data source backing one widget.
pub trait Service: Send + Sync {
    fn widget_id(&self) -> &'static str;
    fn start(&self, ctx: ServiceCtx) -> anyhow::Result<()>;
    fn stop(&self);
}

/// Managed handle to the flag in `ServiceCtx::paused`, so shell code can set it.
#[derive(Clone)]
pub struct Paused(pub Arc<AtomicBool>);

/// Managed (as is the `ServiceCtx`), so the layout can change at runtime.
#[derive(Clone)]
pub struct ServiceCtx {
    pub app: AppHandle,
    pub snapshots: SnapshotStore,
    /// Set while the dock is hidden; services should skip non-essential work.
    pub paused: Arc<AtomicBool>,
}

/// Every service, running or not. Managed, for runtime layout changes ([`apply_layout`]).
pub struct ServiceRegistry(pub Vec<Arc<dyn Service>>);

/// Moves the running services from layout `old` to layout `new`: stops those whose widget left,
/// starts those whose widget joined, and never restarts one that stayed. At startup `old` is
/// empty. Stops may wait on a service's thread, so call it off the main thread at runtime.
pub fn apply_layout(old: &[String], new: &[String], registry: &ServiceRegistry, ctx: &ServiceCtx) {
    apply_selected(old, new, &registry.0, |s| s.start(ctx.clone()));
}

/// [`apply_layout`] with the start call injected. A service that fails to start is logged and
/// does not stop the others.
fn apply_selected(
    old: &[String],
    new: &[String],
    services: &[Arc<dyn Service>],
    mut start: impl FnMut(&dyn Service) -> anyhow::Result<()>,
) {
    let in_layout = |layout: &[String], svc: &Arc<dyn Service>| layout.iter().any(|id| id == svc.widget_id());
    for svc in services.iter().filter(|s| in_layout(old, s) && !in_layout(new, s)) {
        tracing::info!("service {}: its widget left the layout; stopping", svc.widget_id());
        svc.stop();
    }
    for svc in services.iter().filter(|s| !in_layout(old, s) && in_layout(new, s)) {
        if let Err(e) = start(svc.as_ref()) {
            tracing::error!("service {} failed to start: {e:#}", svc.widget_id());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Fake(&'static str);
    impl Service for Fake {
        fn widget_id(&self) -> &'static str {
            self.0
        }
        fn start(&self, _ctx: ServiceCtx) -> anyhow::Result<()> {
            unreachable!("tests start through the injected closure")
        }
        fn stop(&self) {}
    }

    fn services(ids: &[&'static str]) -> Vec<Arc<dyn Service>> {
        ids.iter().map(|id| Arc::new(Fake(id)) as Arc<dyn Service>).collect()
    }

    /// Records its stops in `log`; starts are recorded by the injected start closure.
    struct Recording(&'static str, Arc<Mutex<Vec<String>>>);
    impl Service for Recording {
        fn widget_id(&self) -> &'static str {
            self.0
        }
        fn start(&self, _ctx: ServiceCtx) -> anyhow::Result<()> {
            unreachable!("tests start through the injected closure")
        }
        fn stop(&self) {
            self.1.lock().unwrap().push(format!("stop {}", self.0));
        }
    }

    #[test]
    fn apply_layout_starts_added_stops_removed_keeps_rest() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let all: Vec<Arc<dyn Service>> =
            ["a", "b", "c", "d"].iter().map(|id| Arc::new(Recording(id, log.clone())) as Arc<dyn Service>).collect();
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        apply_selected(&ids(&["a", "b"]), &ids(&["b", "c"]), &all, |s| {
            log.lock().unwrap().push(format!("start {}", s.widget_id()));
            Ok(())
        });
        assert_eq!(*log.lock().unwrap(), vec!["stop a", "start c"], "b untouched, d never started");
        // The same layout again changes nothing.
        log.lock().unwrap().clear();
        apply_selected(&ids(&["b", "c"]), &ids(&["c", "b"]), &all, |_| unreachable!("nothing joined"));
        assert!(log.lock().unwrap().is_empty());
    }

    #[test]
    fn only_services_in_layout_are_started() {
        let layout = vec!["battery".to_string(), "apps".to_string()];
        let mut started = Vec::new();
        apply_selected(&[], &layout, &services(&["battery", "clock-weather"]), |s| {
            started.push(s.widget_id());
            Ok(())
        });
        assert_eq!(started, vec!["battery"]);
    }

    #[test]
    fn a_failing_service_does_not_stop_the_others() {
        let layout: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        let mut started = Vec::new();
        apply_selected(&[], &layout, &services(&["a", "b", "c"]), |s| {
            started.push(s.widget_id());
            if s.widget_id() == "b" { Err(anyhow::anyhow!("boom")) } else { Ok(()) }
        });
        assert_eq!(started, vec!["a", "b", "c"]);
    }
}