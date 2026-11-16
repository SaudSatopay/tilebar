mod config;
mod emit;
mod services;

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use tauri::Manager;

/// Daily-rolling log files in `<data dir>\logs`, keeping the last 7.
fn init_tracing() -> Option<tracing_appender::non_blocking::WorkerGuard> {
    let appender = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix(config::APP_NAME.to_lowercase())
        .filename_suffix("log")
        .max_log_files(7)
        .build(config::data_dir().join("logs"))
        .ok()?;
    let (writer, guard) = tracing_appender::non_blocking(appender);
    tracing_subscriber::fmt()
        .with_writer(writer)
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init()
        .ok()?;
    Some(guard)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let _log_guard = init_tracing();
    let cfg = config::Config::load(&config::data_dir());
    let snapshots = emit::SnapshotStore::default();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|_app, _args, _cwd| {}))
        .plugin(tauri_plugin_opener::init())
        .manage(snapshots.clone())
        .manage(Mutex::new(cfg.clone()))
        .invoke_handler(tauri::generate_handler![emit::snapshot])
        .setup(move |app| {
            let ctx = services::ServiceCtx {
                app: app.handle().clone(),
                snapshots: app.state::<emit::SnapshotStore>().inner().clone(),
                paused: Arc::new(AtomicBool::new(false)),
            };
            // Widget services are registered by later tasks.
            let all: Vec<Arc<dyn services::Service>> = Vec::new();
            services::start_for_layout(&cfg.layout, &all, &ctx);
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
