use crate::fayno::{self, CheckOptions};
use crate::monitor::{now_ms, Monitor};
use crate::store::Event;
use crate::tuf;
use serde::Serialize;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, State};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_updater::UpdaterExt;
use tokio::sync::watch;

const FIRST_CHECK: Duration = Duration::from_secs(30);
const INTERVAL: Duration = Duration::from_secs(6 * 3600);
const PLATFORM: &str = if cfg!(target_os = "macos") { "darwin" } else { std::env::consts::OS };
// The updater plugin's {{arch}} (aarch64, x86_64), except that faynoSync only accepts
// alphanumeric arch names, so x86_64 is published and checked as amd64.
const ARCH: &str = if cfg!(target_arch = "x86_64") { "amd64" } else { std::env::consts::ARCH };

// Stable, machine-readable failure reasons; a follow-up turns them into faynoSync reports.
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
}

pub struct Updates {
    app: AppHandle,
    mon: Arc<Monitor>,
    client: fayno::Client,
    tuf_dir: PathBuf,
    view: Mutex<Option<View>>,
    pending: Mutex<Option<(tauri_plugin_updater::Update, Vec<u8>)>>,
    abort: watch::Sender<bool>,
}

impl Updates {
    pub fn new(app: AppHandle, mon: Arc<Monitor>, cfg: fayno::Config, data_dir: PathBuf) -> Self {
        let tuf_dir = data_dir.join("tuf").join(&cfg.owner).join(&cfg.app);
        Self {
            app,
            mon,
            client: fayno::Client::new(cfg),
            tuf_dir,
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
        let device = store.telemetry().then(|| store.device_id());
        let opts = CheckOptions { version: &version, platform: PLATFORM, arch: ARCH, device_id: device.as_deref() };
        self.abort.send_replace(false);
        let gate = self.client.check(&opts, &mut self.abort.subscribe()).await.map_err(|e| {
            if e.is_offline() {
                UpdateError::Offline(e.to_string())
            } else {
                UpdateError::failed(Failure::CheckFailed, e)
            }
        })?;
        eprintln!("update: checked {version} via {:?}, update available: {}", gate.source, gate.update_available);
        if !gate.update_available {
            return Ok(());
        }

        let Some(update) = self.native_check(&opts).await? else { return Ok(()) };
        self.announce(&update.version, gate.critical);
        let changelog = if gate.changelog.is_empty() { update.body.clone().unwrap_or_default() } else { gate.changelog.clone() };
        *self.view.lock().unwrap() =
            Some(View { version: update.version.clone(), changelog, critical: gate.critical, ..Default::default() });

        let mut last_emit = 0;
        let mut progress = |received: u64, total: Option<u64>| {
            if received - last_emit >= 256 * 1024 || Some(received) == total {
                last_emit = received;
                self.set_view(|v| (v.received, v.total) = (received, total));
            }
        };
        let bytes = if self.client.config().tuf {
            // Never falls back to a plain download: a TUF failure aborts the update.
            let url = gate
                .package_url("app.tar.gz")
                .ok_or_else(|| UpdateError::failed(Failure::ArtifactMissing, "no .app.tar.gz in the check response"))?;
            let cfg = self.client.config();
            let target = tuf::locate(url, &cfg.owner, &cfg.app).map_err(|e| UpdateError::failed(Failure::ArtifactMissing, e))?;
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
        Ok(())
    }

    // Edge first, then the API; no device id here, the gate above already counted this check.
    // The edge answers 200 {"status":"no_content"} where the API answers 204: the plugin cannot
    // parse it and moves on to the API, and if nothing parses the result is "no update".
    async fn native_check(&self, o: &CheckOptions<'_>) -> Result<Option<tauri_plugin_updater::Update>, UpdateError> {
        let cfg = self.client.config();
        let mut endpoints = Vec::new();
        if let Some(edge) = &cfg.edge {
            endpoints.push(fayno::edge_url(edge, cfg, o, "tauri"));
        }
        endpoints.push(fayno::check_url(&cfg.base, cfg, o, "tauri"));
        let updater = self
            .app
            .updater_builder()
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
            let (f, detail) = match plugin_error(e, Failure::InstallFailed) {
                UpdateError::Failed(f, d) => (f, d),
                UpdateError::Offline(d) => (Failure::InstallFailed, d),
            };
            self.fail(f, &detail);
            return Err(f.reason().into());
        }
        self.app.restart()
    }
}

pub struct Service(pub Option<Arc<Updates>>);

#[derive(Serialize)]
pub struct Settings {
    updates: bool,
    telemetry: bool,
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
    Settings { updates: svc.0.is_some(), telemetry: mon.store.telemetry() }
}

#[tauri::command]
pub fn set_telemetry(svc: State<Service>, mon: State<Arc<Monitor>>, on: bool) {
    mon.store.set_telemetry(on);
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
