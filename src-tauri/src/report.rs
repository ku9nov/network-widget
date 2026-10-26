// faynoSync failure reports (POST /reports/ingest), ported from faynosync-sdk-js reportEvent.
// Every source writes to a queue directory first, so the panic hook needs neither SQLite nor the network.
use crate::fayno::{self, Config};
use crate::monitor::{now_ms, Monitor};
use crate::store::{self, Event};
use crate::update::{ARCH, PLATFORM};
use base64::Engine;
use flate2::write::GzEncoder;
use flate2::Compression;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const QUEUE_CAP: usize = 50;
const MAX_AGE_MS: i64 = 7 * 24 * 3600 * 1000;
// The server accepts one report per device and group per hour.
const DEDUP_MS: i64 = 3600 * 1000;
const FLUSH_EVERY: Duration = Duration::from_secs(600);
const TIMEOUT: Duration = Duration::from_secs(30);
const FATAL_TIMEOUT: Duration = Duration::from_secs(3);
const BACKTRACE_MAX: usize = 32 * 1024;
const RETRY_MAX_MS: i64 = 6 * 3600 * 1000;

static REPORTER: OnceLock<Reporter> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Crash,
    StartupFailure,
    UpdateFailure,
    InstallFailure,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Crash => "crash",
            Self::StartupFailure => "startup_failure",
            Self::UpdateFailure => "update_failure",
            Self::InstallFailure => "install_failure",
        }
    }

    #[cfg(debug_assertions)]
    pub fn parse(s: &str) -> Option<Self> {
        [Self::Crash, Self::StartupFailure, Self::UpdateFailure, Self::InstallFailure].into_iter().find(|k| k.as_str() == s)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Item {
    #[serde(rename = "type")]
    kind: Kind,
    reason: String,
    version: String,
    pid: u32,
    created: i64,
    #[serde(default)]
    attempts: u32,
    #[serde(default)]
    next_try: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    details: Option<Value>,
}

impl Item {
    fn group(&self) -> String {
        format!("{}|{}|{}", self.version, self.kind.as_str(), self.reason)
    }
}

#[derive(Serialize, Deserialize)]
struct Marker {
    pid: u32,
    version: String,
    started: i64,
    #[serde(default)]
    panicked: bool,
}

struct Queue {
    dir: PathBuf,
    sent: PathBuf,
}

impl Queue {
    fn new(root: &Path) -> Self {
        Self { dir: root.join("queue"), sent: root.join("sent.json") }
    }

    fn push(&self, item: &Item, seq: u64) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let name = format!("{:013}-{}-{seq}.json", item.created, item.pid);
        let tmp = self.dir.join(format!(".{name}"));
        std::fs::write(&tmp, serde_json::to_vec(item)?)?;
        std::fs::rename(tmp, self.dir.join(name))
    }

    fn rewrite(&self, path: &Path, item: &Item) {
        if let Err(e) = serde_json::to_vec(item).map_err(std::io::Error::from).and_then(|b| std::fs::write(path, b)) {
            eprintln!("report: queue write {}: {e}", path.display());
        }
    }

    // Oldest first. Unreadable entries are dropped.
    fn load(&self) -> Vec<(PathBuf, Item)> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else { return vec![] };
        let mut out = Vec::new();
        for path in rd.filter_map(|e| e.ok().map(|e| e.path())) {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with('.') || !name.ends_with(".json") {
                continue;
            }
            match std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Item>(&b).ok()) {
                Some(item) => out.push((path, item)),
                None => {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        out.sort_by_key(|(_, i)| i.created);
        out
    }

    fn prune(&self, now: i64) -> Vec<(PathBuf, Item)> {
        let mut items = self.load();
        let excess = items.len().saturating_sub(QUEUE_CAP);
        let mut kept = Vec::with_capacity(items.len());
        for (n, (path, item)) in items.drain(..).enumerate() {
            if n < excess || now - item.created > MAX_AGE_MS {
                let _ = std::fs::remove_file(&path);
            } else {
                kept.push((path, item));
            }
        }
        kept
    }

    fn count(&self) -> usize {
        self.load().len()
    }

    fn clear(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
        let _ = std::fs::remove_file(&self.sent);
    }

    fn sent(&self, now: i64) -> HashMap<String, i64> {
        let mut m: HashMap<String, i64> =
            std::fs::read(&self.sent).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        m.retain(|_, t| now - *t < DEDUP_MS);
        m
    }

    fn save_sent(&self, m: &HashMap<String, i64>) {
        if let Err(e) = serde_json::to_vec(m).map_err(std::io::Error::from).and_then(|b| std::fs::write(&self.sent, b)) {
            eprintln!("report: {}: {e}", self.sent.display());
        }
    }
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Accepted,
    // 400, 401, 403, 413 and anything else the server will never accept.
    Rejected(String),
    // 429: the server already has this group from this device.
    Throttled,
    Retry(String),
    Offline(String),
}

fn outcome(r: Result<StatusCode, reqwest::Error>) -> Outcome {
    match r {
        Ok(StatusCode::ACCEPTED) => Outcome::Accepted,
        Ok(StatusCode::TOO_MANY_REQUESTS) => Outcome::Throttled,
        Ok(s) if s.is_server_error() => Outcome::Retry(format!("HTTP {s}")),
        Ok(s) => Outcome::Rejected(format!("HTTP {s}")),
        Err(e) if e.is_connect() || e.is_timeout() || e.is_request() => Outcome::Offline(e.to_string()),
        Err(e) => Outcome::Retry(e.to_string()),
    }
}

fn backoff(attempts: u32) -> i64 {
    (60_000i64 << attempts.min(16)).min(RETRY_MAX_MS)
}

pub struct Reporter {
    cfg: Config,
    key: String,
    url: reqwest::Url,
    http: reqwest::Client,
    root: PathBuf,
    queue: Queue,
    home: String,
    version: String,
    os: String,
    started: Instant,
    consent: AtomicBool,
    // A fatal startup failure was reported; the panic Tauri raises right after is not a crash.
    exiting: AtomicBool,
    marker_panicked: String,
    seq: AtomicU64,
    device: OnceLock<String>,
    mon: OnceLock<Arc<Monitor>>,
    wake: Notify,
}

impl Reporter {
    fn new(cfg: Config, key: String, root: PathBuf, version: &str) -> Self {
        let marker = Marker { pid: std::process::id(), version: version.into(), started: now_ms(), panicked: true };
        Self {
            url: fayno::report_url(&cfg),
            http: reqwest::Client::builder()
                .timeout(TIMEOUT)
                .user_agent(concat!("netwidget/", env!("CARGO_PKG_VERSION")))
                .build()
                .unwrap_or_default(),
            cfg,
            key,
            queue: Queue::new(&root),
            consent: AtomicBool::new(!root.join("off").exists()),
            root,
            home: std::env::var("HOME").unwrap_or_default(),
            version: version.into(),
            os: sysctl("kern.osproductversion").unwrap_or_default(),
            started: Instant::now(),
            exiting: AtomicBool::new(false),
            marker_panicked: serde_json::to_string(&marker).unwrap_or_default(),
            seq: AtomicU64::new(0),
            device: OnceLock::new(),
            mon: OnceLock::new(),
            wake: Notify::new(),
        }
    }

    fn marker_path(&self) -> PathBuf {
        self.root.join("running.json")
    }

    fn consent(&self) -> bool {
        self.consent.load(Ordering::Relaxed)
    }

    fn context(&self, version: &str, uptime: bool) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("app_version".into(), version.into());
        m.insert("os".into(), format!("macOS {}", self.os).into());
        m.insert("arch".into(), ARCH.into());
        if uptime {
            m.insert("uptime_s".into(), self.started.elapsed().as_secs().into());
        }
        m
    }

    fn enqueue(&self, kind: Kind, reason: &str, extra: Option<Value>, pid: u32, version: &str) {
        if !self.consent() {
            return;
        }
        let mut details = self.context(version, pid == std::process::id());
        if let Some(Value::Object(o)) = extra {
            details.extend(o);
        }
        let item = Item {
            kind,
            reason: sanitize_reason(reason),
            version: version.into(),
            pid,
            created: now_ms(),
            attempts: 0,
            next_try: 0,
            details: Some(Value::Object(details)),
        };
        if let Err(e) = self.queue.push(&item, self.seq.fetch_add(1, Ordering::Relaxed)) {
            eprintln!("report: queue {}: {e}", self.queue.dir.display());
            return;
        }
        self.queue.prune(item.created);
        if !from_previous_run(&item) {
            self.log(format!("Report queued: {} ({})", kind.as_str(), item.reason));
        }
        self.wake.notify_one();
    }

    fn on_panic(&self, info: &std::panic::PanicHookInfo) {
        if !self.consent() || self.exiting.load(Ordering::Relaxed) {
            return;
        }
        let (reason, location) = match info.location() {
            Some(l) => (panic_reason(l.file(), l.line()), format!("{}:{}:{}", l.file(), l.line(), l.column())),
            None => ("panic.unknown".into(), String::new()),
        };
        let payload = info.payload();
        let message = payload.downcast_ref::<&str>().copied().or(payload.downcast_ref::<String>().map(String::as_str)).unwrap_or("");
        let mut backtrace = std::backtrace::Backtrace::force_capture().to_string();
        if backtrace.len() > BACKTRACE_MAX {
            let mut end = BACKTRACE_MAX;
            while !backtrace.is_char_boundary(end) {
                end -= 1;
            }
            backtrace.truncate(end);
        }
        let mut details = self.context(&self.version, true);
        details.insert("message".into(), message.into());
        details.insert("location".into(), location.into());
        details.insert("thread".into(), std::thread::current().name().unwrap_or("unnamed").into());
        details.insert("backtrace".into(), backtrace.into());
        let item = Item {
            kind: Kind::Crash,
            reason,
            version: self.version.clone(),
            pid: std::process::id(),
            created: now_ms(),
            attempts: 0,
            next_try: 0,
            details: Some(Value::Object(details)),
        };
        let _ = self.queue.push(&item, self.seq.fetch_add(1, Ordering::Relaxed));
        let _ = std::fs::write(self.marker_path(), &self.marker_panicked);
        // A panicking tokio task leaves the process running; let the flusher pick this up now.
        self.wake.notify_one();
    }

    // The previous run left its marker behind: it never reached a clean exit.
    fn check_previous_run(&self) {
        let path = self.marker_path();
        let Some(prev) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Marker>(&b).ok()) else { return };
        let boot = sysctl("kern.boottime").as_deref().and_then(parse_boottime);
        if unclean_exit(&prev, boot) {
            self.enqueue(Kind::Crash, "unclean_exit", None, prev.pid, &prev.version);
        }
    }

    fn write_marker(&self) {
        let m = Marker { pid: std::process::id(), version: self.version.clone(), started: now_ms(), panicked: false };
        let res = std::fs::create_dir_all(&self.root).and_then(|_| std::fs::write(self.marker_path(), serde_json::to_vec(&m)?));
        if let Err(e) = res {
            eprintln!("report: marker: {e}");
        }
    }

    fn log(&self, message: String) {
        if let Some(mon) = self.mon.get() {
            mon.log(&Event { ts: now_ms(), level: "info".into(), kind: "report".into(), message });
        }
    }

    fn device(&self) -> &str {
        self.device.get_or_init(|| store::device_id(self.root.parent().unwrap_or(&self.root), None))
    }

    fn network_names(&self) -> Vec<String> {
        let Some(mon) = self.mon.get() else { return vec![] };
        let mut out = Vec::new();
        for blob in mon.store.network_blobs() {
            if let Ok(v) = serde_json::from_str::<Value>(&blob) {
                collect_names(&v, &mut out);
            }
        }
        out
    }

    async fn send(&self, item: &Item, names: &[String]) -> Outcome {
        let mut details = item.details.clone();
        if let Some(d) = details.as_mut() {
            sanitize(d, &self.home, names);
        }
        let body = match ingest_body(&self.cfg, item, details.as_ref()) {
            Ok(b) => b,
            Err(e) => return Outcome::Rejected(e),
        };
        let r = self
            .http
            .post(self.url.clone())
            .bearer_auth(&self.key)
            .header("X-Device-ID", self.device())
            .header(reqwest::header::ACCEPT, "application/json")
            .json(&body)
            .send()
            .await
            .map(|r| r.status());
        outcome(r)
    }

    async fn flush(&self) {
        if !self.consent() {
            return;
        }
        let now = now_ms();
        let items = self.queue.prune(now);
        if items.is_empty() {
            return;
        }
        let names = self.network_names();
        let mut sent = self.queue.sent(now);
        for (path, mut item) in items {
            if item.next_try > now {
                continue;
            }
            let group = item.group();
            if sent.contains_key(&group) {
                eprintln!("report: dropped {group}, already sent within the hour");
                let _ = std::fs::remove_file(&path);
                continue;
            }
            match self.send(&item, &names).await {
                Outcome::Accepted => {
                    let _ = std::fs::remove_file(&path);
                    sent.insert(group, now);
                    self.log(if from_previous_run(&item) {
                        "Network Widget quit unexpectedly; a report was sent".into()
                    } else {
                        format!("Report sent: {} ({})", item.kind.as_str(), item.reason)
                    });
                }
                Outcome::Throttled => {
                    let _ = std::fs::remove_file(&path);
                    sent.insert(group.clone(), now);
                    eprintln!("report: dropped {group}: rate limited");
                }
                Outcome::Rejected(why) => {
                    let _ = std::fs::remove_file(&path);
                    eprintln!("report: dropped {group}: {why}");
                }
                Outcome::Retry(why) => {
                    item.attempts += 1;
                    item.next_try = now + backoff(item.attempts);
                    self.queue.rewrite(&path, &item);
                    eprintln!("report: {group} not delivered, retry #{}: {why}", item.attempts);
                }
                Outcome::Offline(why) => {
                    eprintln!("report: offline, keeping the queue: {why}");
                    break;
                }
            }
        }
        self.queue.save_sent(&sent);
    }
}

