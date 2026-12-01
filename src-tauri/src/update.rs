use crate::fayno::{self, CheckOptions};
use crate::monitor::{now_ms, Monitor};
use crate::report::{self, Kind};
use crate::store::Event;
use crate::tuf;
use serde::Serialize;
use serde_json::json;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, State};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_updater::UpdaterExt;
use tokio::sync::watch;

const FIRST_CHECK: Duration = Duration::from_secs(30);
const INTERVAL: Duration = Duration::from_secs(6 * 3600);
pub const PLATFORM: &str = if cfg!(target_os = "macos") { "darwin" } else { std::env::consts::OS };
// The updater plugin's {{arch}} (aarch64, x86_64), except that faynoSync only accepts
// alphanumeric arch names, so x86_64 is published and checked as amd64.
pub const ARCH: &str = if cfg!(target_arch = "x86_64") { "amd64" } else { std::env::consts::ARCH };

// Stable, machine-readable failure reasons, sent as faynoSync report reasons.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    CheckFailed,
    ArtifactMissing,
    DownloadFailed,
    SignatureVerificationFailed,
    TufExpired,
    TufRollback,
    TufSignatureInvalid,
    TufTargetMismatch,
    TufMetadataInvalid,
    TufFetchFailed,
    InstallFailed,
}

impl Failure {
    pub fn reason(self) -> &'static str {
        match self {
            Self::CheckFailed => "check_failed",
            Self::ArtifactMissing => "artifact_missing",
            Self::DownloadFailed => "download_failed",
            Self::SignatureVerificationFailed => "signature_verification_failed",
            Self::TufExpired => "tuf_expired",
            Self::TufRollback => "tuf_rollback",
            Self::TufSignatureInvalid => "tuf_signature_invalid",
            Self::TufTargetMismatch => "tuf_target_mismatch",
            Self::TufMetadataInvalid => "tuf_metadata_invalid",
            Self::TufFetchFailed => "tuf_fetch_failed",
            Self::InstallFailed => "install_failed",
        }
    }

    // Only failures that point at a broken or tampered release; connectivity never is one.
    fn reported(self) -> bool {
        matches!(
            self,
            Self::ArtifactMissing
                | Self::SignatureVerificationFailed
                | Self::TufExpired
                | Self::TufRollback
                | Self::TufSignatureInvalid
                | Self::TufTargetMismatch
                | Self::TufMetadataInvalid
        )
    }
}

// The updater replaces the bundle in place, which cannot work from a mounted DMG or a translocated copy.
fn install_blocker(bundle: &Path) -> Option<&'static str> {
    if bundle.components().any(|c| c.as_os_str() == "AppTranslocation") {
        return Some("app_translocated");
    }
    let probe = bundle.parent()?.join(format!(".netwidget-write-test-{}", std::process::id()));
    match std::fs::File::create(&probe) {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            None
        }
        Err(e) => io_reason(&e).filter(|r| *r == "read_only_volume"),
    }
}

fn io_reason(e: &std::io::Error) -> Option<&'static str> {
    const EROFS: i32 = 30;
    if e.raw_os_error() == Some(EROFS) {
        Some("read_only_volume")
    } else if e.kind() == std::io::ErrorKind::PermissionDenied {
        Some("access_denied")
    } else {
        None
    }
}

fn running_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.ancestors().find(|p| p.extension().is_some_and(|e| e == "app")).map(Path::to_path_buf)
}

#[derive(Debug)]
pub enum UpdateError {
    Offline(String),
    Failed(Failure, String),
}

impl UpdateError {
    pub fn failed(f: Failure, e: impl fmt::Display) -> Self {
        Self::Failed(f, e.to_string())
    }
}

