// Port of the faynoSync JS SDK check (faynosync-sdk-js 0.8.0, src/client.ts): edge-first lookup,
// API fallback, telemetry beacon after an edge hit, and client-side staged rollout.
use reqwest::{StatusCode, Url};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fmt;
use std::time::Duration;
use tokio::sync::watch;

const TIMEOUT: Duration = Duration::from_secs(30);
const USER_AGENT: &str = concat!("netwidget/", env!("CARGO_PKG_VERSION"));

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub base: Url,
    pub edge: Option<Url>,
    pub owner: String,
    pub app: String,
    pub channel: String,
    pub tuf: bool,
    pub report_key: Option<String>,
}

impl Config {
    // None: FAYNOSYNC_URL was not set at build time, so the whole feature is off.
    pub fn from_build() -> Option<Result<Config, String>> {
        let base = option_env!("FAYNOSYNC_URL").filter(|s| !s.is_empty())?;
        Some(Self::parse(
            base,
            option_env!("FAYNOSYNC_EDGE_URL"),
            option_env!("FAYNOSYNC_ACCOUNT").unwrap_or(""),
            option_env!("FAYNOSYNC_APP_NAME").unwrap_or(""),
            option_env!("FAYNOSYNC_CHANNEL").unwrap_or(""),
            option_env!("FAYNOSYNC_TUF") == Some("true"),
            !cfg!(debug_assertions),
        )
        .map(|c| Config { report_key: option_env!("FAYNOSYNC_REPORT_KEY").filter(|k| !k.is_empty()).map(Into::into), ..c }))
    }

    pub fn parse(
        base: &str,
        edge: Option<&str>,
        owner: &str,
        app: &str,
        channel: &str,
        tuf: bool,
        https_only: bool,
    ) -> Result<Config, String> {
        if owner.is_empty() || app.is_empty() {
            return Err("FAYNOSYNC_ACCOUNT and FAYNOSYNC_APP_NAME are required with FAYNOSYNC_URL".into());
        }
        let edge = edge.filter(|s| !s.is_empty()).map(|e| parse_url("FAYNOSYNC_EDGE_URL", e, https_only)).transpose()?;
        Ok(Config {
            base: parse_url("FAYNOSYNC_URL", base, https_only)?,
            edge,
            owner: owner.into(),
            app: app.into(),
            channel: channel.into(),
            tuf,
            report_key: None,
        })
    }
}

pub fn parse_url(name: &str, raw: &str, https_only: bool) -> Result<Url, String> {
    let u = Url::parse(raw).map_err(|e| format!("{name}: {e}"))?;
    if !u.has_host() {
        return Err(format!("{name}: no host"));
    }
    match u.scheme() {
        "https" => Ok(u),
        "http" if !https_only => Ok(u),
        s => Err(format!("{name}: scheme {s} is not allowed{}", if https_only { " in release builds" } else { "" })),
    }
}

pub struct CheckOptions<'a> {
    pub version: &'a str,
    pub platform: &'a str,
    pub arch: &'a str,
    pub device_id: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Edge,
    Api,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Rollout {
    pub percent: f64,
    pub seed: String,
    pub bucket: Option<u8>,
    pub eligible: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UpdateResponse {
    pub update_available: bool,
    pub update_url: String,
    pub package_urls: Vec<(String, String)>,
    pub changelog: String,
    pub critical: bool,
    pub is_intermediate_required: bool,
    pub possible_rollback: bool,
    pub source: Source,
    pub rollout: Option<Rollout>,
}

impl UpdateResponse {
    pub fn package_url(&self, package: &str) -> Option<&str> {
        self.package_urls.iter().find(|(p, _)| p == package).map(|(_, u)| u.as_str())
    }
}

#[derive(Debug)]
pub enum EndpointError {
    Transport { url: String, err: reqwest::Error },
    Status { url: String, status: StatusCode },
    Json { url: String, err: String },
}

impl EndpointError {
    // Being offline is the normal state for this app; such errors are not failures.
    pub fn is_offline(&self) -> bool {
        matches!(self, Self::Transport { err, .. } if err.is_connect() || err.is_timeout() || err.is_request())
    }
}

impl fmt::Display for EndpointError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Transport { url, err } => write!(f, "{url}: {err}"),
            Self::Status { url, status } => write!(f, "{url}: HTTP {status}"),
            Self::Json { url, err } => write!(f, "{url}: invalid JSON: {err}"),
        }
    }
}