fn from_previous_run(item: &Item) -> bool {
    item.kind == Kind::Crash && item.pid != std::process::id()
}

// SDK validateReportOptions; event.type is valid by construction.
fn ingest_body(cfg: &Config, item: &Item, details: Option<&Value>) -> Result<Value, String> {
    for (name, v) in [
        ("app name", cfg.app.as_str()),
        ("version", &item.version),
        ("channel", &cfg.channel),
        ("platform", PLATFORM),
        ("arch", ARCH),
    ] {
        if v.is_empty() {
            return Err(format!("missing {name}"));
        }
    }
    if !valid_reason(&item.reason) {
        return Err(format!("invalid reason {:?}", item.reason));
    }
    let mut body = json!({
        "application": { "name": cfg.app, "version": item.version, "channel": cfg.channel },
        "system": { "platform": PLATFORM, "arch": ARCH },
        "event": { "type": item.kind.as_str(), "reason": item.reason },
    });
    if let Some(d) = details {
        body["details"] = json!({ "encoding": "gzip+base64", "content_type": "application/json", "payload": encode_details(d) });
    }
    Ok(body)
}

fn encode_details(d: &Value) -> String {
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    let _ = gz.write_all(&serde_json::to_vec(d).unwrap_or_default());
    base64::engine::general_purpose::STANDARD.encode(gz.finish().unwrap_or_default())
}

