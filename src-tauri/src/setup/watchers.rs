//! Runtime watchers: location, git, file, background scanner, clipboard.
//! (Extracted verbatim from the `run()` setup closure in `lib.rs`.)

/// Start all runtime watchers. Failures are logged, never fatal: a broken
/// file watcher must not abort `setup` (which silently kills a release
/// build where the console is hidden by `windows_subsystem`).
pub fn start_watchers(app: &mut tauri::App, handle: &tauri::AppHandle) {
    use tauri::Manager;
    let watcher = crate::location_watcher::LocationWatcher::new(handle.clone());
    let watcher_spawn = watcher.clone();
    tauri::async_runtime::spawn(async move {
        watcher_spawn.watch_all_enabled().await;
    });
    app.manage(watcher);

    let git_watcher = crate::git_watcher::GitWatcher::new(handle.clone());
    app.manage(git_watcher);

    let beads_watcher = crate::beads::BeadsWatcher::new(handle.clone());
    app.manage(beads_watcher);

    match crate::file_watcher::FileWatcher::new(handle.clone()) {
        Ok(w) => {
            app.manage(std::sync::Arc::new(w));
        }
        Err(e) => {
            eprintln!("[watcher] file watcher disabled, continuing without it: {e}");
        }
    }

    crate::search::background::start_background_scanner(handle.clone(), 15);
    crate::clipboard_history::start_watcher(handle.clone());
    if let Ok(app_dir) = handle.path().app_data_dir() {
        let share_state = app.state::<crate::share::ShareState>().inner().clone();
        crate::share::init_and_autostart(app_dir, share_state);
    }
}
