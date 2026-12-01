mod dns;
mod fayno;
mod lookup;
mod monitor;
mod report;
mod stats;
mod store;
mod trace;
mod tray;
mod tuf;
mod update;

use monitor::{now_ms, Monitor, Notice, Sink, Snapshot};
use serde::Serialize;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_notification::NotificationExt;

type Mon<'a> = State<'a, Arc<Monitor>>;

struct AppSink(AppHandle);

impl Sink for AppSink {
    fn snapshot(&self, snap: &Snapshot) {
        tray::update(&self.0, snap);
        let _ = self.0.emit("snapshot", snap);
    }

    fn notify(&self, n: &Notice) {
        let _ = self.0.notification().builder().title(&n.title).body(&n.body).show();
    }
}

#[derive(Serialize)]
struct LiveSeries {
    role: &'static str,
    label: &'static str,
    ip: std::net::IpAddr,
    data: Vec<stats::Sample>,
}

#[derive(Serialize)]
struct LiveDns {
    role: &'static str,
    label: &'static str,
    data: Vec<stats::Sample>,
}

#[derive(Serialize)]
struct Live {
    targets: Vec<LiveSeries>,
    dns: Vec<LiveDns>,
    traffic: Vec<(i64, f64, f64)>,
}

#[tauri::command]
fn get_live(mon: Mon) -> Live {
    let st = mon.state.lock().unwrap();
    let targets = st
        .targets()
        .into_iter()
        .map(|t| LiveSeries {
            data: st.series.get(&t.ip).map(|s| s.samples.iter().copied().collect()).unwrap_or_default(),
            role: t.role,
            label: t.label,
            ip: t.ip,
        })
        .collect();
    let dns = monitor::DNS_ROLES
        .iter()
        .map(|(role, label)| LiveDns {
            role,
            label,
            data: st.dns.get(role).map(|s| s.samples.iter().copied().collect()).unwrap_or_default(),
        })
        .collect();
    Live { targets, dns, traffic: st.traffic.iter().copied().collect() }
}

#[derive(Serialize)]
struct History {
    minutes: Vec<store::MinutePoint>,
    traffic: Vec<(i64, u64, u64)>,
    pauses: Vec<(i64, i64)>,
}

#[tauri::command]
fn get_history(mon: Mon, hours: u32) -> History {
    let since = now_ms() - i64::from(hours) * 3_600_000;
    History { minutes: mon.store.minutes(since), traffic: mon.store.traffic(since), pauses: mon.store.pauses(since) }
}

#[derive(Serialize)]
struct HopRecord {
    ttl: u8,
    ip: Option<std::net::IpAddr>,
    rtt: Option<f64>,
    info: Option<lookup::HopInfo>,
}

#[derive(Serialize)]
struct RouteRecord {
    ts: i64,
    source: Option<String>,
    as_path: Option<Vec<String>>,
    hops: Vec<HopRecord>,
}

#[tauri::command]
async fn get_route_history(mon: Mon<'_>, dest: String) -> Result<Vec<RouteRecord>, String> {
    let (role, ip) = match dest.as_str() {
        "cloudflare" => ("cloudflare", monitor::CLOUDFLARE),
        "google" => ("google", monitor::GOOGLE),
        _ => return Err(format!("unknown destination {dest}")),
    };
    let mut out = Vec::new();
    for (ts, source, json) in mon.store.routes(role) {
        let hops: Vec<trace::TraceHop> = serde_json::from_str(&json).map_err(|e| e.to_string())?;
        for hip in hops.iter().filter_map(|h| h.ip) {
            mon.lookup.info(hip, &mon.store, now_ms()).await;
        }
        let route = monitor::Route { dest: role, ip, ts, hops, error: None };
        let as_path = monitor::as_path(&route, &|ip| mon.lookup.cached(ip));
        let hops = route
            .hops
            .into_iter()
            .map(|h| HopRecord { info: h.ip.and_then(|ip| mon.lookup.cached(ip)), ttl: h.ttl, ip: h.ip, rtt: h.rtt })
            .collect();
        out.push(RouteRecord { ts, source, as_path, hops });
    }
    Ok(out)
}

#[derive(Serialize)]
struct NeighbourSnapshot {
    ts: i64,
    source: Option<String>,
    list: Vec<lookup::Neighbour>,
}

#[derive(Serialize)]
struct Neighbours {
    asn: u32,
    holder: Option<String>,
    snapshots: Vec<NeighbourSnapshot>,
}

#[tauri::command]
async fn get_neighbours(mon: Mon<'_>) -> Result<Option<Neighbours>, String> {
    let Some(asn) = monitor::isp_asn(&mon) else { return Ok(None) };
    let mut snapshots = Vec::new();
    for (ts, source, json) in mon.store.neighbours(asn) {
        let mut list: Vec<lookup::Neighbour> = serde_json::from_str(&json).map_err(|e| e.to_string())?;
        mon.lookup.fill_names(&mut list).await;
        snapshots.push(NeighbourSnapshot { ts, source, list });
    }
    Ok(Some(Neighbours { asn, holder: mon.lookup.holder(asn).await, snapshots }))
}

