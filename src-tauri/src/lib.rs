mod appearance;
mod apps;
mod config;
mod dockimg;
mod emit;
mod popover;
mod previews;
mod services;
mod settings;
mod shell;

use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};
use tauri::{Manager, RunEvent, WindowEvent};
use tracing_appender::non_blocking::WorkerGuard;

pub use shell::watchdog::Role as WatchdogRole;

/// Keeps the log writer alive until `RunEvent::Exit`, where dropping it flushes the last lines
/// (Tauri's event loop ends the process without returning from `run`).
static LOG_GUARD: Mutex<Option<WorkerGuard>> = Mutex::new(None);

/// Daily-rolling log files `<prefix>.<date>.log` in `<data dir>\logs`, keeping the last 7.
fn init_tracing(prefix: &str) -> Option<WorkerGuard> {
    let appender = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix(prefix)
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

/// Any panic restores the taskbar first (spec §5.3), then reports as usual.
fn install_panic_hook() {
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        shell::taskbar::emergency_restore();
        report(info);
    }));
}

/// Debug builds share the `tauri dev` console. Ctrl+C or closing it ends the process through
/// `ExitProcess` with no hooks, and cargo's kill-on-close job may take the watchdog with it,
/// so restore the taskbar first.
#[cfg(debug_assertions)]
fn install_console_ctrl_handler() {
    use windows::Win32::System::Console::SetConsoleCtrlHandler;

    unsafe extern "system" fn on_console_ctrl(event: u32) -> windows::core::BOOL {
        tracing::warn!("console control event {event}: restoring the taskbar before exit");
        shell::taskbar::emergency_restore();
        // Not handled: the default handler still ends the process.
        false.into()
    }
    if let Err(e) = unsafe { SetConsoleCtrlHandler(Some(on_console_ctrl), true) } {
        tracing::warn!("SetConsoleCtrlHandler failed: {e}");
    }
}

/// The watchdog role these process arguments ask for (`--watchdog <pid>` and its launcher);
/// `None` means run the app.
pub fn watchdog_role(args: impl IntoIterator<Item = String>) -> Option<WatchdogRole> {
    shell::watchdog::role(args)
}

/// Runs a watchdog role instead of the app; Tauri is never started.
pub fn run_watchdog(role: WatchdogRole) -> ExitCode {
    let _log_guard = init_tracing("watchdog");
    shell::watchdog::run_role(role)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    *LOG_GUARD.lock().unwrap_or_else(PoisonError::into_inner) = init_tracing(&config::APP_NAME.to_lowercase());
    install_panic_hook();
    #[cfg(debug_assertions)]
    install_console_ctrl_handler();
    let cfg = config::Config::load(&config::data_dir());
    let snapshots = emit::SnapshotStore::default();
    // One flag for services and the fullscreen watcher: managed for the shell, cloned into ServiceCtx.
    let paused = Arc::new(AtomicBool::new(false));

    let claude = Arc::new(services::claude::ClaudeService::default());
    let weather = Arc::new(services::weather::WeatherService::default());
    tauri::Builder::default()
        // First: a second instance exits inside this plugin's setup, before ours touches the taskbar.
        .plugin(tauri_plugin_single_instance::init(|_app, _args, _cwd| {}))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, None))
        .on_menu_event(|app, event| settings::on_menu_event(app, event.id().as_ref()))
        .manage(snapshots.clone())
        .manage(services::Paused(paused.clone()))
        .manage(claude.clone())
        .manage(weather.clone())
        .manage(Mutex::new(cfg.clone()))
        // `http://dockimg.localhost/{icon,art}/<hash>.png`, registered once here (see `dockimg`).
        .register_asynchronous_uri_scheme_protocol(dockimg::SCHEME, dockimg::handle)
        .invoke_handler(tauri::generate_handler![
            emit::snapshot,
            shell::set_dock_content_width,
            shell::quit_and_restore,
            popover::show_popover,
            popover::hide_popover,
            popover::set_popover_content_size,
            services::media::media_command,
            services::claude::refresh_claude,
            services::weather::search_city,
            settings::get_settings,
            settings::get_layout,
            settings::set_layout,
            settings::update_settings,
            settings::open_settings_window,
            settings::open_widget_picker,
            settings::show_dock_menu,
            shell::set_edge,
            shell::set_dock_drag_offset,
            shell::dock_window::set_drag_escape,
            shell::glass::set_glass_tiles,
            shell::glass::glass_freeze,
            shell::ms_settings::open_settings,
            services::audio::set_volume,
            services::audio::toggle_mute,
            services::audio::nudge_volume,
            services::radios::set_radio,
            shell::keys::notification_center,
            shell::start_menu,
            apps::actions::app_click,
            apps::actions::app_action,
            apps::actions::app_menu_closed,
            shell::tray::tray_click,
            previews::show_previews,
            previews::hide_previews,
            previews::set_preview_slots,
            previews::preview_activate,
            previews::preview_close,
            apps::set_app_icon_rects
        ])
        .setup(move |app| {
            // First, so every window finds the snapshot when it loads.
            appearance::publish(app.handle());
            shell::setup(app)?;
            popover::setup(app);
            previews::setup(app);
            // Release builds only: a dev build must not register its debug exe to start at login.
            #[cfg(not(debug_assertions))]
            settings::init_launch_at_login(app.handle());
            let ctx = services::ServiceCtx {
                app: app.handle().clone(),
                snapshots: app.state::<emit::SnapshotStore>().inner().clone(),
                paused: paused.clone(),
            };
            let apps = Arc::new(apps::AppsService::new());
            // Managed so the apps commands can reach its windows and last foreground window.
            app.manage(apps.clone());
            // After the apps service is managed: it maps a minimizing window to its dock icon.
            shell::minanim::start(app.handle().clone());
            let registry = services::ServiceRegistry(vec![
                apps,
                claude.clone(),
                weather.clone(),
                Arc::new(services::media::MediaService::default()),
                Arc::new(services::battery::BatteryService::default()),
                Arc::new(services::audio::AudioService),
                Arc::new(services::radios::RadiosService),
                Arc::new(services::screentime::ScreenTimeService),
            ]);
            // The same layout `get_layout` gives the dock, fallback included. Nothing runs yet.
            let layout = cfg.effective_layout();
            services::apply_layout(&[], &layout, &registry, &ctx);
            settings::publish_layout(app.handle(), layout);
            settings::publish_edit_mode_off(app.handle());
            // `set_layout` starts and stops services from here on.
            app.manage(registry);
            app.manage(ctx);
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| match event {
            // Fires inside tao's WM_DPICHANGED, before tao resizes the dock; the dock subclass
            // requests another reposition after that resize.
            RunEvent::WindowEvent { label, event: WindowEvent::ScaleFactorChanged { .. }, .. }
                if label == "dock" =>
            {
                shell::appbar::request_reposition()
            }
            // Closing the dock quits through the one exit path, never leaving the app running
            // with the taskbar hidden and no dock.
            RunEvent::WindowEvent { label, event: WindowEvent::CloseRequested { api, .. }, .. }
                if label == "dock" =>
            {
                api.prevent_close();
                shell::taskbar::quit_and_restore(app);
            }
            RunEvent::ExitRequested { .. } => shell::taskbar::quit_and_restore(app),
            RunEvent::Exit => {
                previews::stop();
                services::screentime::flush_and_stop();
                shell::appbar::APPBAR.unregister();
                drop(LOG_GUARD.lock().unwrap_or_else(PoisonError::into_inner).take());
            }
            _ => {}
        });
}