pub fn valid_reason(s: &str) -> bool {
    (1..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub fn sanitize_reason(raw: &str) -> String {
    let s: String =
        raw.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).take(128).collect();
    if s.is_empty() {
        "unknown".into()
    } else {
        s
    }
}

// panic.<module>.<line>; a dependency's file is prefixed with its crate, std's with core/std/alloc.
fn panic_reason(file: &str, line: u32) -> String {
    let parts: Vec<&str> = file.split(['/', '\\']).collect();
    let stem = parts.last().and_then(|f| f.strip_suffix(".rs")).unwrap_or("unknown");
    let krate = parts.iter().rposition(|p| *p == "src").filter(|&i| i > 0).map(|i| {
        let dir = parts[i - 1];
        match dir.rsplit_once('-') {
            Some((name, ver)) if ver.starts_with(|c: char| c.is_ascii_digit()) => name,
            _ => dir,
        }
    });
    sanitize_reason(&match krate {
        Some(k) => format!("panic.{k}.{stem}.{line}"),
        None => format!("panic.{stem}.{line}"),
    })
}

fn unclean_exit(prev: &Marker, boot_ms: Option<i64>) -> bool {
    // Booted after the marker was written: power loss or a forced restart, not this app.
    !prev.panicked && boot_ms.is_some_and(|boot| boot < prev.started)
}

// "{ sec = 1761380000, usec = 123456 } Sat Oct 25 ..."
fn parse_boottime(s: &str) -> Option<i64> {
    let sec = s.split("sec = ").nth(1)?.split(',').next()?.trim().parse::<i64>().ok()?;
    Some(sec * 1000)
}

fn sysctl(name: &str) -> Option<String> {
    let out = std::process::Command::new("/usr/sbin/sysctl").args(["-n", name]).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn collect_names(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(o) => {
            for (k, x) in o {
                match x {
                    Value::String(s) if ["holder", "ix", "name", "prefix"].contains(&k.as_str()) => out.push(s.clone()),
                    _ => collect_names(x, out),
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|x| collect_names(x, out)),
        _ => {}
    }
}

// Runs on every details object before it leaves the Mac. `names` are the ISP, AS and IX names this
// app has looked up; addresses, hostnames and AS numbers are recognised by shape.
pub fn sanitize(v: &mut Value, home: &str, names: &[String]) {
    match v {
        Value::String(s) => *s = scrub(s, home, names),
        Value::Array(a) => a.iter_mut().for_each(|x| sanitize(x, home, names)),
        Value::Object(o) => o.values_mut().for_each(|x| sanitize(x, home, names)),
        _ => {}
    }
}

fn scrub(s: &str, home: &str, names: &[String]) -> String {
    let mut s = s.to_string();
    if home.len() > 1 {
        s = s.replace(home.trim_end_matches('/'), "~");
    }
    let mut names: Vec<&String> = names.iter().filter(|n| n.len() >= 3).collect();
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    for n in names {
        s = s.replace(n.as_str(), "<redacted>");
    }
    let s = replace_runs(&s, |c| c.is_ascii_digit() || c == '.', |run| {
        let core = run.trim_matches('.');
        core.parse::<Ipv4Addr>().is_ok().then(|| run.replacen(core, "<ip>", 1))
    });
    replace_runs(&s, |c| c.is_ascii_alphanumeric() || "._-:%[]".contains(c), |tok| {
        let core = tok.trim_matches(|c| ".:[]".contains(c));
        let core = core.split(']').next().unwrap_or(core);
        let host = core.rsplit_once(':').filter(|(_, p)| p.bytes().all(|b| b.is_ascii_digit())).map_or(core, |(h, _)| h);
        if is_ipv6(core) {
            Some(tok.replacen(core, "<ip>", 1))
        } else if is_asn(core) {
            Some(tok.replacen(core, "<asn>", 1))
        } else if is_host(host) {
            Some(tok.replacen(host, "<host>", 1))
        } else {
            None
        }
    })
}

fn replace_runs(s: &str, in_run: impl Fn(char) -> bool, f: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(s.len());
    let mut start = None;
    for (i, c) in s.char_indices().chain([(s.len(), ' ')]) {
        match (start, i < s.len() && in_run(c)) {
            (None, true) => start = Some(i),
            (Some(st), false) => {
                let run = &s[st..i];
                out.push_str(&f(run).unwrap_or_else(|| run.to_string()));
                start = None;
            }
            _ => {}
        }
        if i < s.len() && start.is_none() {
            out.push(c);
        }
    }
    out
}

fn is_ipv6(s: &str) -> bool {
    let addr = s.split('%').next().unwrap_or(s);
    addr.contains(':') && addr.parse::<IpAddr>().is_ok()
}

fn is_asn(s: &str) -> bool {
    s.len() > 2 && s[..2].eq_ignore_ascii_case("as") && s[2..].bytes().all(|b| b.is_ascii_digit())
}

const FILE_EXTENSIONS: [&str; 24] = [
    "rs", "json", "db", "app", "gz", "tar", "dmg", "toml", "js", "ts", "html", "css", "plist", "sqlite", "dylib", "so",
    "sig", "md", "txt", "log", "png", "wal", "shm", "lock",
];

fn is_host(s: &str) -> bool {
    let labels: Vec<&str> = s.split('.').collect();
    let Some(tld) = labels.last() else { return false };
    labels.len() >= 2
        && labels.iter().all(|l| {
            (1..=63).contains(&l.len())
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !l.starts_with('-')
                && !l.ends_with('-')
        })
        && tld.len() >= 2
        && tld.bytes().all(|b| b.is_ascii_alphabetic())
        && !FILE_EXTENSIONS.contains(&tld.to_ascii_lowercase().as_str())
}

pub fn init(data_dir: &Path, version: &str, cfg: Option<&Config>) {
    let Some(cfg) = cfg else { return };
    let Some(key) = cfg.report_key.clone() else { return };
    if cfg.channel.is_empty() {
        eprintln!("report: disabled, faynoSync requires a channel (FAYNOSYNC_CHANNEL)");
        return;
    }
    let r = Reporter::new(cfg.clone(), key, data_dir.join("reports"), version);
    r.check_previous_run();
    r.write_marker();
    if REPORTER.set(r).is_err() {
        return;
    }
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(r) = REPORTER.get() {
            r.on_panic(info);
        }
        prev(info);
    }));
}