#[tauri::command]
fn get_events(mon: Mon, limit: u32) -> Vec<store::Event> {
    mon.store.events(limit)
}

#[tauri::command]
async fn ioda(mon: Mon<'_>, asn: u32) -> Result<serde_json::Value, String> {
    mon.lookup.ioda(asn, now_ms()).await
}

#[tauri::command]
fn trace_now(mon: Mon) {
    mon.trace_now.notify_one();
}

#[tauri::command]
fn open_dashboard(app: AppHandle) {
    tray::show_dashboard(&app);
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_positioner::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            let dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&dir)?;
            let cfg = match fayno::Config::from_build() {
                None => None,
                Some(Err(e)) => {
                    eprintln!("update: disabled, invalid build configuration: {e}");
                    None
                }
                Some(Ok(cfg)) => Some(cfg),
            };
            report::init(&dir, &app.package_info().version.to_string(), cfg.as_ref());
            for w in app.config().app.windows.clone() {
                if let Err(e) = WebviewWindowBuilder::from_config(app.handle(), &w).and_then(|b| b.build()) {
                    report::fatal("window_create_failed", &e);
                    return Err(e.into());
                }
            }
            let store = match store::Store::open(&dir.join("netwidget.db")) {
                Ok(s) => s,
                Err(e) => {
                    report::fatal("db_open_failed", &e);
                    return Err(e.into());
                }
            };
            report::set_consent(store.telemetry());
            let device = cfg.as_ref().map(|_| store::device_id(&dir, Some(&store)));
            let mon = Arc::new(Monitor::new(store));
            app.manage(mon.clone());
            let updates = cfg.zip(device.clone()).map(|(cfg, device)| {
                Arc::new(update::Updates::new(app.handle().clone(), mon.clone(), cfg, dir.clone(), device))
            });
            if let Some(u) = &updates {
                tauri::async_runtime::spawn(u.clone().run());
            }
            app.manage(update::Service(updates));
            if let Err(e) = tray::create(app.handle()) {
                report::fatal("tray_init_failed", &e);
                return Err(e.into());
            }
            if let Some(device) = device {
                report::attach(mon.clone(), device);
            }
            let sink: Arc<dyn Sink> = Arc::new(AppSink(app.handle().clone()));
            tauri::async_runtime::spawn(monitor::ping_loop(mon.clone(), sink.clone()));
            tauri::async_runtime::spawn(monitor::dns_loop(mon.clone()));
            tauri::async_runtime::spawn(monitor::trace_loop(mon, sink));
            #[cfg(debug_assertions)]
            if let Ok(spec) = std::env::var("NETWIDGET_SHOW") {
                let (label, anchor) = spec.split_once('#').unwrap_or((&spec, ""));
                if let Some(w) = app.get_webview_window(label) {
                    w.show()?;
                    w.set_focus()?;
                    if !anchor.is_empty() {
                        let js = format!("setTimeout(() => document.getElementById('{anchor}')?.scrollIntoView(), 4000)");
                        w.eval(&js)?;
                    }
                    if let Ok(js) = std::env::var("NETWIDGET_EVAL") {
                        w.eval(format!("setTimeout(() => {{ {js} }}, 45000)"))?;
                    }
                }
            }
            #[cfg(debug_assertions)]
            match std::env::var("NETWIDGET_TEST_PANIC").as_deref() {
                Ok("1") => {
                    tauri::async_runtime::spawn(async { panic!("NETWIDGET_TEST_PANIC in a tokio task") });
                }
                Ok("main") => {
                    let h = app.handle().clone();
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        let _ = h.run_on_main_thread(|| panic!("NETWIDGET_TEST_PANIC on the main thread"));
                    });
                }
                _ => {}
            }
            #[cfg(debug_assertions)]
            if let Ok(kind) = std::env::var("NETWIDGET_TEST_REPORT") {
                match report::Kind::parse(&kind) {
                    Some(k) => report::record(
                        k,
                        "netwidget_test_report",
                        Some(serde_json::json!({
                            "message": "NETWIDGET_TEST_REPORT",
                            "probe": format!(
                                "{}/Library gw 192.168.1.1 hop 2001:db8::1 AS15169 router.example.net",
                                std::env::var("HOME").unwrap_or_default()
                            ),
                        })),
                    ),
                    None => eprintln!("NETWIDGET_TEST_REPORT: unknown event type {kind}"),
                }
            }
            #[cfg(debug_assertions)]
            if std::env::var_os("NETWIDGET_TEST_NOTIFY").is_some() {
                app.notification().builder().title("Network Widget test").body("Notifications work").show()?;
            }
            Ok(())
        })
        .on_window_event(|w, e| match e {
            WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                let _ = w.hide();
            }
            WindowEvent::Focused(false) if w.label() == "panel" => tray::hide_panel(w.app_handle()),
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            get_live,
            get_history,
            get_route_history,
            get_neighbours,
            get_events,
            ioda,
            trace_now,
            open_dashboard,
            update::get_update,
            update::install_update,
            update::get_settings,
            update::set_telemetry
        ])
        .build(tauri::generate_context!())
        .expect("error while running tauri application")
        .run(|_, e| {
            if let RunEvent::Exit = e {
                report::clean_exit();
            }
        });
}
