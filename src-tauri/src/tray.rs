use crate::monitor::{Level, Monitor, Snapshot};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager};
use tauri_plugin_positioner::{Position, WindowExt};

const TRAY_ID: &str = "netwidget";
static LAST_HIDE: Mutex<Option<Instant>> = Mutex::new(None);
static LAST_LEVEL: Mutex<Option<Level>> = Mutex::new(None);

pub fn create(app: &AppHandle) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "Open dashboard", true, None::<&str>)?;
    let trace = MenuItem::with_id(app, "trace", "Re-run traceroute", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &trace, &quit])?;
    TrayIconBuilder::with_id(TRAY_ID)
        .icon(dot(Level::Starting))
        .tooltip("Network monitor")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, e| match e.id.as_ref() {
            "open" => show_dashboard(app),
            "trace" => app.state::<Arc<Monitor>>().trace_now.notify_one(),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, e| {
            tauri_plugin_positioner::on_tray_event(tray.app_handle(), &e);
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                toggle_panel(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

pub fn update(app: &AppHandle, snap: &Snapshot) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else { return };
    let mut last = LAST_LEVEL.lock().unwrap();
    if *last != Some(snap.level) {
        let _ = tray.set_icon(Some(dot(snap.level)));
        *last = Some(snap.level);
    }
    let rtt = snap.targets.iter().find(|t| t.target.role == "cloudflare").and_then(|t| t.last);
    let title = match (snap.level, rtt) {
        (Level::Outage | Level::Offline, _) => "offline".to_string(),
        (_, Some(r)) => format!("{r:.0} ms"),
        _ => "—".to_string(),
    };
    #[cfg(target_os = "macos")]
    let _ = tray.set_title(Some(&title));
    let _ = tray.set_tooltip(Some(&format!("{} · {title}", snap.text)));
}

fn toggle_panel(app: &AppHandle) {
    let Some(w) = app.get_webview_window("panel") else { return };
    if w.is_visible().unwrap_or(false) {
        hide_panel(app);
        return;
    }
    // A click on the tray first blurs the open panel (which hides it); don't reopen it on the same click.
    if LAST_HIDE.lock().unwrap().is_some_and(|t| t.elapsed() < Duration::from_millis(300)) {
        return;
    }
    let pos = if cfg!(target_os = "macos") { Position::TrayCenter } else { Position::TrayBottomCenter };
    let _ = w.move_window(pos);
    let _ = w.show();
    let _ = w.set_focus();
}

pub fn hide_panel(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("panel") {
        let _ = w.hide();
        *LAST_HIDE.lock().unwrap() = Some(Instant::now());
    }
}

pub fn show_dashboard(app: &AppHandle) {
    hide_panel(app);
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

fn dot(level: Level) -> Image<'static> {
    let (r, g, b) = match level {
        Level::Ok => (0x0c, 0xa3, 0x0c),
        Level::Degraded => (0xfa, 0xb2, 0x19),
        Level::Outage | Level::Offline => (0xd0, 0x3b, 0x3b),
        Level::Starting => (0x89, 0x87, 0x81),
    };
    const N: u32 = 36;
    let c = (N as f32 - 1.0) / 2.0;
    let rad = 8.0;
    let mut px = Vec::with_capacity((N * N * 4) as usize);
    for y in 0..N {
        for x in 0..N {
            let d = ((x as f32 - c).powi(2) + (y as f32 - c).powi(2)).sqrt();
            let a = (rad + 0.5 - d).clamp(0.0, 1.0);
            px.extend_from_slice(&[r, g, b, (a * 255.0) as u8]);
        }
    }
    Image::new_owned(px, N, N)
}