pub fn enabled() -> bool {
    REPORTER.get().is_some()
}

pub fn record(kind: Kind, reason: &str, details: Option<Value>) {
    if let Some(r) = REPORTER.get() {
        r.enqueue(kind, reason, details, std::process::id(), &r.version);
    }
}

pub fn pending() -> usize {
    REPORTER.get().filter(|r| r.consent()).map_or(0, |r| r.queue.count())
}

// SQLite holds the setting; the file mirrors it for the panic hook and for failures before SQLite opens.
pub fn set_consent(on: bool) {
    let Some(r) = REPORTER.get() else { return };
    r.consent.store(on, Ordering::Relaxed);
    let off = r.root.join("off");
    let res = if on {
        std::fs::remove_file(&off).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) })
    } else {
        r.queue.clear();
        std::fs::create_dir_all(&r.root).and_then(|_| std::fs::write(&off, b""))
    };
    if let Err(e) = res {
        eprintln!("report: consent file: {e}");
    }
}

pub fn clean_exit() {
    if let Some(r) = REPORTER.get() {
        let _ = std::fs::remove_file(r.marker_path());
    }
}

// The app cannot start: report synchronously, briefly, then let the caller fail as before.
pub fn fatal(reason: &str, err: &dyn std::fmt::Display) {
    let Some(r) = REPORTER.get() else { return };
    r.enqueue(Kind::StartupFailure, reason, Some(json!({ "error": err.to_string() })), std::process::id(), &r.version);
    r.exiting.store(true, Ordering::Relaxed);
    tauri::async_runtime::block_on(async {
        let _ = tokio::time::timeout(FATAL_TIMEOUT, r.flush()).await;
    });
    clean_exit();
}

