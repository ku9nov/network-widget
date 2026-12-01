// faynoSync configuration, URLs and the client-side staged rollout of the faynoSync JS SDK
// (faynosync-sdk-js 0.8.0, src/client.ts). The check itself goes through the Tauri updater.
use reqwest::Url;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::sync::watch;

const TIMEOUT: Duration = Duration::from_secs(30);
const USER_AGENT: &str = concat!("netwidget/", env!("CARGO_PKG_VERSION"));
// faynoSync private apps in strict download mode answer checks and downloads only with this header.
pub const DOWNLOAD_TOKEN_HEADER: &str = "X-Download-Token";

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub base: Url,
    pub edge: Option<Url>,
    pub owner: String,
    pub app: String,
    pub channel: String,
    pub tuf: bool,
    pub report_key: Option<String>,
    pub download_token: Option<String>,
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
        .map(|c| Config {
            report_key: option_env!("FAYNOSYNC_REPORT_KEY").filter(|k| !k.is_empty()).map(Into::into),
            download_token: option_env!("FAYNOSYNC_DOWNLOAD_TOKEN").filter(|k| !k.is_empty()).map(Into::into),
            ..c
        }))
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
            download_token: None,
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

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Rollout {
    pub percent: f64,
    pub seed: String,
    pub bucket: Option<u8>,
    pub eligible: bool,
}

pub struct Client {
    cfg: Config,
    http: reqwest::Client,
}

impl Client {
    pub fn new(cfg: Config) -> Self {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(token) = &cfg.download_token {
            let mut v = reqwest::header::HeaderValue::from_str(token).expect("download token header");
            v.set_sensitive(true);
            headers.insert(DOWNLOAD_TOKEN_HEADER, v);
        }
        let http = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .user_agent(USER_AGENT)
            .default_headers(headers)
            .build()
            .expect("http client");
        Self { cfg, http }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }
}

pub async fn cancellable<T>(abort: &mut watch::Receiver<bool>, fut: impl std::future::Future<Output = T>) -> Option<T> {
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

// Same test as the SDK: a non-numeric percent or a non-string seed means no rollout at all.
pub fn rollout(raw: &Value, device_id: Option<&str>) -> Option<Rollout> {
    let r = raw.get("rollout")?;
    Some(evaluate_rollout(r.get("percent")?.as_f64()?, r.get("seed")?.as_str()?, device_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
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
    fn rollout_from_check_response() {
        let raw = json!({"version": "1.0.1", "url": "https://d/app", "rollout": {"percent": 20, "seed": SEED}});
        assert!(rollout(&raw, Some("device-1")).unwrap().eligible);
        assert_eq!(rollout(&raw, Some("device-2")).unwrap().bucket, Some(22));
        assert!(!rollout(&raw, Some("device-2")).unwrap().eligible);
        assert!(!rollout(&raw, None).unwrap().eligible);
        assert!(rollout(&json!({"version": "1.0.1"}), Some("device-2")).is_none());
    }

    #[test]
    fn malformed_rollout_is_no_rollout() {
        for r in [json!({"seed": SEED}), json!({"percent": "20", "seed": SEED}), json!({"percent": 20}),
            json!({"percent": 20, "seed": 5}), json!(null), json!("x"), json!([1])] {
            assert!(rollout(&json!({"rollout": r}), Some("device-2")).is_none(), "{r}");
        }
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
    fn check_and_report_urls() {
        let c = cfg("https://api.example/v1", None);
        let u = check_url(&c.base, &c, &opts(None), "tauri");
        assert_eq!(u.path(), "/v1/checkVersion");
        assert_eq!(u.query(), Some("app_name=test&version=0.0.0.5&channel=nightly&platform=darwin&arch=arm64&owner=admin&updater=tauri"));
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

    #[tokio::test]
    async fn download_token_header_only_when_configured() {
        async fn first_request(token: Option<&str>) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let api = format!("http://{}", listener.local_addr().unwrap());
            let c = Config { download_token: token.map(Into::into), ..cfg(&api, None) };
            let req = tokio::spawn(async move { Client::new(c).http().get(&api).send().await });
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            sock.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n").await.unwrap();
            req.await.unwrap().unwrap();
            String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase()
        }
        let token = format!("fnd_{}", "a".repeat(64));
        assert!(first_request(Some(&token)).await.contains(&format!("x-download-token: {token}\r\n")));
        assert!(!first_request(None).await.contains("x-download-token"));
    }

    #[tokio::test]
    async fn abort_cancels_in_flight() {
        let (tx, mut rx) = watch::channel(false);
        let pending = cancellable(&mut rx, std::future::pending::<()>());
        tx.send_replace(true);
        assert!(pending.await.is_none());
        assert!(cancellable(&mut rx, async { 1 }).await.is_none());
    }
}
