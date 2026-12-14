use tauri::{
    AppHandle, Emitter, Manager,
    menu::{IsMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};
use tauri_plugin_shell::ShellExt;

use std::collections::HashMap;
use std::sync::{Mutex, RwLock};

const TRAY_ID: &str = "orca-tray";
const TOOLTIP: &str = "Orca — Container Desktop";

/// The tray's text in the GUI's language, keyed by the English text. The GUI
/// sends it (`set_tray_labels`) at startup and on every language switch; until
/// then, and for anything missing, the menu is in English.
static LABELS: RwLock<Option<HashMap<String, String>>> = RwLock::new(None);

/// The instances the menu last showed, so a language switch can rebuild it as is.
static LAST_INSTANCES: Mutex<Vec<(String, Vec<String>)>> = Mutex::new(Vec::new());

fn tr(english: &str) -> String {
    LABELS
        .read()
        .ok()
        .and_then(|l| {
            l.as_ref()
                .and_then(|m| m.get(english).filter(|v| !v.is_empty()).cloned())
        })
        .unwrap_or_else(|| english.to_string())
}

/// Use the GUI's translations of the tray text and rebuild the menu with them.
pub fn set_labels(app: &AppHandle, labels: HashMap<String, String>) {
    if let Ok(mut l) = LABELS.write() {
        *l = Some(labels);
    }
    let instances = LAST_INSTANCES.lock().map(|i| i.clone()).unwrap_or_default();
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        if let Ok(menu) = build_menu(app, &instances) {
            let _ = tray.set_menu(Some(menu));
        }
        let _ = tray.set_tooltip(Some(tr(TOOLTIP)));
    }
}

/// Build the tray menu: running worktree instances (with their URLs) on top,
/// then the window controls.
fn build_menu(app: &AppHandle, instances: &[(String, Vec<String>)]) -> tauri::Result<Menu<tauri::Wry>> {
    let mut items: Vec<Box<dyn IsMenuItem<tauri::Wry>>> = Vec::new();
    if !instances.is_empty() {
        items.push(Box::new(MenuItem::with_id(
            app,
            "instances-title",
            tr("Running instances"),
            false,
            None::<&str>,
        )?));
        for (label, urls) in instances {
            if urls.is_empty() {
                items.push(Box::new(MenuItem::with_id(
                    app,
                    format!("inst:{label}"),
                    label,
                    false,
                    None::<&str>,
                )?));
                continue;
            }
            let entries: Vec<MenuItem<tauri::Wry>> = urls
                .iter()
                .map(|u| {
                    MenuItem::with_id(
                        app,
                        format!("open:{u}"),
                        tr("Open {url}").replace("{url}", u),
                        true,
                        None::<&str>,
                    )
                })
                .collect::<tauri::Result<_>>()?;
            let refs: Vec<&dyn IsMenuItem<tauri::Wry>> =
                entries.iter().map(|e| e as &dyn IsMenuItem<tauri::Wry>).collect();
            items.push(Box::new(Submenu::with_items(app, label, true, &refs)?));
        }
        items.push(Box::new(PredefinedMenuItem::separator(app)?));
    }
    items.push(Box::new(MenuItem::with_id(
        app,
        "show",
        tr("Show Orca"),
        true,
        None::<&str>,
    )?));
    items.push(Box::new(MenuItem::with_id(
        app,
        "hide",
        tr("Hide Window"),
        true,
        None::<&str>,
    )?));
    items.push(Box::new(PredefinedMenuItem::separator(app)?));
    items.push(Box::new(MenuItem::with_id(
        app,
        "quit",
        tr("Quit Orca"),
        true,
        None::<&str>,
    )?));
    let refs: Vec<&dyn IsMenuItem<tauri::Wry>> = items.iter().map(|i| i.as_ref()).collect();
    Menu::with_items(app, &refs)
}

/// Keep the tray's instance list current.
fn spawn_refresh(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut last: Option<Vec<(String, Vec<String>)>> = None;
        loop {
            let now = crate::commands::running_instances_for_tray().await;
            if last.as_ref() != Some(&now) {
                if let Ok(mut l) = LAST_INSTANCES.lock() {
                    l.clone_from(&now);
                }
                if let (Some(tray), Ok(menu)) = (app.tray_by_id(TRAY_ID), build_menu(&app, &now)) {
                    let _ = tray.set_menu(Some(menu));
                }
                last = Some(now);
            }
            tokio::time::sleep(std::time::Duration::from_secs(15)).await;
        }
    });
}

/// Show or hide the tray icon and (macOS) the Dock icon, as Settings has them.
/// Orca always keeps one of the two: without the tray icon, the Dock icon
/// stays whatever the setting says, or there'd be no way back to the window.
pub fn apply_presence(app: &AppHandle, show_tray_icon: bool, show_in_dock: bool) {
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let _ = tray.set_visible(show_tray_icon);
    }
    #[cfg(target_os = "macos")]
    {
        let dock = show_in_dock || !show_tray_icon;
        let _ = app.set_dock_visibility(dock);
        // Without a Dock icon, macOS deactivates the app: keep an open window in front.
        if !dock
            && let Some(window) = app.get_webview_window("main")
            && window.is_visible().unwrap_or(false)
        {
            let _ = window.set_focus();
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = show_in_dock;
}

/// Bring the main window up, in front of other apps' windows.
pub fn show_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        // An app without a Dock icon isn't activated by showing a window.
        #[cfg(target_os = "macos")]
        let _ = app.show();
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        let _ = window.emit("orca-window-visible", true);
    }
}

pub fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    let menu = build_menu(app, &[])?;

    let _tray = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip(tr(TOOLTIP))
        // A template on macOS (recoloured for light and dark menu bars), as is elsewhere.
        .icon_templated(tauri::image::Image::from_bytes(include_bytes!("../icons/tray-32x32.png")).expect("tray icon"))
        .menu(&menu)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_main(app),
            "hide" => {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.hide();
                    let _ = window.emit("orca-window-visible", false);
                }
            }
            "quit" => {
                app.exit(0);
            }
            id => {
                if let Some(url) = id.strip_prefix("open:") {
                    #[allow(deprecated)]
                    let _ = app.shell().open(url, None);
                }
            }
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        })
        .build(app)?;

    // As Settings has them. The file is read directly: the daemon may not be up yet.
    let config = orca_core::config::OrcaConfig::load().unwrap_or_default();
    apply_presence(app, config.show_tray_icon, config.show_in_dock);

    spawn_refresh(app.clone());
    Ok(())
}