pub fn attach(mon: Arc<Monitor>, device: String) {
    let Some(r) = REPORTER.get() else { return };
    let _ = r.device.set(device);
    let _ = r.mon.set(mon.clone());
    tauri::async_runtime::spawn(async move {
        loop {
            r.flush().await;
            tokio::select! {
                _ = tokio::time::sleep(FLUSH_EVERY) => {}
                _ = mon.back_online.notified() => {}
                _ = r.wake.notified() => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;

    fn cfg(base: &str) -> Config {
        Config { report_key: Some(KEY.into()), ..Config::parse(base, None, "admin", "test", "nightly", false, false).unwrap() }
    }

    const KEY: &str = "rpk_87077831a3c0c3f5a3cca1b1a5441e36033550708e92b832166d8550ba847315";

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("netwidget-report-{name}-{}-{}", std::process::id(), rand::random::<u32>()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn item(created: i64, reason: &str) -> Item {
        Item {
            kind: Kind::Crash,
            reason: reason.into(),
            version: "0.1.0".into(),
            pid: std::process::id(),
            created,
            attempts: 0,
            next_try: 0,
            details: None,
        }
    }

    fn decode(payload: &str) -> Value {
        let gz = base64::engine::general_purpose::STANDARD.decode(payload).unwrap();
        let mut s = String::new();
        GzDecoder::new(&gz[..]).read_to_string(&mut s).unwrap();
        serde_json::from_str(&s).unwrap()
    }

    #[test]
    fn reasons_match_server_regex() {
        assert!(valid_reason("segfault.signal-11"));
        assert!(valid_reason(&"a".repeat(128)));
        assert!(!valid_reason(""));
        assert!(!valid_reason("bad reason!"));
        assert!(!valid_reason(&"a".repeat(129)));
        assert_eq!(sanitize_reason("bad reason!/x"), "bad_reason__x");
        assert_eq!(sanitize_reason(""), "unknown");
        assert_eq!(sanitize_reason(&"é".repeat(200)).len(), 128);
        for r in [sanitize_reason("ж"), sanitize_reason(&"x y".repeat(100))] {
            assert!(valid_reason(&r), "{r}");
        }
        assert_eq!(panic_reason("src/monitor.rs", 704), "panic.monitor.704");
        assert_eq!(panic_reason("/Users/x/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/tokio-1.47.1/src/runtime/task/harness.rs", 9), "panic.tokio.harness.9");
        assert_eq!(panic_reason("/rustc/abc/library/core/src/option.rs", 2), "panic.core.option.2");
        for k in [Kind::Crash, Kind::StartupFailure, Kind::UpdateFailure, Kind::InstallFailure] {
            assert_eq!(serde_json::to_value(k).unwrap(), k.as_str());
            assert_eq!(Kind::parse(k.as_str()), Some(k));
        }
        assert_eq!(Kind::parse("rollback_failure"), None);
    }

    #[test]
    fn request_body_matches_ingest_docs() {
        let c = cfg("https://api.example");
        let mut i = item(1, "segfault.signal-11");
        i.version = "0.0.0.5".into();
        assert_eq!(
            ingest_body(&c, &i, None).unwrap(),
            json!({
                "application": { "name": "test", "version": "0.0.0.5", "channel": "nightly" },
                "system": { "platform": PLATFORM, "arch": ARCH },
                "event": { "type": "crash", "reason": "segfault.signal-11" },
            })
        );
        let details = json!({ "stack": "at foo()\nat bar()", "code": 11, "nested": { "a": [1, 2, 3] } });
        let b = ingest_body(&c, &i, Some(&details)).unwrap();
        assert_eq!(b["details"]["encoding"], "gzip+base64");
        assert_eq!(b["details"]["content_type"], "application/json");
        assert_eq!(b["details"].as_object().unwrap().len(), 3);
        assert_eq!(decode(b["details"]["payload"].as_str().unwrap()), details);

        assert!(ingest_body(&Config { channel: String::new(), ..c.clone() }, &i, None).is_err());
        assert!(ingest_body(&c, &item(1, "bad reason"), None).is_err());
        assert!(ingest_body(&c, &Item { version: String::new(), ..i }, None).is_err());
    }

    #[test]
    fn queue_survives_restart_and_is_capped() {
        let root = tmp("queue");
        let now = 10 * MAX_AGE_MS;
        let q = Queue::new(&root);
        let mut a = item(now - 5, "a");
        a.details = Some(json!({ "message": "boom" }));
        q.push(&a, 0).unwrap();
        q.push(&item(now - MAX_AGE_MS - 1, "old"), 1).unwrap();
        std::fs::write(root.join("queue").join("junk.json"), b"{").unwrap();
        std::fs::write(root.join("queue").join(".partial.json"), b"{").unwrap();

        let q = Queue::new(&root);
        let kept = q.prune(now);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].1, a);
        assert_eq!(q.count(), 1);

        for n in 0..60 {
            q.push(&item(now + n, &format!("r{n}")), 10 + n as u64).unwrap();
        }
        let kept = q.prune(now + 60);
        assert_eq!(kept.len(), QUEUE_CAP);
        assert_eq!(kept[0].1.reason, "r10");
        assert_eq!(kept.last().unwrap().1.reason, "r59");

        let mut sent = HashMap::new();
        sent.insert("g1".to_string(), now);
        sent.insert("g0".to_string(), now - DEDUP_MS);
        q.save_sent(&sent);
        assert_eq!(Queue::new(&root).sent(now).into_keys().collect::<Vec<_>>(), vec!["g1".to_string()]);
        q.clear();
        assert_eq!(q.count(), 0);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn status_codes() {
        assert_eq!(outcome(Ok(StatusCode::ACCEPTED)), Outcome::Accepted);
        assert_eq!(outcome(Ok(StatusCode::TOO_MANY_REQUESTS)), Outcome::Throttled);
        for s in [400, 401, 403, 404, 413] {
            assert!(matches!(outcome(Ok(StatusCode::from_u16(s).unwrap())), Outcome::Rejected(_)), "{s}");
        }
        for s in [500, 502, 503] {
            assert!(matches!(outcome(Ok(StatusCode::from_u16(s).unwrap())), Outcome::Retry(_)), "{s}");
        }
        assert_eq!(backoff(1), 120_000);
        assert_eq!(backoff(30), RETRY_MAX_MS);
    }

    type Captured = Arc<std::sync::Mutex<Vec<(String, Value)>>>;

    // Answers each request with the next status and records the device header and body.
    fn server(statuses: Vec<u16>) -> (String, Captured) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", l.local_addr().unwrap());
        let seen: Captured = Arc::default();
        let out = seen.clone();
        std::thread::spawn(move || {
            for (stream, status) in l.incoming().zip(statuses) {
                let mut stream = stream.unwrap();
                let mut r = BufReader::new(stream.try_clone().unwrap());
                let (mut len, mut device, mut line) = (0, String::new(), String::new());
                while r.read_line(&mut line).unwrap() > 2 {
                    let lower = line.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if let Some(v) = lower.strip_prefix("x-device-id:") {
                        device = v.trim().into();
                    }
                    line.clear();
                }
                let mut body = vec![0; len];
                r.read_exact(&mut body).unwrap();
                seen.lock().unwrap().push((device, serde_json::from_slice(&body).unwrap()));
                let _ = write!(stream, "HTTP/1.1 {status} X\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}");
            }
        });
        (addr, out)
    }

    fn reporter(base: &str, name: &str) -> Reporter {
        let r = Reporter::new(cfg(base), KEY.into(), tmp(name), "0.1.0");
        let _ = r.device.set("device-1".into());
        r
    }

    #[tokio::test]
    async fn flush_handles_each_status() {
        let (base, seen) = server(vec![202, 400, 429, 500]);
        let r = reporter(&base, "flush");
        let now = now_ms();
        for (n, reason) in ["ok", "bad", "limited", "later", "ok"].into_iter().enumerate() {
            let mut i = item(now - 10 + n as i64, reason);
            i.details = Some(json!({ "path": format!("{}/x", r.home) }));
            r.queue.push(&i, n as u64).unwrap();
        }
        r.flush().await;
        let left = r.queue.load();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].1.reason, "later");
        assert_eq!(left[0].1.attempts, 1);
        assert!(left[0].1.next_try > now);
        let seen = std::mem::take(&mut *seen.lock().unwrap());
        assert_eq!(seen.len(), 4, "the second \"ok\" is deduplicated");
        assert!(seen.iter().all(|(d, _)| d == "device-1"));
        assert_eq!(seen[0].1["event"]["reason"], "ok");
        assert_eq!(decode(seen[0].1["details"]["payload"].as_str().unwrap())["path"], "~/x");
        let sent = r.queue.sent(now_ms());
        assert!(sent.contains_key("0.1.0|crash|ok") && sent.contains_key("0.1.0|crash|limited"));
        assert!(!sent.contains_key("0.1.0|crash|bad"));

        r.flush().await;
        assert_eq!(r.queue.count(), 1, "backoff holds the retry");
        let _ = std::fs::remove_dir_all(&r.root);
    }

    #[tokio::test]
    async fn offline_keeps_queue_and_consent_off_sends_nothing() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let r = reporter(&format!("http://127.0.0.1:{port}"), "offline");
        r.queue.push(&item(now_ms(), "a"), 0).unwrap();
        r.flush().await;
        let left = r.queue.load();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].1.attempts, 0);

        let (base, seen) = server(vec![202]);
        let r2 = reporter(&base, "consent");
        r2.consent.store(false, Ordering::Relaxed);
        r2.enqueue(Kind::Crash, "x", None, std::process::id(), "0.1.0");
        r2.queue.push(&item(now_ms(), "y"), 9).unwrap();
        r2.flush().await;
        assert!(seen.lock().unwrap().is_empty());
        assert_eq!(r2.queue.count(), 1, "only the item written behind its back");
        for d in [&r.root, &r2.root] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn unclean_exit_ignores_reboots_and_panics() {
        let started = 1_761_380_000_000;
        let m = |panicked| Marker { pid: 1, version: "0.1.0".into(), started, panicked };
        assert!(unclean_exit(&m(false), Some(started - 3_600_000)));
        assert!(!unclean_exit(&m(false), Some(started + 60_000)), "rebooted since");
        assert!(!unclean_exit(&m(true), Some(started - 3_600_000)), "the panic is already queued");
        assert!(!unclean_exit(&m(false), None));
        assert_eq!(parse_boottime("{ sec = 1761370000, usec = 123456 } Sat Oct 25 08:26:40 2026"), Some(1_761_370_000_000));
        assert_eq!(parse_boottime("garbage"), None);
    }

    #[test]
    fn previous_run_marker() {
        let r = reporter("http://127.0.0.1:1", "marker");
        r.write_marker();
        let mut m: Marker = serde_json::from_slice(&std::fs::read(r.marker_path()).unwrap()).unwrap();
        m.started = now_ms() - 1000;
        m.pid = 1;
        std::fs::write(r.marker_path(), serde_json::to_vec(&m).unwrap()).unwrap();
        r.check_previous_run();
        let q = r.queue.load();
        assert_eq!(q.len(), 1);
        assert_eq!((q[0].1.kind, q[0].1.reason.as_str(), q[0].1.pid), (Kind::Crash, "unclean_exit", 1));
        assert!(from_previous_run(&q[0].1));
        assert!(q[0].1.details.as_ref().unwrap().get("uptime_s").is_none());
        let _ = std::fs::remove_dir_all(&r.root);
    }

    #[test]
    fn details_sanitiser() {
        let names = vec!["Kyivstar PJSC".to_string(), "DTEL-IX".to_string(), "93.183.192.0/18".to_string(), "x".to_string()];
        let mut v = json!({
            "message": "connect to 192.168.1.1:53 failed, gw 10.0.0.1. hops [8.8.8.8, 1.1.1.1]",
            "nested": ["via fe80::1%en0 and [2001:db8::1]:443", "Kyivstar PJSC (AS15895) at DTEL-IX"],
            "url": "Failed to fetch http://cb-faynosync-s3-public.web.garage.localhost:3902/a/b.app.tar.gz",
            "host": "router.lan.example.net answered; host-10.1.2.3 too",
            "prefix": "93.183.192.0/18",
            "location": "/Users/someone/work/src/monitor.rs:704:13",
            "keep": "src/monitor.rs:704:13 panic.monitor.704 netwidget_lib::monitor::ping_loop v0.1.0 macOS 26.0 Network Widget.app 12:30:45",
            "n": 5,
        });
        sanitize(&mut v, "/Users/someone", &names);
        let s = v.to_string();
        for leak in ["192.168", "10.0.0.1", "8.8.8.8", "1.1.1.1", "fe80", "2001:db8", "Kyivstar", "15895", "DTEL", "garage", "localhost", "router", "93.183", "10.1.2.3", "someone"] {
            assert!(!s.contains(leak), "{leak} leaked: {s}");
        }
        assert_eq!(v["message"], "connect to <ip>:53 failed, gw <ip>. hops [<ip>, <ip>]");
        assert_eq!(v["nested"][1], "<redacted> (<asn>) at <redacted>");
        assert_eq!(v["url"], "Failed to fetch http://<host>:3902/a/b.app.tar.gz");
        assert_eq!(v["location"], "~/work/src/monitor.rs:704:13");
        assert_eq!(
            v["keep"],
            "src/monitor.rs:704:13 panic.monitor.704 netwidget_lib::monitor::ping_loop v0.1.0 macOS 26.0 Network Widget.app 12:30:45"
        );
        assert_eq!(v["n"], 5);

        let mut lookups = Vec::new();
        collect_names(&json!({ "scope": "public", "asn": 15895, "holder": "Kyivstar PJSC", "prefix": "93.183.192.0/18" }), &mut lookups);
        collect_names(&json!([{ "asn": 1, "kind": "left", "name": "UARNET" }]), &mut lookups);
        assert_eq!(lookups, vec!["Kyivstar PJSC", "93.183.192.0/18", "UARNET"]);
    }
}
