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

#[derive(Clone)]
pub struct ServiceCtx {
    pub app: AppHandle,
    pub snapshots: SnapshotStore,
    /// Set while the dock is hidden; services should skip non-essential work.
    pub paused: Arc<AtomicBool>,
}

/// Starts only the services whose widget is present in `layout`.
pub fn start_for_layout(layout: &[String], services: &[Arc<dyn Service>], ctx: &ServiceCtx) {
    start_selected(layout, services, |s| s.start(ctx.clone()));
}

/// Selection + start loop behind `start_for_layout`, with the actual start call
/// injected. A failing service is logged and does not stop the others.
fn start_selected(
    layout: &[String],
    services: &[Arc<dyn Service>],
    mut start: impl FnMut(&dyn Service) -> anyhow::Result<()>,
) {
    for svc in services.iter().filter(|s| layout.iter().any(|id| id == s.widget_id())) {
        if let Err(e) = start(svc.as_ref()) {
            tracing::error!("service {} failed to start: {e:#}", svc.widget_id());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn only_services_in_layout_are_started() {
        let layout = vec!["battery".to_string(), "apps".to_string()];
        let mut started = Vec::new();
        start_selected(&layout, &services(&["battery", "clock-weather"]), |s| {
            started.push(s.widget_id());
            Ok(())
        });
        assert_eq!(started, vec!["battery"]);
    }

    #[test]
    fn a_failing_service_does_not_stop_the_others() {
        let layout: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        let mut started = Vec::new();
        start_selected(&layout, &services(&["a", "b", "c"]), |s| {
            started.push(s.widget_id());
            if s.widget_id() == "b" { Err(anyhow::anyhow!("boom")) } else { Ok(()) }
        });
        assert_eq!(started, vec!["a", "b", "c"]);
    }
}