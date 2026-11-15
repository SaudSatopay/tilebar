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

#[derive(Clone)]
pub struct ServiceCtx {
    pub app: AppHandle,
    pub snapshots: SnapshotStore,
    /// Set while the dock is hidden; services should skip non-essential work.
    pub paused: Arc<AtomicBool>,
}

/// Starts only the services whose widget is present in `layout`.
pub fn start_for_layout(layout: &[String], services: &[Arc<dyn Service>], ctx: &ServiceCtx) {
    for svc in selected(layout, services) {
        if let Err(e) = svc.start(ctx.clone()) {
            tracing::error!("service {} failed to start: {e:#}", svc.widget_id());
        }
    }
}

/// The services whose widget id appears in `layout`.
fn selected<'a>(layout: &[String], services: &'a [Arc<dyn Service>]) -> Vec<&'a Arc<dyn Service>> {
    services.iter().filter(|s| layout.iter().any(|id| id == s.widget_id())).collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Fake service that records `start` calls. `start_for_layout` itself needs a
    /// real AppHandle (Wry), so the layout filter is tested through `selected`,
    /// which is exactly what `start_for_layout` iterates.
    struct Fake {
        id: &'static str,
        started: Arc<Mutex<Vec<&'static str>>>,
    }
    impl Service for Fake {
        fn widget_id(&self) -> &'static str {
            self.id
        }
        fn start(&self, ctx: ServiceCtx) -> anyhow::Result<()> {
            std::mem::forget(ctx); // avoid linking AppHandle drop glue into the test exe
            self.started.lock().unwrap().push(self.id);
            Ok(())
        }
        fn stop(&self) {}
    }

    #[test]
    fn only_services_in_layout_are_selected() {
        let started = Arc::new(Mutex::new(Vec::new()));
        let services: Vec<Arc<dyn Service>> = vec![
            Arc::new(Fake { id: "battery", started: started.clone() }),
            Arc::new(Fake { id: "clock-weather", started: started.clone() }),
        ];
        let layout = vec!["battery".to_string(), "apps".to_string()];
        let ids: Vec<_> = selected(&layout, &services).iter().map(|s| s.widget_id()).collect();
        assert_eq!(ids, vec!["battery"]);
        assert!(started.lock().unwrap().is_empty());
    }
}