#[derive(Debug)]
pub enum CheckError {
    Aborted,
    Failed { edge: Option<EndpointError>, api: EndpointError },
}

impl CheckError {
    pub fn is_offline(&self) -> bool {
        match self {
            Self::Aborted => true,
            Self::Failed { api, .. } => api.is_offline(),
        }
    }
}

impl fmt::Display for CheckError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Aborted => write!(f, "aborted"),
            Self::Failed { edge: Some(e), api } => write!(f, "edge: {e}; api: {api}"),
            Self::Failed { edge: None, api } => write!(f, "api: {api}"),
        }
    }
}

pub struct Client {
    cfg: Config,
    http: reqwest::Client,
}

impl Client {
    pub fn new(cfg: Config) -> Self {
        let http = reqwest::Client::builder().timeout(TIMEOUT).user_agent(USER_AGENT).build().expect("http client");
        Self { cfg, http }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    // `abort` flipping to true cancels the request in flight; like the SDK's AbortSignal it also
    // suppresses the API fallback.
    pub async fn check(&self, o: &CheckOptions<'_>, abort: &mut watch::Receiver<bool>) -> Result<UpdateResponse, CheckError> {
        let mut edge_err = None;
        if let Some(edge) = &self.cfg.edge {
            let url = edge_url(edge, &self.cfg, o, "manual");
            match cancellable(abort, self.request(&url, o.device_id)).await {
                None => return Err(CheckError::Aborted),
                Some(Ok(raw)) => {
                    let resp = parse_response(&raw, o.device_id, Source::Edge);
                    if let Some(id) = o.device_id {
                        let beacon = beacon_url(&self.cfg, o, !resp.update_available);
                        if let Some(Err(e)) = cancellable(abort, self.beacon(beacon, id)).await {
                            eprintln!("faynosync: telemetry beacon: {e}");
                        }
                    }
                    return Ok(resp);
                }
                Some(Err(e)) => {
                    if *abort.borrow() {
                        return Err(CheckError::Aborted);
                    }
                    edge_err = Some(e);
                }
            }
        }
        let url = check_url(&self.cfg.base, &self.cfg, o, "manual");
        match cancellable(abort, self.request(&url, o.device_id)).await {
            None => Err(CheckError::Aborted),
            Some(Ok(raw)) => Ok(parse_response(&raw, o.device_id, Source::Api)),
            Some(Err(api)) => Err(CheckError::Failed { edge: edge_err, api }),
        }
    }

    async fn request(&self, url: &Url, device_id: Option<&str>) -> Result<Value, EndpointError> {
        let mut req = self.http.get(url.clone()).header("Accept", "application/json");
        if let Some(id) = device_id {
            req = req.header("X-Device-ID", id);
        }
        let res = req.send().await.map_err(|err| EndpointError::Transport { url: url.to_string(), err })?;
        if res.status() != StatusCode::OK {
            return Err(EndpointError::Status { url: url.to_string(), status: res.status() });
        }
        let body = res.bytes().await.map_err(|err| EndpointError::Transport { url: url.to_string(), err })?;
        serde_json::from_slice(&body).map_err(|e| EndpointError::Json { url: url.to_string(), err: e.to_string() })
    }

    // faynoSync answers 204; the SDK only accepts 200 and swallows the error, so any 2xx is fine here.
    async fn beacon(&self, url: Url, device_id: &str) -> Result<(), EndpointError> {
        let res = self
            .http
            .get(url.clone())
            .header("X-Device-ID", device_id)
            .send()
            .await
            .map_err(|err| EndpointError::Transport { url: url.to_string(), err })?;
        if !res.status().is_success() {
            return Err(EndpointError::Status { url: url.to_string(), status: res.status() });
        }
        Ok(())
    }
}

async fn cancellable<T>(abort: &mut watch::Receiver<bool>, fut: impl std::future::Future<Output = T>) -> Option<T> {
    if *abort.borrow() {
        return None;
    }
    tokio::select! {
        r = fut => Some(r),
        _ = abort.wait_for(|a| *a) => None,
    }
}

fn base_path(u: &Url) -> String {
    format!("{}{}", u.origin().ascii_serialization(), u.path()).trim_end_matches('/').to_string()
}

// encodeURIComponent
fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// Mirrors the server's CDN object key: empty dimensions are left out, and without a platform the
// server resolves no updater, so that segment is dropped as well.
pub fn edge_url(edge: &Url, cfg: &Config, o: &CheckOptions, updater: &str) -> Url {
    let dims = [cfg.channel.as_str(), o.platform, o.arch, if o.platform.is_empty() { "" } else { updater }];
    let file = format!("{}.json", o.version.replace('-', "."));
    let segments: Vec<String> = ["responses", cfg.owner.as_str(), cfg.app.as_str()]
        .into_iter()
        .chain(dims.into_iter().filter(|d| !d.is_empty()))
        .chain([file.as_str()])
        .map(encode_segment)
        .collect();
    Url::parse(&format!("{}/{}", base_path(edge), segments.join("/"))).expect("edge url")
}

fn join_path(base: &Url, segment: &str) -> Url {
    let mut u = base.clone();
    let path = match base.path() {
        "" | "/" => format!("/{segment}"),
        p => format!("{}/{segment}", p.trim_end_matches('/')),
    };
    u.set_path(&path);
    u.set_fragment(None);
    u
}

fn with_query(mut u: Url, pairs: &[(&str, &str)]) -> Url {
    u.set_query(None);
    u.query_pairs_mut().extend_pairs(pairs);
    u
}

pub fn check_url(base: &Url, cfg: &Config, o: &CheckOptions, updater: &str) -> Url {
    with_query(
        join_path(base, "checkVersion"),
        &[
            ("app_name", &cfg.app),
            ("version", o.version),
            ("channel", &cfg.channel),
            ("platform", o.platform),
            ("arch", o.arch),
            ("owner", &cfg.owner),
            ("updater", updater),
        ],
    )
}

pub fn report_url(cfg: &Config) -> Url {
    join_path(&cfg.base, "reports/ingest")
}

pub fn beacon_url(cfg: &Config, o: &CheckOptions, is_latest: bool) -> Url {
    with_query(
        join_path(&cfg.base, "telemetry/beacon"),
        &[
            ("app_name", &cfg.app),
            ("version", o.version),
            ("channel", &cfg.channel),
            ("platform", o.platform),
            ("arch", o.arch),
            ("owner", &cfg.owner),
            ("is_latest", if is_latest { "true" } else { "false" }),
        ],
    )
}

// sha256(deviceId + ":" + seed), first 8 bytes as a big-endian u64, modulo 100.
pub fn rollout_bucket(device_id: &str, seed: &str) -> u8 {
    let digest = Sha256::digest(format!("{device_id}:{seed}"));
    (u64::from_be_bytes(digest[..8].try_into().unwrap()) % 100) as u8
}

pub fn evaluate_rollout(percent: f64, seed: &str, device_id: Option<&str>) -> Rollout {
    match device_id.filter(|d| !d.is_empty()) {
        None => Rollout { percent, seed: seed.into(), bucket: None, eligible: false },
        Some(id) => {
            let bucket = rollout_bucket(id, seed);
            Rollout { percent, seed: seed.into(), bucket: Some(bucket), eligible: f64::from(bucket) < percent }
        }
    }
}

pub fn parse_response(raw: &Value, device_id: Option<&str>, source: Source) -> UpdateResponse {
    let str_field = |k: &str| raw.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let bool_field = |k: &str| raw.get(k).and_then(Value::as_bool).unwrap_or(false);
    let mut package_urls: Vec<(String, String)> = raw
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.strip_prefix("update_url_")?.to_string(), v.as_str()?.to_string())))
        .collect();
    package_urls.sort();

    let mut update_available = bool_field("update_available");
    let mut gated = false;
    // Same test as the SDK: a non-numeric percent or a non-string seed means no rollout at all.
    let rollout = raw.get("rollout").and_then(|r| {
        let percent = r.get("percent")?.as_f64()?;
        let seed = r.get("seed")?.as_str()?;
        Some(evaluate_rollout(percent, seed, device_id))
    });
    if let Some(r) = &rollout {
        if update_available && !r.eligible {
            update_available = false;
            gated = true;
        }
    }
    // An install outside the rollout also loses the URLs, so nothing can bypass the gate.
    UpdateResponse {
        update_available,
        update_url: if gated { String::new() } else { str_field("update_url") },
        package_urls: if gated { Vec::new() } else { package_urls },
        changelog: str_field("changelog"),
        critical: bool_field("critical"),
        is_intermediate_required: bool_field("is_intermediate_required"),
        possible_rollback: bool_field("possible_rollback"),
        source,
        rollout,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const SEED: &str = "badadc23b08e3943";

    fn cfg(base: &str, edge: Option<&str>) -> Config {
        Config::parse(base, edge, "admin", "test", "nightly", false, false).unwrap()
    }

    fn opts(device_id: Option<&str>) -> CheckOptions<'_> {
        CheckOptions { version: "0.0.0.5", platform: "darwin", arch: "arm64", device_id }
    }

    #[test]
    fn rollout_bucket_matches_sdk_vectors() {
        assert_eq!(rollout_bucket("device-1", SEED), 18);
        assert_eq!(rollout_bucket("device-2", SEED), 22);
        assert_eq!(rollout_bucket("device-abc", SEED), 5);
        assert_eq!(rollout_bucket("device-1", SEED), rollout_bucket("device-1", SEED));
        assert!((0..500).all(|i| rollout_bucket(&format!("device-{i}"), SEED) < 100));
    }

    #[test]
    fn evaluate_rollout_matches_sdk() {
        let r = |p, d| evaluate_rollout(p, SEED, d);
        assert_eq!(r(20.0, Some("device-1")), Rollout { percent: 20.0, seed: SEED.into(), bucket: Some(18), eligible: true });
        assert_eq!(r(20.0, Some("device-2")), Rollout { percent: 20.0, seed: SEED.into(), bucket: Some(22), eligible: false });
        assert!(r(50.0, Some("device-1")).eligible);
        assert_eq!(r(20.0, None), Rollout { percent: 20.0, seed: SEED.into(), bucket: None, eligible: false });
        assert_eq!(r(20.0, Some("")), Rollout { percent: 20.0, seed: SEED.into(), bucket: None, eligible: false });
    }

    #[test]
    fn rollout_gates_and_blanks_urls() {
        let raw = json!({"update_available": true, "update_url": "https://d/app", "update_url_dmg": "https://d/app.dmg",
            "rollout": {"percent": 20, "seed": SEED}});
        let inside = parse_response(&raw, Some("device-1"), Source::Api);
        assert!(inside.update_available);
        assert_eq!(inside.update_url, "https://d/app");
        let outside = parse_response(&raw, Some("device-2"), Source::Api);
        assert!(!outside.update_available);
        assert_eq!(outside.update_url, "");
        assert!(outside.package_urls.is_empty());
        assert_eq!(outside.rollout.unwrap().bucket, Some(22));
        let anonymous = parse_response(&raw, None, Source::Api);
        assert!(!anonymous.update_available);
        assert_eq!(anonymous.rollout.unwrap().bucket, None);
    }

    #[test]
    fn malformed_rollout_is_no_rollout() {
        for rollout in [json!({"seed": SEED}), json!({"percent": "20", "seed": SEED}), json!({"percent": 20}),
            json!({"percent": 20, "seed": 5}), json!(null), json!("x"), json!([1])] {
            let raw = json!({"update_available": true, "update_url": "https://d/app", "rollout": rollout});
            let r = parse_response(&raw, Some("device-2"), Source::Api);
            assert!(r.update_available, "{rollout}");
            assert!(r.rollout.is_none(), "{rollout}");
        }
        let raw = json!({"update_available": true, "update_url": "https://d/app"});
        assert!(parse_response(&raw, Some("device-2"), Source::Api).update_available);
    }

    #[test]
    fn decodes_package_urls_sorted() {
        let raw = json!({"update_available": true, "update_url_rpm": "r", "update_url_deb": "d", "update_url_app.tar.gz": "t",
            "update_url_x": 5, "changelog": "### Changelog", "critical": true, "is_intermediate_required": true, "possible_rollback": true});
        let r = parse_response(&raw, None, Source::Api);
        assert_eq!(r.package_urls, vec![("app.tar.gz".into(), "t".into()), ("deb".into(), "d".into()), ("rpm".into(), "r".into())]);
        assert_eq!(r.update_url, "");
        assert!(r.critical && r.is_intermediate_required && r.possible_rollback);
        assert_eq!(r.changelog, "### Changelog");
        let empty = parse_response(&json!({"status": "no_content"}), None, Source::Edge);
        assert!(!empty.update_available);
    }

    #[test]
    fn edge_paths_match_server_object_key() {
        let c = cfg("https://api.example", Some("https://cdn.example/"));
        let edge = c.edge.clone().unwrap();
        let path = |o: CheckOptions| edge_url(&edge, &c, &o, "manual").path().to_string();
        assert_eq!(path(opts(None)), "/responses/admin/test/nightly/darwin/arm64/manual/0.0.0.5.json");
        assert_eq!(path(CheckOptions { version: "2.0.0-4", ..opts(None) }), "/responses/admin/test/nightly/darwin/arm64/manual/2.0.0.4.json");
        assert_eq!(path(CheckOptions { arch: "", ..opts(None) }), "/responses/admin/test/nightly/darwin/manual/0.0.0.5.json");
        assert_eq!(path(CheckOptions { platform: "", ..opts(None) }), "/responses/admin/test/nightly/arm64/0.0.0.5.json");
        assert_eq!(path(CheckOptions { platform: "", arch: "", ..opts(None) }), "/responses/admin/test/nightly/0.0.0.5.json");
        let no_channel = Config { channel: String::new(), ..c.clone() };
        assert_eq!(edge_url(&edge, &no_channel, &opts(None), "tauri").path(), "/responses/admin/test/darwin/arm64/tauri/0.0.0.5.json");
        let prefixed = Url::parse("https://cdn.example/bucket/?x=1").unwrap();
        assert_eq!(edge_url(&prefixed, &c, &opts(None), "manual").as_str(),
            "https://cdn.example/bucket/responses/admin/test/nightly/darwin/arm64/manual/0.0.0.5.json");
        let spaced = Config { app: "my app".into(), ..c.clone() };
        assert_eq!(edge_url(&edge, &spaced, &opts(None), "manual").path(), "/responses/admin/my%20app/nightly/darwin/arm64/manual/0.0.0.5.json");
    }

    #[test]
    fn check_and_beacon_urls() {
        let c = cfg("https://api.example/v1", None);
        let u = check_url(&c.base, &c, &opts(None), "manual");
        assert_eq!(u.path(), "/v1/checkVersion");
        assert_eq!(u.query(), Some("app_name=test&version=0.0.0.5&channel=nightly&platform=darwin&arch=arm64&owner=admin&updater=manual"));
        let b = beacon_url(&c, &opts(None), false);
        assert_eq!(b.path(), "/v1/telemetry/beacon");
        assert_eq!(b.query(), Some("app_name=test&version=0.0.0.5&channel=nightly&platform=darwin&arch=arm64&owner=admin&is_latest=false"));
        let root = cfg("https://api.example/", None);
        assert_eq!(check_url(&root.base, &root, &opts(None), "tauri").path(), "/checkVersion");
        assert_eq!(report_url(&c).as_str(), "https://api.example/v1/reports/ingest");
        assert_eq!(report_url(&root).as_str(), "https://api.example/reports/ingest");
    }

    #[test]
    fn url_validation() {
        assert!(parse_url("X", "https://a.example", true).is_ok());
        assert!(parse_url("X", "http://localhost:9000", true).is_err());
        assert!(parse_url("X", "http://localhost:9000", false).is_ok());
        assert!(parse_url("X", "ftp://a.example", false).is_err());
        assert!(parse_url("X", "file:///path/to/api", false).is_err());
        assert!(parse_url("X", "not-a-url", false).is_err());
        assert!(Config::parse("https://a.example", Some("http://cdn"), "o", "a", "c", false, true).is_err());
        assert!(Config::parse("https://a.example", Some(""), "o", "a", "c", false, true).unwrap().edge.is_none());
        assert!(Config::parse("https://a.example", None, "", "a", "c", false, true).is_err());
        assert!(Config::parse("https://a.example", None, "o", "", "c", false, true).is_err());
    }

    type Reply = fn(&str) -> (u16, String);
    type Request = (String, Option<String>);

    #[derive(Clone, Default)]
    struct Seen(Arc<Mutex<Vec<Request>>>);

    impl Seen {
        fn paths(&self) -> Vec<String> {
            self.0.lock().unwrap().iter().map(|(p, _)| p.clone()).collect()
        }
    }

    // A one-route-per-call HTTP server: `reply` maps the request path to (status, body).
    async fn server(reply: Reply) -> (String, Seen) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Seen::default();
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let log = log.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let target = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let device = req
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("x-device-id: ").map(|_| l[13..].trim().to_string()));
                    log.0.lock().unwrap().push((target.clone(), device));
                    let (status, body) = reply(target.split('?').next().unwrap());
                    if status == 0 {
                        return;
                    }
                    let resp = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), seen)
    }

    fn never() -> watch::Receiver<bool> {
        let (tx, rx) = watch::channel(false);
        std::mem::forget(tx);
        rx
    }

    async fn run(api: &str, edge: Option<&str>, device: Option<&str>) -> Result<UpdateResponse, CheckError> {
        Client::new(cfg(api, edge)).check(&opts(device), &mut never()).await
    }

    fn ok(body: &str) -> (u16, String) {
        (200, body.into())
    }

    #[tokio::test]
    async fn api_only_sends_device_id_and_manual() {
        let (api, seen) = server(|_| ok(r#"{"update_available":true,"update_url":"https://d/app"}"#)).await;
        let r = run(&api, None, Some("device-1")).await.unwrap();
        assert!(r.update_available);
        assert_eq!(r.source, Source::Api);
        let calls = seen.0.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].0.starts_with("/checkVersion?") && calls[0].0.ends_with("&updater=manual"));
        assert_eq!(calls[0].1.as_deref(), Some("device-1"));
    }

    #[tokio::test]
    async fn no_device_id_header_without_device() {
        let (api, seen) = server(|_| ok(r#"{"update_available":false}"#)).await;
        run(&api, None, None).await.unwrap();
        assert_eq!(seen.0.lock().unwrap()[0].1, None);
    }

    #[tokio::test]
    async fn edge_hit_skips_api_and_sends_beacon() {
        let (api, api_seen) = server(|p| if p == "/telemetry/beacon" { (204, String::new()) } else { (500, String::new()) }).await;
        let (edge, edge_seen) = server(|_| ok(r#"{"update_available":true}"#)).await;
        let r = run(&api, Some(&edge), Some("device-1")).await.unwrap();
        assert_eq!(r.source, Source::Edge);
        assert_eq!(edge_seen.paths(), vec!["/responses/admin/test/nightly/darwin/arm64/manual/0.0.0.5.json"]);
        let calls = api_seen.0.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].0.starts_with("/telemetry/beacon?") && calls[0].0.ends_with("&is_latest=false"));
        assert_eq!(calls[0].1.as_deref(), Some("device-1"));
    }

    #[tokio::test]
    async fn beacon_is_latest_when_no_update() {
        let (api, api_seen) = server(|_| (204, String::new())).await;
        let (edge, _) = server(|_| ok(r#"{"update_available":false}"#)).await;
        run(&api, Some(&edge), Some("device-1")).await.unwrap();
        assert!(api_seen.paths()[0].ends_with("&is_latest=true"));
    }

    #[tokio::test]
    async fn no_beacon_without_device_id() {
        let (api, api_seen) = server(|_| (204, String::new())).await;
        let (edge, _) = server(|_| ok(r#"{"update_available":false}"#)).await;
        assert_eq!(run(&api, Some(&edge), None).await.unwrap().source, Source::Edge);
        assert!(api_seen.paths().is_empty());
    }

    #[tokio::test]
    async fn beacon_failure_is_ignored() {
        let (api, _) = server(|_| (500, "telemetry failed".into())).await;
        let (edge, _) = server(|_| ok(r#"{"update_available":true,"update_url":"https://d/app"}"#)).await;
        let r = run(&api, Some(&edge), Some("device-1")).await.unwrap();
        assert_eq!((r.source, r.update_url.as_str()), (Source::Edge, "https://d/app"));
    }

    #[tokio::test]
    async fn fallback_matrix() {
        let (api, _) = server(|_| ok(r#"{"update_available":true}"#)).await;
        let edges: [Reply; 4] = [
            |_| (404, String::new()),
            |_| (500, String::new()),
            |_| ok("{"),
            |_| (204, String::new()),
        ];
        for reply in edges {
            let (edge, _) = server(reply).await;
            assert_eq!(run(&api, Some(&edge), None).await.unwrap().source, Source::Api);
        }
        let (edge, _) = server(|_| (0, String::new())).await;
        assert_eq!(run(&api, Some(&edge), None).await.unwrap().source, Source::Api, "connection dropped");
        assert_eq!(run(&api, Some("http://127.0.0.1:9"), None).await.unwrap().source, Source::Api, "connection refused");
    }

    #[tokio::test]
    async fn both_fail() {
        let (api, _) = server(|_| (500, String::new())).await;
        let (edge, _) = server(|_| (404, String::new())).await;
        match run(&api, Some(&edge), None).await {
            Err(CheckError::Failed { edge: Some(EndpointError::Status { .. }), api: EndpointError::Status { .. } }) => {}
            other => panic!("{other:?}"),
        }
        let err = run("http://127.0.0.1:9", None, None).await.unwrap_err();
        assert!(err.is_offline());
    }

    #[tokio::test]
    async fn abort_means_no_fallback() {
        let (api, api_seen) = server(|_| ok(r#"{"update_available":false}"#)).await;
        let (edge, _) = server(|_| (404, String::new())).await;
        let (tx, mut rx) = watch::channel(true);
        let r = Client::new(cfg(&api, Some(&edge))).check(&opts(None), &mut rx).await;
        assert!(matches!(r, Err(CheckError::Aborted)));
        assert!(api_seen.paths().is_empty());
        drop(tx);
    }

    #[tokio::test]
    async fn abort_in_flight_cancels_edge_request() {
        let (api, api_seen) = server(|_| ok(r#"{"update_available":false}"#)).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let edge = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _held = listener.accept().await;
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        let (tx, mut rx) = watch::channel(false);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            tx.send(true).unwrap();
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        let r = Client::new(cfg(&api, Some(&edge))).check(&opts(None), &mut rx).await;
        assert!(matches!(r, Err(CheckError::Aborted)));
        assert!(api_seen.paths().is_empty());
    }
}