fn plugin_error(e: tauri_plugin_updater::Error, f: Failure) -> UpdateError {
    use tauri_plugin_updater::Error as E;
    match e {
        E::Reqwest(r) if r.is_connect() || r.is_timeout() => UpdateError::Offline(r.to_string()),
        E::Minisign(_) | E::Base64(_) | E::SignatureUtf8(_) | E::MissingSignedVersion | E::SignedVersionMismatch { .. } => {
            UpdateError::failed(Failure::SignatureVerificationFailed, e)
        }
        e => UpdateError::failed(f, e),
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct View {
    version: String,
    changelog: String,
    critical: bool,
    received: u64,
    total: Option<u64>,
    ready: bool,
    error: Option<String>,
    blocked: bool,
}

pub struct Updates {
    app: AppHandle,
    mon: Arc<Monitor>,
    client: fayno::Client,
    tuf_dir: PathBuf,
    device: String,
    view: Mutex<Option<View>>,
    pending: Mutex<Option<(tauri_plugin_updater::Update, Vec<u8>)>>,
    abort: watch::Sender<bool>,
}

impl Updates {
    pub fn new(app: AppHandle, mon: Arc<Monitor>, cfg: fayno::Config, data_dir: PathBuf, device: String) -> Self {
        let tuf_dir = data_dir.join("tuf").join(&cfg.owner).join(&cfg.app);
        Self {
            app,
            mon,
            client: fayno::Client::new(cfg),
            tuf_dir,
            device,
            view: Mutex::default(),
            pending: Mutex::default(),
            abort: watch::channel(false).0,
        }
    }

    pub async fn run(self: Arc<Self>) {
        self.record_installed();
        tokio::time::sleep(FIRST_CHECK).await;
        loop {
            if self.pending.lock().unwrap().is_none() {
                match self.check().await {
                    Ok(()) => {}
                    Err(UpdateError::Offline(e)) => eprintln!("update: offline, next check in 6 h: {e}"),
                    Err(UpdateError::Failed(f, e)) => self.fail(f, &e),
                }
            }
            tokio::time::sleep(INTERVAL).await;
        }
    }

    fn fail(&self, f: Failure, detail: &str) {
        eprintln!("update: {}: {detail}", f.reason());
        if f.reported() {
            report::record(Kind::UpdateFailure, f.reason(), Some(json!({ "error": detail })));
        }
        self.set_view(|v| v.error = Some(f.reason().into()));
    }

    fn set_view(&self, f: impl FnOnce(&mut View)) {
        let mut view = self.view.lock().unwrap();
        if let Some(v) = view.as_mut() {
            f(v);
            let _ = self.app.emit("update", &*view);
        }
    }

    fn log(&self, message: String) {
        self.mon.log(&Event { ts: now_ms(), level: "info".into(), kind: "update".into(), message });
    }

    fn record_installed(&self) {
        let store = &self.mon.store;
        if let Some(target) = store.setting("pending_install") {
            if target == self.app.package_info().version.to_string() {
                self.log(format!("Update installed: version {target}"));
            }
            store.set_setting("pending_install", None);
        }
    }

    async fn check(&self) -> Result<(), UpdateError> {
        let store = &self.mon.store;
        let version = self.app.package_info().version.to_string();
        let device = store.telemetry().then(|| self.device.clone());
        let opts = CheckOptions { version: &version, platform: PLATFORM, arch: ARCH, device_id: device.as_deref() };
        self.abort.send_replace(false);
        let update = fayno::cancellable(&mut self.abort.subscribe(), self.native_check(&opts))
            .await
            .ok_or_else(|| UpdateError::Offline("aborted".into()))??;
        eprintln!("update: checked {version}, update available: {}", update.is_some());
        let Some(update) = update else { return Ok(()) };
        if let Some(r) = fayno::rollout(&update.raw_json, opts.device_id).filter(|r| !r.eligible) {
            eprintln!("update: {} is rolled out to {}%, this install (bucket {:?}) is outside it", update.version, r.percent, r.bucket);
            return Ok(());
        }
        // Not part of Tauri's schema: faynoSync adds it and the plugin keeps the whole response.
        let critical = update.raw_json["critical"].as_bool().unwrap_or(false);
        self.announce(&update.version, critical);
        let changelog = update.body.clone().unwrap_or_default();
        let blocker = running_bundle().as_deref().and_then(install_blocker);
        *self.view.lock().unwrap() = Some(View {
            version: update.version.clone(),
            changelog,
            critical,
            blocked: blocker.is_some(),
            ..Default::default()
        });
        if let Some(reason) = blocker {
            eprintln!("update: {} available, but {reason}: not downloading", update.version);
            let _ = self.app.emit("update", &*self.view.lock().unwrap());
            if store.setting("install_blocked").as_deref() != Some(reason) {
                store.set_setting("install_blocked", Some(reason));
                report::record(Kind::InstallFailure, reason, None);
            }
            return Ok(());
        }

        let mut last_emit = 0;
        let mut progress = |received: u64, total: Option<u64>| {
            if received - last_emit >= 256 * 1024 || Some(received) == total {
                last_emit = received;
                self.set_view(|v| (v.received, v.total) = (received, total));
            }
        };
        let bytes = if self.client.config().tuf {
            // Never falls back to a plain download: a TUF failure aborts the update.
            let cfg = self.client.config();
            let target = tuf::locate(update.download_url.as_str(), &cfg.owner, &cfg.app).map_err(|e| UpdateError::failed(Failure::ArtifactMissing, e))?;
            let bytes = tuf::download(self.client.http(), &self.tuf_dir, &target, &mut progress).await?;
            update.verify(&bytes).map_err(|e| plugin_error(e, Failure::SignatureVerificationFailed))?;
            bytes
        } else {
            let mut received = 0u64;
            update
                .download(
                    |n, total| {
                        received += n as u64;
                        progress(received, total);
                    },
                    || {},
                )
                .await
                .map_err(|e| plugin_error(e, Failure::DownloadFailed))?
        };
        *self.pending.lock().unwrap() = Some((update, bytes));
        self.set_view(|v| v.ready = true);
        crate::tray::set_update_ready(&self.app, true);
        Ok(())
    }

    // Edge first, then the API. The edge answers 200 {"status":"no_content"} where the API answers 204: the plugin cannot
    // parse it and moves on to the API, and if nothing parses the result is "no update".
    async fn native_check(&self, o: &CheckOptions<'_>) -> Result<Option<tauri_plugin_updater::Update>, UpdateError> {
        let cfg = self.client.config();
        let mut endpoints = Vec::new();
        if let Some(edge) = &cfg.edge {
            endpoints.push(fayno::edge_url(edge, cfg, o, "tauri"));
        }
        endpoints.push(fayno::check_url(&cfg.base, cfg, o, "tauri"));
        let mut builder = self.app.updater_builder();
        if let Some(token) = &cfg.download_token {
            builder = builder.header(fayno::DOWNLOAD_TOKEN_HEADER, token).map_err(|e| UpdateError::failed(Failure::CheckFailed, e))?;
        }
        if let Some(id) = o.device_id {
            builder = builder.header("X-Device-ID", id).map_err(|e| UpdateError::failed(Failure::CheckFailed, e))?;
        }
        let updater = builder
            .endpoints(endpoints)
            .and_then(|b| b.timeout(Duration::from_secs(30)).build())
            .map_err(|e| UpdateError::failed(Failure::CheckFailed, e))?;
        match updater.check().await {
            Ok(u) => Ok(u),
            Err(tauri_plugin_updater::Error::Serialization(e)) => {
                eprintln!("update: no installable release from the tauri endpoints: {e}");
                Ok(None)
            }
            Err(tauri_plugin_updater::Error::ReleaseNotFound) => Ok(None),
            Err(e) => Err(plugin_error(e, Failure::CheckFailed)),
        }
    }

    fn announce(&self, version: &str, critical: bool) {
        let store = &self.mon.store;
        if store.setting("update_seen").as_deref() == Some(version) {
            return;
        }
        store.set_setting("update_seen", Some(version));
        self.log(format!("Update available: version {version}{}", if critical { " (critical)" } else { "" }));
        if critical {
            let _ = self
                .app
                .notification()
                .builder()
                .title("Critical update available")
                .body(format!("Network Widget {version} is being downloaded. Restart from the panel to install it."))
                .show();
        }
    }

    fn install(&self) -> Result<(), String> {
        let Some((update, bytes)) = self.pending.lock().unwrap().take() else { return Err("no update downloaded".into()) };
        let store = &self.mon.store;
        store.set_setting("pending_install", Some(&update.version));
        if let Err(e) = update.install(&bytes) {
            store.set_setting("pending_install", None);
            crate::tray::set_update_ready(&self.app, false);
            let cause = match &e {
                tauri_plugin_updater::Error::Io(io) => io_reason(io),
                tauri_plugin_updater::Error::AuthenticationFailed => Some("access_denied"),
                _ => None,
            };
            let (f, detail) = match plugin_error(e, Failure::InstallFailed) {
                UpdateError::Failed(f, d) => (f, d),
                UpdateError::Offline(d) => (Failure::InstallFailed, d),
            };
            if f == Failure::InstallFailed {
                report::record(Kind::InstallFailure, cause.unwrap_or(f.reason()), Some(json!({ "error": detail })));
            }
            self.fail(f, &detail);
            return Err(f.reason().into());
        }
        report::clean_exit();
        self.app.restart()
    }
}

pub struct Service(pub Option<Arc<Updates>>);

#[derive(Serialize)]
pub struct Settings {
    updates: bool,
    telemetry: bool,
    reports: bool,
    pending_reports: usize,
}

#[tauri::command]
pub fn get_update(svc: State<Service>) -> Option<View> {
    svc.0.as_ref()?.view.lock().unwrap().clone()
}

#[tauri::command]
pub fn install_update(svc: State<Service>) -> Result<(), String> {
    svc.0.as_ref().ok_or("updates are disabled")?.install()
}

#[tauri::command]
pub fn get_settings(svc: State<Service>, mon: State<Arc<Monitor>>) -> Settings {
    Settings {
        updates: svc.0.is_some(),
        telemetry: mon.store.telemetry(),
        reports: report::enabled(),
        pending_reports: report::pending(),
    }
}

#[tauri::command]
pub fn set_telemetry(svc: State<Service>, mon: State<Arc<Monitor>>, on: bool) {
    mon.store.set_telemetry(on);
    report::set_consent(on);
    if let (false, Some(u)) = (on, &svc.0) {
        // A check already in flight must not send the device id once the user said no.
        u.abort.send_replace(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_reasons_are_stable() {
        for f in [
            Failure::CheckFailed,
            Failure::ArtifactMissing,
            Failure::DownloadFailed,
            Failure::SignatureVerificationFailed,
            Failure::TufExpired,
            Failure::TufRollback,
            Failure::TufSignatureInvalid,
            Failure::TufTargetMismatch,
            Failure::TufMetadataInvalid,
            Failure::TufFetchFailed,
            Failure::InstallFailed,
        ] {
            assert_eq!(serde_json::to_value(f).unwrap(), f.reason());
        }
    }

    #[test]
    fn install_blockers() {
        let translocated = Path::new("/private/var/folders/x/AppTranslocation/ABC/d/Network Widget.app");
        assert_eq!(install_blocker(translocated), Some("app_translocated"));
        let dir = std::env::temp_dir().join(format!("netwidget-blocker-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Network Widget.app")).unwrap();
        assert_eq!(install_blocker(&dir.join("Network Widget.app")), None);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "probe file removed");
        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(io_reason(&std::io::Error::from_raw_os_error(30)), Some("read_only_volume"));
        assert_eq!(io_reason(&std::io::Error::from(std::io::ErrorKind::PermissionDenied)), Some("access_denied"));
        assert_eq!(io_reason(&std::io::Error::from(std::io::ErrorKind::NotFound)), None);
        assert!(!Failure::CheckFailed.reported() && !Failure::DownloadFailed.reported() && !Failure::TufFetchFailed.reported());
        assert!(Failure::SignatureVerificationFailed.reported() && Failure::TufTargetMismatch.reported());
    }

    #[test]
    fn platform_and_arch_match_updater_plugin() {
        assert_eq!(Some(PLATFORM), tauri_plugin_updater::target().as_deref().and_then(|t| t.split('-').next()));
        assert!(["aarch64", "amd64"].contains(&ARCH));
        assert!(ARCH.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    // The publish token is for faynosync-cli only. The source must never read it, and when it is
    // set for the build (the Makefile sources .env) the compiled binary must not contain it.
    #[test]
    fn token_not_compiled_in() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let needle = ["FAYNOSYNC", "_TOKEN"].concat();
        for entry in std::fs::read_dir(&src).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            let hits = text.matches(&needle).count();
            assert_eq!(hits, 0, "{} mentions the publish token", path.display());
        }
        if let Some(token) = std::env::var(&needle).ok().filter(|t| t.len() >= 8) {
            let bin = std::fs::read(std::env::current_exe().unwrap()).unwrap();
            assert!(!bin.windows(token.len()).any(|w| w == token.as_bytes()), "token found in the test binary");
        }
    }
}
