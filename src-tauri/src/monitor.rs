use crate::lookup::{scope_of, HopInfo, Lookup, Neighbour};
use crate::report;
use crate::stats::{effective_loss, percentile, Sample, Series, WindowStats};
use crate::store::{Event, Store};
use crate::trace::{self, TraceHop};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;

pub const CLOUDFLARE: IpAddr = IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1));
pub const GOOGLE: IpAddr = IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8));
const LIVE_CAP: usize = 1800;
const DOWN_MS: i64 = 10_000;
const STAT_WINDOW_MS: i64 = 60_000;
const SEEN_PATH_MS: i64 = 24 * 3600 * 1000;
// Links seen by fewer RIS peers come and go with single observers' routing, not the provider's.
const WEAK_LINK: u32 = 5;
const LOSS_PCT: f64 = 5.0;
// Wi-Fi alone (AWDL on a Mac) produces short bursts of 5-10 % loss; notify only above this.
const LOSS_ALERT_PCT: f64 = 15.0;
const ICMP_UNAVAILABLE_AFTER_MS: i64 = 5 * 60_000;
const DNS_EVERY: Duration = Duration::from_secs(5);
const DNS_DOWN_MS: i64 = 20_000;
// 30 min at one probe per 5 s, the span of the live charts.
const DNS_CAP: usize = 360;
pub const DNS_ROUTER: &str = "dns_router";
pub const DNS_PUBLIC: &str = "dns_public";
pub const DNS_ROLES: [(&str, &str); 2] = [(DNS_ROUTER, "Router DNS"), (DNS_PUBLIC, "Cloudflare DNS")];

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Starting,
    Ok,
    Degraded,
    Outage,
    Offline,
}

#[derive(Clone, Debug, Serialize)]
pub struct Target {
    pub role: &'static str,
    pub label: &'static str,
    pub ip: IpAddr,
}

#[derive(Clone, Debug, Serialize)]
pub struct Route {
    pub dest: &'static str,
    pub ip: IpAddr,
    pub ts: i64,
    pub hops: Vec<TraceHop>,
    pub error: Option<String>,
}

impl Route {
    fn reached(&self) -> bool {
        self.hops.iter().any(|h| h.ip == Some(self.ip))
    }
}

#[derive(Debug, PartialEq)]
pub struct Notice {
    pub title: String,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub iface: String,
    pub index: u32,
    pub gateway: IpAddr,
    pub vpn: Option<String>,
    pub wireless: bool,
}

// The interface that actually has a gateway. With a full-tunnel VPN the default
// route points at utun without one, and probing through it would measure the VPN.
pub fn physical_link() -> Option<Link> {
    let all = netdev::get_interfaces();
    let gw = |i: &netdev::Interface| i.gateway.as_ref().and_then(|g| g.ipv4.first()).map(|v| IpAddr::V4(*v));
    let cand: Vec<&netdev::Interface> = all.iter().filter(|i| i.is_up() && !i.is_tun() && gw(i).is_some()).collect();
    let phys = cand.iter().find(|i| i.default).or(cand.first())?;
    let vpn = all.iter().find(|i| i.default && i.index != phys.index).map(|i| i.name.clone());
    let wireless = phys.if_type == netdev::interface::InterfaceType::Wireless80211;
    Some(Link { iface: phys.name.clone(), index: phys.index, gateway: gw(phys)?, vpn, wireless })
}

pub struct State {
    pub gateway: Option<IpAddr>,
    pub iface: Option<String>,
    pub vpn: Option<String>,
    pub wireless: bool,
    pub isp: Option<IpAddr>,
    pub series: HashMap<IpAddr, Series>,
    pub dns: HashMap<&'static str, Series>,
    // Resolvers that answered at least once on this link; a gateway without DNS is never blamed.
    dns_seen: HashSet<&'static str>,
    pub traffic: VecDeque<(i64, f64, f64)>,
    pub routes: BTreeMap<&'static str, Route>,
    seen_paths: HashMap<&'static str, Vec<(i64, Vec<String>)>>,
    pub level: Level,
    pub text: String,
    pub since: i64,
    pub events_rev: u64,
    pending: Option<(Level, i64)>,
    down_since: Option<i64>,
    quiet: bool,
    resume_ts: i64,
    stats_from: i64,
    suppress_until: i64,
    started: i64,
    minute: i64,
    minute_rx: u64,
    minute_tx: u64,
}

impl State {
    pub fn new(now: i64) -> Self {
        Self {
            gateway: None,
            iface: None,
            vpn: None,
            wireless: false,
            isp: None,
            series: HashMap::new(),
            dns: HashMap::new(),
            dns_seen: HashSet::new(),
            traffic: VecDeque::with_capacity(LIVE_CAP),
            routes: BTreeMap::new(),
            seen_paths: HashMap::new(),
            level: Level::Starting,
            text: "Collecting data…".into(),
            since: now,
            events_rev: 0,
            pending: None,
            down_since: None,
            quiet: false,
            resume_ts: now,
            stats_from: now,
            suppress_until: 0,
            started: now,
            minute: 0,
            minute_rx: 0,
            minute_tx: 0,
        }
    }

    pub fn targets(&self) -> Vec<Target> {
        let mut t = Vec::new();
        if let Some(ip) = self.gateway {
            t.push(Target { role: "gateway", label: "Router", ip });
        }
        if let Some(ip) = self.isp {
            t.push(Target { role: "isp", label: "Provider edge", ip });
        }
        t.push(Target { role: "cloudflare", label: "Cloudflare", ip: CLOUDFLARE });
        t.push(Target { role: "google", label: "Google", ip: GOOGLE });
        t
    }

    pub fn probe_ips(&self) -> Vec<IpAddr> {
        let mut seen = HashSet::new();
        let fixed = self.targets().into_iter().map(|t| t.ip);
        let hops = self.routes.values().flat_map(|r| r.hops.iter().filter_map(|h| h.ip));
        fixed.chain(hops).filter(|ip| seen.insert(*ip)).collect()
    }

    // Called after a gap in ticks (sleep/wake): old samples must not count as a fresh outage.
    pub fn mark_resume(&mut self, now: i64) {
        self.resume_ts = now;
        self.suppress_until = now + 30_000;
        self.pending = None;
    }

    pub fn record_pings(&mut self, now: i64, results: &[(IpAddr, Option<f64>)]) {
        let keep: HashSet<IpAddr> = results.iter().map(|r| r.0).collect();
        self.series.retain(|ip, _| keep.contains(ip));
        for (ip, rtt) in results {
            self.series.entry(*ip).or_insert_with(|| Series::new(LIVE_CAP)).push(Sample { ts: now, rtt: *rtt });
        }
    }

    pub fn record_dns(&mut self, now: i64, role: &'static str, rtt: Option<f64>) {
        if rtt.is_some() {
            self.dns_seen.insert(role);
        }
        self.dns.entry(role).or_insert_with(|| Series::new(DNS_CAP)).push(Sample { ts: now, rtt });
    }

    fn reset_dns(&mut self) {
        self.dns.clear();
        self.dns_seen.clear();
    }

    // No link means every target is unreachable; record that, so history shows the outage
    // as loss instead of a gap and the learned baseline survives.
    pub fn record_offline(&mut self, now: i64) {
        let results: Vec<_> = self.targets().into_iter().map(|t| (t.ip, None)).collect();
        self.record_pings(now, &results);
    }

    pub fn record_traffic(&mut self, now: i64, rx: u64, tx: u64, secs: f64) {
        self.minute_rx += rx;
        self.minute_tx += tx;
        if secs <= 0.0 {
            return;
        }
        if self.traffic.len() == LIVE_CAP {
            self.traffic.pop_front();
        }
        self.traffic.push_back((now, rx as f64 * 8.0 / secs, tx as f64 * 8.0 / secs));
    }

    fn stats(&self, ip: IpAddr, now: i64) -> WindowStats {
        let from = (now - STAT_WINDOW_MS).max(self.resume_ts).max(self.stats_from);
        self.series.get(&ip).map(|s| s.window(from, now + 1)).unwrap_or_default()
    }

    fn down(&self, ip: IpAddr, now: i64) -> bool {
        self.series.get(&ip).is_some_and(|s| self.silent(s, now, DOWN_MS))
    }

    fn dns_down(&self, role: &str, now: i64) -> bool {
        self.dns_seen.contains(role) && self.dns.get(role).is_some_and(|s| self.silent(s, now, DNS_DOWN_MS))
    }

    fn silent(&self, s: &Series, now: i64, limit: i64) -> bool {
        let recent = s.samples.iter().filter(|x| x.ts >= self.resume_ts);
        let mut first = None;
        let mut last_ok = None;
        for x in recent {
            first.get_or_insert(x.ts);
            if x.rtt.is_some() {
                last_ok = Some(x.ts);
            }
        }
        match (last_ok, first) {
            (Some(t), _) => now - t >= limit,
            (None, Some(f)) => now - f >= limit,
            _ => false,
        }
    }

    fn answered(&self, ip: IpAddr) -> bool {
        self.series.get(&ip).is_some_and(|s| s.samples.iter().any(|x| x.rtt.is_some()))
    }

    pub fn baseline(&self, now: i64) -> Option<f64> {
        let mut r = self.series.get(&CLOUDFLARE)?.rtts_since(now - 30 * 60_000);
        if r.len() < 120 {
            return None;
        }
        r.sort_by(|a, b| a.total_cmp(b));
        Some(percentile(&r, 10.0))
    }

    // A clean router link answers within a few ms every time. Regular big outliers on the
    // first hop come from this machine's radio (on macOS typically AWDL hopping channels).
    pub fn link_note(&self, now: i64) -> Option<String> {
        let gw = self.gateway?;
        if self.stats(gw, now).sent >= 30 && !self.answered(gw) && self.isp.is_some_and(|ip| self.answered(ip)) {
            return Some(
                "The router never answers pings while the provider behind it does. Either the router ignores pings, or Local Network access is off for this app (macOS: System Settings → Privacy & Security → Local Network).".into(),
            );
        }
        let mut r = self.series.get(&gw)?.rtts_since(now - STAT_WINDOW_MS);
        if r.len() < 30 {
            return None;
        }
        r.sort_by(|a, b| a.total_cmp(b));
        let limit = r[0] + 20.0;
        let share = r.iter().filter(|v| **v > limit).count() as f64 / r.len() as f64;
        if share < 0.1 {
            return None;
        }
        let pct = (share * 100.0).round();
        Some(if self.wireless {
            format!("Wi-Fi jitter on this computer: {pct}% of pings to the router spike above {limit:.0} ms. On a Mac this is often AWDL (AirDrop/Handoff), not the router or provider.")
        } else {
            format!("Unstable link to the router: {pct}% of pings spike above {limit:.0} ms.")
        })
    }

    pub fn evaluate(&self, now: i64) -> (Level, String) {
        if self.gateway.is_none() {
            return (Level::Offline, "No network connection".into());
        }
        if self.down(CLOUDFLARE, now) && self.down(GOOGLE, now) {
            // Locate by the farthest point still answering: a router that ignores pings
            // to itself but forwards traffic must not be blamed.
            let up = |ip: Option<IpAddr>| ip.is_some_and(|ip| !self.down(ip, now) && self.answered(ip));
            let text = if up(self.isp) {
                "No internet: provider is up, its upstream is down"
            } else if up(self.gateway) {
                "No internet: provider is not responding"
            } else {
                "No internet: router is not responding"
            };
            return (Level::Outage, text.into());
        }
        // Pings pass but names don't resolve: for every device using this router the internet is down.
        if self.dns_down(DNS_ROUTER, now) {
            let text = if self.dns_down(DNS_PUBLIC, now) {
                "No internet: DNS is not answering (router and 1.1.1.1), pings work"
            } else {
                "No internet: DNS on the router is not answering, pings work"
            };
            return (Level::Outage, text.into());
        }
        let cf = self.stats(CLOUDFLARE, now);
        let gg = self.stats(GOOGLE, now);
        if cf.sent < 20 || gg.sent < 20 {
            return (self.level.max_ok(), self.text_for_ok());
        }
        let loss = cf.loss.min(gg.loss);
        if loss >= LOSS_PCT {
            // Random loss over 60 samples scatters, so a nearer hop sharing the same loss can read
            // well below the end-to-end figure; compare relative to it, not to a fixed threshold.
            let lossy = |ip: Option<IpAddr>| {
                ip.is_some_and(|ip| {
                    let l = self.stats(ip, now).loss;
                    l >= 2.0 && l >= loss / 4.0
                })
            };
            let at = if lossy(self.gateway) {
                "starts at your router / Wi-Fi"
            } else if lossy(self.isp) {
                "starts at the provider"
            } else {
                "beyond the provider"
            };
            return (Level::Degraded, format!("Packet loss {loss:.0}%, {at}"));
        }
        let med = match (cf.median, gg.median) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if let (Some(m), Some(b)) = (med, self.baseline(now)) {
            if m > (b * 3.0).max(b + 40.0) {
                return (Level::Degraded, format!("High latency {m:.0} ms (usual {b:.0} ms)"));
            }
        }
        (Level::Ok, "All good".into())
    }

    fn loss(&self, now: i64) -> Option<f64> {
        let (cf, gg) = (self.stats(CLOUDFLARE, now), self.stats(GOOGLE, now));
        (cf.sent >= 20 && gg.sent >= 20).then(|| cf.loss.min(gg.loss))
    }

    fn text_for_ok(&self) -> String {
        if self.level == Level::Starting { self.text.clone() } else { "All good".into() }
    }

    pub fn step_status(&mut self, now: i64) -> Option<(Event, Option<Notice>)> {
        let (lvl, text) = self.evaluate(now);
        // Loss accumulated during an outage must not read as degradation once it ends.
        if matches!(lvl, Level::Outage | Level::Offline) {
            self.stats_from = now;
        }
        if self.level == Level::Starting {
            if lvl == Level::Starting || (now - self.started < 12_000 && lvl != Level::Offline) {
                return None;
            }
            self.set(lvl, text.clone(), now);
            return Some((event(now, lvl, "status", format!("Monitoring started: {text}")), None));
        }
        let minor_loss = lvl == Level::Degraded && self.loss(now).is_some_and(|l| (LOSS_PCT..LOSS_ALERT_PCT).contains(&l));
        if lvl == self.level {
            self.text = text;
            self.pending = None;
            if self.quiet && lvl == Level::Degraded && !minor_loss && now >= self.suppress_until {
                self.quiet = false;
                let (title, body) = ("Connection degraded".to_string(), self.text.clone());
                return Some((event(now, lvl, "status", format!("{title}: {body}")), Some(Notice { title, body })));
            }
            return None;
        }
        let hold = match (self.level, lvl) {
            (_, Level::Outage | Level::Offline) => 0,
            (Level::Outage | Level::Offline, _) => 5_000,
            (_, Level::Degraded) => 20_000,
            (Level::Degraded, _) => 30_000,
            _ => 0,
        };
        let since = match self.pending {
            Some((l, t)) if l == lvl => t,
            _ => {
                self.pending = Some((lvl, now));
                now
            }
        };
        if now - since < hold {
            return None;
        }
        let (prev, prev_since) = (self.level, self.since);
        let is_down = |l: Level| matches!(l, Level::Outage | Level::Offline);
        // An outage that turns into "no network" (router rebooting) is one episode.
        let episode_start = if is_down(prev) { self.down_since.unwrap_or(prev_since) } else { prev_since };
        self.down_since = match (is_down(prev), is_down(lvl)) {
            (_, false) => None,
            (false, true) => Some(now),
            (true, true) => Some(episode_start),
        };
        self.set(lvl, text.clone(), now);
        let dur = fmt_duration(now - episode_start);
        let (title, body) = match (prev, lvl) {
            (_, Level::Offline) => ("No network connection".to_string(), text.clone()),
            (_, Level::Outage) => ("Internet is down".into(), text.clone()),
            (Level::Outage | Level::Offline, Level::Degraded) => ("Internet is back, degraded".into(), text.clone()),
            (_, Level::Degraded) => ("Connection degraded".into(), text.clone()),
            (Level::Outage | Level::Offline, _) => ("Internet is back".into(), format!("Was down for {dur}")),
            _ => ("Connection recovered".into(), format!("Was degraded for {dur}")),
        };
        let ev = event(now, lvl, "status", format!("{title}: {body}"));
        // Minor loss is shown and logged but not notified; neither is the recovery from it.
        let was_quiet = prev == Level::Degraded && self.quiet;
        self.quiet = !is_down(prev) && minor_loss;
        let notice = (now >= self.suppress_until && !self.quiet && !(was_quiet && !is_down(lvl))).then_some(Notice { title, body });
        Some((ev, notice))
    }

    fn set(&mut self, lvl: Level, text: String, now: i64) {
        self.level = lvl;
        self.text = text;
        self.since = now;
        self.pending = None;
    }

    pub fn minute_rollover(&mut self, now: i64, store: &Store) -> bool {
        let m = now / 60_000;
        if self.minute == 0 {
            self.minute = m;
            return false;
        }
        if m == self.minute {
            return false;
        }
        let from = self.minute * 60_000;
        for t in self.targets() {
            if let Some(s) = self.series.get(&t.ip) {
                let st = s.window(from, from + 60_000);
                if st.sent > 0 {
                    store.insert_minute(from, t.role, &st);
                }
            }
        }
        for (role, s) in &self.dns {
            let st = s.window(from, from + 60_000);
            if st.sent > 0 {
                store.insert_minute(from, role, &st);
            }
        }
        store.insert_traffic(from, self.minute_rx, self.minute_tx);
        self.minute_rx = 0;
        self.minute_tx = 0;
        self.minute = m;
        true
    }

    // Providers balance between several exits (e.g. two IXes to Cloudflare); switching
    // between paths already seen today is normal and must not notify.
    pub fn remember_path(&mut self, dest: &'static str, ts: i64, path: Vec<String>) {
        let v = self.seen_paths.entry(dest).or_default();
        v.retain(|(t, p)| ts - *t < SEEN_PATH_MS && *p != path);
        v.push((ts, path));
    }

    fn known_path(&self, dest: &str, now: i64, path: &[String]) -> bool {
        self.seen_paths
            .get(dest)
            .is_some_and(|v| v.iter().any(|(t, p)| now - t < SEEN_PATH_MS && (is_subseq(p, path) || is_subseq(path, p))))
    }

    pub fn update_route(
        &mut self,
        dest: &'static str,
        ip: IpAddr,
        now: i64,
        res: Result<Vec<TraceHop>, String>,
        info: impl Fn(IpAddr) -> Option<HopInfo>,
    ) -> (Vec<Event>, Option<Notice>, bool) {
        let hops = match res {
            Ok(h) => h,
            Err(e) => {
                let r = self.routes.entry(dest).or_insert(Route { dest, ip, ts: now, hops: vec![], error: None });
                r.error = Some(e);
                return (vec![], None, false);
            }
        };
        let new = Route { dest, ip, ts: now, hops, error: None };
        let mut events = Vec::new();
        let mut notice = None;
        let mut changed = false;
        match self.routes.get(dest).filter(|o| !o.hops.is_empty()) {
            None => changed = true,
            Some(old) => {
                let (oa, na) = (as_path(old, &info), as_path(&new, &info));
                if old.reached() && !new.reached() {
                    let last = new.hops.iter().rev().find_map(|h| h.ip.map(|ip| (h.ttl, ip)));
                    let at = last.map_or("no hop responded".into(), |(t, ip)| format!("last reply from hop {t} {ip}"));
                    events.push(event(now, Level::Degraded, "route", format!("Trace to {ip} stopped short: {at}")));
                    changed = true;
                } else if let (true, true, Some(oa), Some(na)) = (old.reached(), new.reached(), &oa, &na) {
                    if !is_subseq(oa, na) && !is_subseq(na, oa) {
                        let msg = format!("{} → {}", oa.join(" › "), na.join(" › "));
                        if self.known_path(dest, now, na) {
                            events.push(event(now, Level::Ok, "route", format!("Route to {ip} switched to a path seen today: {msg}")));
                        } else {
                            events.push(event(now, Level::Degraded, "route", format!("Route to {ip} changed: {msg}")));
                            notice = Some(Notice { title: format!("Route to {ip} changed"), body: msg });
                        }
                        changed = true;
                    }
                }
                if !changed {
                    if let Some(d) = ip_diff(old, &new, &info) {
                        events.push(event(now, Level::Ok, "route", format!("Route to {ip}: {d}")));
                        changed = true;
                    }
                }
            }
        }
        if let (true, Some(p)) = (new.reached(), as_path(&new, &info)) {
            self.remember_path(dest, now, p);
        }
        if dest == "cloudflare" || self.isp.is_none() {
            if let Some(isp) = new.hops.iter().filter_map(|h| h.ip).find(|ip| scope_of(*ip) == "public" && *ip != new.ip) {
                self.isp = Some(isp);
            }
        }
        self.routes.insert(dest, new);
        (events, notice, changed)
    }
}

impl Level {
    fn max_ok(self) -> Level {
        if self == Level::Starting { Level::Starting } else { Level::Ok }
    }
}

fn event(ts: i64, lvl: Level, kind: &str, message: String) -> Event {
    let level = match lvl {
        Level::Outage | Level::Offline => "crit",
        Level::Degraded => "warn",
        _ => "info",
    };
    Event { ts, level: level.into(), kind: kind.into(), message }
}

pub fn fmt_duration(ms: i64) -> String {
    let s = ms / 1000;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m {}s", s / 60, s % 60),
        _ => format!("{}h {}m", s / 3600, (s % 3600) / 60),
    }
}

// AS-level path; None while any public hop is still unresolved, so lookups in
// flight never produce a fake "route changed".
pub fn as_path(r: &Route, info: &impl Fn(IpAddr) -> Option<HopInfo>) -> Option<Vec<String>> {
    let mut path: Vec<String> = Vec::new();
    for ip in r.hops.iter().filter_map(|h| h.ip) {
        if scope_of(ip) != "public" {
            continue;
        }
        let key = info(ip)?.path_key()?;
        if path.last() != Some(&key) {
            path.push(key);
        }
    }
    Some(path)
}

// A hop that didn't answer drops out of the AS path; that's not a route change.
fn is_subseq(short: &[String], long: &[String]) -> bool {
    let mut it = long.iter();
    short.iter().all(|s| it.any(|l| l == s))
}

// Only hops before the destination's own network: inside it (Google, Cloudflare)
// ECMP reshuffles router IPs on every trace.
fn ip_diff(old: &Route, new: &Route, info: &impl Fn(IpAddr) -> Option<HopInfo>) -> Option<String> {
    let dest_asn = info(new.ip).and_then(|i| i.asn);
    let inside = |ip: IpAddr| dest_asn.is_some() && info(ip).is_some_and(|i| i.ix.is_none() && i.asn == dest_asn);
    let cutoff = new.hops.iter().find(|h| h.ip.is_some_and(inside)).map_or(u8::MAX, |h| h.ttl);
    let at = |r: &Route, ttl: u8| r.hops.iter().find(|h| h.ttl == ttl).and_then(|h| h.ip);
    let diffs: Vec<String> = new
        .hops
        .iter()
        .filter(|h| h.ttl < cutoff)
        .filter_map(|h| match (at(old, h.ttl), h.ip) {
            (Some(a), Some(b)) if a != b => Some(format!("hop {} {a} → {b}", h.ttl)),
            _ => None,
        })
        .collect();
    (!diffs.is_empty()).then(|| diffs.join(", "))
}

#[derive(Serialize)]
pub struct TargetSnap {
    #[serde(flatten)]
    pub target: Target,
    pub last: Option<f64>,
    pub stats: WindowStats,
    pub info: Option<HopInfo>,
}

#[derive(Serialize)]
pub struct HopSnap {
    pub ttl: u8,
    pub ip: Option<IpAddr>,
    pub trace_rtt: Option<f64>,
    pub last: Option<f64>,
    pub stats: Option<WindowStats>,
    pub eff_loss: Option<f64>,
    pub info: Option<HopInfo>,
}

#[derive(Serialize)]
pub struct RouteSnap {
    pub dest: &'static str,
    pub ip: IpAddr,
    pub ts: i64,
    pub error: Option<String>,
    pub reached: bool,
    pub hops: Vec<HopSnap>,
}

#[derive(Serialize)]
pub struct DnsSnap {
    pub role: &'static str,
    pub label: &'static str,
    pub last: Option<Sample>,
    pub stats: WindowStats,
}

#[derive(Serialize)]
pub struct Snapshot {
    pub ts: i64,
    pub level: Level,
    pub text: String,
    pub since: i64,
    pub iface: Option<String>,
    pub vpn: Option<String>,
    pub link_note: Option<String>,
    pub traffic: Option<(f64, f64)>,
    pub baseline: Option<f64>,
    pub events_rev: u64,
    pub targets: Vec<TargetSnap>,
    pub dns: Vec<DnsSnap>,
    pub routes: Vec<RouteSnap>,
}

impl State {
    fn dns_snaps(&self, now: i64) -> Vec<DnsSnap> {
        let from = (now - STAT_WINDOW_MS).max(self.resume_ts);
        DNS_ROLES
            .iter()
            .filter_map(|(role, label)| {
                let s = self.dns.get(role)?;
                Some(DnsSnap { role, label, last: s.last(), stats: s.window(from, now + 1) })
            })
            .collect()
    }

    pub fn snapshot(&self, now: i64, lookup: &Lookup) -> Snapshot {
        let last = |ip: IpAddr| self.series.get(&ip).and_then(|s| s.last()).and_then(|s| s.rtt);
        let targets = self
            .targets()
            .into_iter()
            .map(|t| TargetSnap { last: last(t.ip), stats: self.stats(t.ip, now), info: lookup.cached(t.ip), target: t })
            .collect();
        let routes = self
            .routes
            .values()
            .map(|r| {
                let stats: Vec<Option<WindowStats>> =
                    r.hops.iter().map(|h| h.ip.filter(|ip| self.series.contains_key(ip)).map(|ip| self.stats(ip, now))).collect();
                let losses: Vec<Option<f64>> = stats.iter().map(|s| s.as_ref().filter(|s| s.sent >= 10).map(|s| s.loss)).collect();
                let eff = effective_loss(&losses);
                let hops = r
                    .hops
                    .iter()
                    .zip(stats)
                    .zip(eff)
                    .map(|((h, st), e)| HopSnap {
                        ttl: h.ttl,
                        ip: h.ip,
                        trace_rtt: h.rtt,
                        last: h.ip.and_then(last),
                        stats: st,
                        eff_loss: e,
                        info: h.ip.and_then(|ip| lookup.cached(ip)),
                    })
                    .collect();
                RouteSnap { dest: r.dest, ip: r.ip, ts: r.ts, error: r.error.clone(), reached: r.reached(), hops }
            })
            .collect();
        Snapshot {
            ts: now,
            level: self.level,
            text: self.text.clone(),
            since: self.since,
            iface: self.iface.clone(),
            vpn: self.vpn.clone(),
            link_note: self.link_note(now),
            traffic: self.traffic.back().map(|t| (t.1, t.2)),
            baseline: self.baseline(now),
            events_rev: self.events_rev,
            targets,
            dns: self.dns_snaps(now),
            routes,
        }
    }
}

pub struct Monitor {
    pub state: Mutex<State>,
    pub store: Store,
    pub lookup: Lookup,
    pub trace_now: Notify,
    pub back_online: Notify,
}

impl Monitor {
    pub fn new(store: Store) -> Self {
        Self { state: Mutex::new(State::new(now_ms())), store, lookup: Lookup::new(), trace_now: Notify::new(), back_online: Notify::new() }
    }

    pub fn log(&self, e: &Event) {
        self.store.insert_event(e);
        self.state.lock().unwrap().events_rev += 1;
    }
}

pub trait Sink: Send + Sync + 'static {
    fn snapshot(&self, snap: &Snapshot);
    fn notify(&self, n: &Notice);
}

pub async fn ping_loop(mon: Arc<Monitor>, sink: Arc<dyn Sink>) {
    use surge_ping::{Client, PingIdentifier, PingSequence, Pinger};
    use sysinfo::Networks;

    let mut link: Option<Link> = None;
    let mut client: Option<Client> = None;
    let mut pingers: HashMap<IpAddr, (Pinger, u16)> = HashMap::new();
    let mut networks = Networks::new_with_refreshed_list();
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_tick = now_ms();
    let mut tick: u64 = 0;
    let mut icmp_failed: Option<(i64, String)> = None;
    let mut icmp_reported = false;
    loop {
        interval.tick().await;
        let now = now_ms();
        if tick.is_multiple_of(10) {
            let l = physical_link();
            if l != link {
                pingers.clear();
                client = l.as_ref().and_then(|l| match Client::new(&ping_config(l)) {
                    Ok(c) => {
                        icmp_failed = None;
                        Some(c)
                    }
                    Err(e) => {
                        eprintln!("icmp socket on {}: {e}", l.iface);
                        icmp_failed.get_or_insert((now, e.to_string()));
                        None
                    }
                });
                let mut st = mon.state.lock().unwrap();
                st.gateway = l.as_ref().map(|l| l.gateway);
                st.iface = l.as_ref().map(|l| l.iface.clone());
                st.vpn = l.as_ref().and_then(|l| l.vpn.clone());
                st.wireless = l.as_ref().is_some_and(|l| l.wireless);
                st.reset_dns();
                link = l;
                mon.trace_now.notify_one();
            }
        }
        // A socket is only retried on a link change, so a failure that outlives this hold is persistent.
        if let Some((since, err)) = &icmp_failed {
            if !icmp_reported && now - since >= ICMP_UNAVAILABLE_AFTER_MS {
                icmp_reported = true;
                report::record(report::Kind::StartupFailure, "icmp_unavailable", Some(serde_json::json!({ "error": err })));
            }
        }
        if tick > 0 && now - last_tick > 5_000 {
            mon.state.lock().unwrap().mark_resume(now);
            // The process itself was not scheduled: the system was suspended.
            if now - last_tick > 60_000 {
                mon.store.insert_pause(last_tick, now);
            }
        }
        let elapsed = (now - last_tick) as f64 / 1000.0;
        last_tick = now;
        tick += 1;

        let ips = if client.is_some() { mon.state.lock().unwrap().probe_ips() } else { vec![] };
        let offline = client.is_none();
        let mut set = tokio::task::JoinSet::new();
        for ip in &ips {
            let Some(client) = &client else { break };
            let (mut p, seq) = match pingers.remove(ip) {
                Some(x) => x,
                None => (client.pinger(*ip, PingIdentifier(rand::random())).await, 0),
            };
            let ip = *ip;
            set.spawn(async move {
                p.timeout(Duration::from_millis(900));
                let r = p.ping(PingSequence(seq), &[0u8; 16]).await.ok().map(|(_, d)| d.as_secs_f64() * 1000.0);
                (ip, p, seq.wrapping_add(1), r)
            });
        }
        let mut results = Vec::with_capacity(ips.len());
        while let Some(Ok((ip, p, seq, r))) = set.join_next().await {
            pingers.insert(ip, (p, seq));
            results.push((ip, r));
        }
        pingers.retain(|ip, _| ips.contains(ip));

        networks.refresh(true);
        let iface = mon.state.lock().unwrap().iface.clone();
        let (rx, tx) = iface.and_then(|n| networks.get(&n).map(|d| (d.received(), d.transmitted()))).unwrap_or((0, 0));

        let (status, back_online, rolled, snap) = {
            let mut st = mon.state.lock().unwrap();
            let was_down = matches!(st.level, Level::Outage | Level::Offline);
            if offline {
                st.record_offline(now);
            } else {
                st.record_pings(now, &results);
            }
            st.record_traffic(now, rx, tx, elapsed);
            let status = st.step_status(now);
            let back_online = was_down && status.is_some() && !matches!(st.level, Level::Outage | Level::Offline);
            let rolled = st.minute_rollover(now, &mon.store);
            (status, back_online, rolled, st.snapshot(now, &mon.lookup))
        };
        if back_online {
            mon.back_online.notify_one();
        }
        if let Some((ev, notice)) = status {
            mon.log(&ev);
            mon.trace_now.notify_one();
            if let Some(n) = notice {
                sink.notify(&n);
            }
        }
        if rolled && (now / 60_000) % 60 == 0 {
            mon.store.prune(now);
        }
        sink.snapshot(&snap);
    }
}

// Asks the router's resolver and 1.1.1.1 directly, bound to the physical link like the pings.
pub async fn dns_loop(mon: Arc<Monitor>) {
    let mut interval = tokio::time::interval(DNS_EVERY);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let Some(l) = physical_link() else { continue };
        let (router, public) = tokio::join!(crate::dns::probe(l.gateway, l.index), crate::dns::probe(CLOUDFLARE, l.index));
        let now = now_ms();
        let mut st = mon.state.lock().unwrap();
        if st.gateway != Some(l.gateway) {
            continue;
        }
        st.record_dns(now, DNS_ROUTER, router);
        st.record_dns(now, DNS_PUBLIC, public);
    }
}

fn ping_config(l: &Link) -> surge_ping::Config {
    let b = surge_ping::Config::builder();
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    let b = b.interface_index(std::num::NonZeroU32::new(l.index).expect("interface index"));
    #[cfg(target_os = "linux")]
    let b = b.interface(&l.iface);
    #[cfg(target_os = "windows")]
    let _ = l;
    b.build()
}

pub fn isp_asn(mon: &Monitor) -> Option<u32> {
    let isp = mon.state.lock().unwrap().isp?;
    mon.lookup.cached(isp)?.asn
}

// RIPEstat neighbour data is daily, so a snapshot is kept once a day or when the set changes.
async fn check_neighbours(mon: &Monitor, sink: &Arc<dyn Sink>) {
    let Some(asn) = isp_asn(mon) else { return };
    let Some(list) = mon.lookup.neighbours(asn).await else { return };
    let now = now_ms();
    let prev = mon.store.neighbours(asn).pop();
    let prev_list: Vec<Neighbour> = prev.as_ref().and_then(|p| serde_json::from_str(&p.2).ok()).unwrap_or_default();
    let (events, notice) = neighbour_changes(&prev_list, &list, asn, now);
    if prev.is_none() || !events.is_empty() || now - prev.as_ref().unwrap().0 > 24 * 3600 * 1000 {
        mon.store.insert_neighbours(now, asn, &serde_json::to_string(&list).unwrap_or_default());
    }
    for e in &events {
        mon.log(e);
    }
    if let Some(n) = notice {
        sink.notify(&n);
    }
}

pub fn neighbour_changes(prev: &[Neighbour], now_list: &[Neighbour], asn: u32, now: i64) -> (Vec<Event>, Option<Notice>) {
    if prev.is_empty() {
        return (vec![], None);
    }
    let name = |n: &Neighbour| format!("AS{} {}", n.asn, n.name.as_deref().unwrap_or(""));
    let mut events = Vec::new();
    let mut lost_major = Vec::new();
    for p in prev.iter().filter(|p| p.power >= WEAK_LINK && !now_list.iter().any(|n| n.asn == p.asn)) {
        events.push(event(now, Level::Degraded, "bgp", format!("AS{asn} lost BGP neighbour {} (strength was {})", name(p).trim(), p.power)));
        if p.power >= 20 {
            lost_major.push(name(p).trim().to_string());
        }
    }
    for n in now_list.iter().filter(|n| n.power >= WEAK_LINK && !prev.iter().any(|p| p.asn == n.asn)) {
        events.push(event(now, Level::Ok, "bgp", format!("AS{asn} gained BGP neighbour {} (strength {})", name(n).trim(), n.power)));
    }
    let notice = (!lost_major.is_empty()).then(|| Notice {
        title: "Provider lost an upstream link".into(),
        body: format!("AS{asn} no longer peers with {}", lost_major.join(", ")),
    });
    (events, notice)
}

async fn seed_seen_paths(mon: &Monitor) {
    let now = now_ms();
    for (dest, ip) in [("cloudflare", CLOUDFLARE), ("google", GOOGLE)] {
        for (ts, _, json) in mon.store.routes(dest).into_iter().filter(|r| now - r.0 < SEEN_PATH_MS) {
            let Ok(hops) = serde_json::from_str::<Vec<TraceHop>>(&json) else { continue };
            for hip in hops.iter().filter_map(|h| h.ip) {
                mon.lookup.info(hip, &mon.store, now).await;
            }
            let r = Route { dest, ip, ts, hops, error: None };
            if let (true, Some(p)) = (r.reached(), as_path(&r, &|ip| mon.lookup.cached(ip))) {
                mon.state.lock().unwrap().remember_path(dest, ts, p);
            }
        }
    }
}

pub async fn trace_loop(mon: Arc<Monitor>, sink: Arc<dyn Sink>) {
    tokio::time::sleep(Duration::from_secs(2)).await;
    let mut last_neighbours = 0i64;
    seed_seen_paths(&mon).await;
    loop {
        for (dest, ip) in [("cloudflare", CLOUDFLARE), ("google", GOOGLE)] {
            // Without the physical link a trace either goes nowhere or through a VPN tunnel;
            // neither is the provider's route.
            let Some(iface) = mon.state.lock().unwrap().iface.clone() else { continue };
            let res = trace::run(ip, Some(&iface)).await;
            if let Ok(hops) = &res {
                for hip in hops.iter().filter_map(|h| h.ip) {
                    mon.lookup.info(hip, &mon.store, now_ms()).await;
                }
            }
            let now = now_ms();
            let (events, notice, changed) =
                mon.state.lock().unwrap().update_route(dest, ip, now, res, |ip| mon.lookup.cached(ip));
            if changed {
                let hops = mon.state.lock().unwrap().routes.get(dest).map(|r| r.hops.clone()).unwrap_or_default();
                let ips = |h: &[TraceHop]| h.iter().map(|h| h.ip).collect::<Vec<_>>();
                let last: Option<Vec<TraceHop>> = mon.store.routes(dest).pop().and_then(|r| serde_json::from_str(&r.2).ok());
                // After a restart the in-memory route is empty; don't store the same path again.
                if last.is_none_or(|l| ips(&l) != ips(&hops)) {
                    mon.store.insert_route(now, dest, &serde_json::to_string(&hops).unwrap_or_default());
                }
            }
            for e in &events {
                mon.log(e);
            }
            if let Some(n) = notice {
                sink.notify(&n);
            }
        }
        let gw = mon.state.lock().unwrap().gateway;
        if let Some(gw) = gw {
            mon.lookup.info(gw, &mon.store, now_ms()).await;
        }
        if now_ms() - last_neighbours > 6 * 3600 * 1000 && isp_asn(&mon).is_some() {
            last_neighbours = now_ms();
            check_neighbours(&mon, &sink).await;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(60)) => {}
            _ = mon.trace_now.notified() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GW: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 168, 50, 1));
    const ISP: IpAddr = IpAddr::V4(Ipv4Addr::new(185, 59, 156, 1));

    fn state() -> State {
        let mut s = State::new(0);
        s.gateway = Some(GW);
        s.isp = Some(ISP);
        s
    }

    fn feed(s: &mut State, from: i64, to: i64, f: impl Fn(IpAddr, i64) -> Option<f64>) -> Vec<(Event, Option<Notice>)> {
        let mut out = Vec::new();
        let mut t = from;
        while t < to {
            let res: Vec<_> = [GW, ISP, CLOUDFLARE, GOOGLE].iter().map(|ip| (*ip, f(*ip, t))).collect();
            s.record_pings(t, &res);
            if let Some(x) = s.step_status(t) {
                out.push(x);
            }
            t += 1000;
        }
        out
    }

    #[test]
    fn healthy_link_goes_ok_without_notice() {
        let mut s = state();
        let ev = feed(&mut s, 0, 30_000, |_, _| Some(8.0));
        assert_eq!(s.level, Level::Ok);
        assert_eq!(ev.len(), 1);
        assert!(ev[0].1.is_none());
    }

    #[test]
    fn outage_located_at_provider_then_recovery() {
        let mut s = state();
        feed(&mut s, 0, 30_000, |_, _| Some(8.0));
        let ev = feed(&mut s, 30_000, 45_000, |ip, _| (ip == GW).then_some(1.0));
        assert_eq!(s.level, Level::Outage);
        assert_eq!(s.text, "No internet: provider is not responding");
        assert_eq!(ev.last().unwrap().1.as_ref().unwrap().title, "Internet is down");
        let ev = feed(&mut s, 45_000, 52_000, |_, _| Some(8.0));
        assert_eq!(s.level, Level::Ok);
        assert_eq!(ev.last().unwrap().1.as_ref().unwrap().title, "Internet is back");
    }

    #[test]
    fn outage_then_no_network_is_one_episode() {
        let mut s = state();
        feed(&mut s, 0, 30_000, |_, _| Some(8.0));
        feed(&mut s, 30_000, 41_000, |_, _| None);
        assert_eq!(s.level, Level::Outage);
        let down_at = s.since;
        s.gateway = None;
        for t in (41_000..60_000).step_by(1000) {
            s.record_offline(t);
            s.step_status(t);
        }
        assert_eq!(s.level, Level::Offline);
        s.gateway = Some(GW);
        let ev = feed(&mut s, 60_000, 70_000, |_, _| Some(8.0));
        let n = ev.last().unwrap().1.as_ref().unwrap();
        assert_eq!(n.title, "Internet is back");
        assert_eq!(n.body, format!("Was down for {}", fmt_duration(ev.last().unwrap().0.ts - down_at)));
        assert!(ev.last().unwrap().0.ts - down_at > 25_000);
    }

    #[test]
    fn offline_minutes_are_stored_as_loss() {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let mut s = state();
        feed(&mut s, 60_000, 120_000, |_, _| Some(8.0));
        s.minute_rollover(120_000, &store);
        s.gateway = None;
        for t in (120_000..180_000).step_by(1000) {
            s.record_offline(t);
        }
        s.minute_rollover(180_000, &store);
        let cf: Vec<_> = store.minutes(0).into_iter().filter(|m| m.role == "cloudflare").collect();
        assert_eq!(cf.last().unwrap().loss, 100.0);
        assert!(s.series[&CLOUDFLARE].samples.iter().any(|x| x.rtt.is_some()), "good samples kept for the baseline");
    }

    #[test]
    fn outage_beyond_provider() {
        let mut s = state();
        feed(&mut s, 0, 30_000, |_, _| Some(8.0));
        feed(&mut s, 30_000, 45_000, |ip, _| (ip == GW || ip == ISP).then_some(2.0));
        assert_eq!(s.text, "No internet: provider is up, its upstream is down");
    }

    #[test]
    fn silent_router_is_not_blamed_when_provider_answers() {
        let mut s = state();
        feed(&mut s, 0, 30_000, |ip, _| (ip != GW).then_some(8.0));
        assert!(s.link_note(30_000).unwrap().contains("Local Network"));
        feed(&mut s, 30_000, 45_000, |ip, _| (ip == ISP).then_some(5.0));
        assert_eq!(s.text, "No internet: provider is up, its upstream is down");
        let mut s = state();
        feed(&mut s, 0, 30_000, |_, _| Some(8.0));
        feed(&mut s, 30_000, 45_000, |_, _| None);
        assert_eq!(s.text, "No internet: router is not responding");
    }

    #[test]
    fn single_destination_down_is_not_outage() {
        let mut s = state();
        feed(&mut s, 0, 60_000, |ip, _| (ip != GOOGLE).then_some(8.0));
        assert_ne!(s.level, Level::Outage);
    }

    #[test]
    fn wifi_loss_degrades_after_hold() {
        let mut s = state();
        feed(&mut s, 0, 60_000, |_, _| Some(8.0));
        // every 5th packet lost everywhere, starting at the router
        let ev = feed(&mut s, 60_000, 140_000, |_, t| ((t / 1000) % 5 != 0).then_some(8.0));
        assert_eq!(s.level, Level::Degraded);
        assert!(s.text.contains("router / Wi-Fi"), "{}", s.text);
        assert_eq!(ev.iter().filter(|e| e.1.is_some()).count(), 1);
    }

    #[test]
    fn minor_loss_is_logged_without_notice_until_it_grows() {
        let mut s = state();
        feed(&mut s, 0, 60_000, |_, _| Some(8.0));
        // 10 % loss: degraded and logged, but quiet
        let ev = feed(&mut s, 60_000, 140_000, |_, t| ((t / 1000) % 10 != 0).then_some(8.0));
        assert_eq!(s.level, Level::Degraded);
        assert_eq!(ev.len(), 1);
        assert!(ev[0].1.is_none());
        // grows to 25 %: notified once
        let ev = feed(&mut s, 140_000, 220_000, |_, t| ((t / 1000) % 4 != 0).then_some(8.0));
        assert_eq!(ev.iter().filter(|e| e.1.is_some()).count(), 1);
        // recovery after a notified episode is notified too
        let ev = feed(&mut s, 220_000, 320_000, |_, _| Some(8.0));
        assert_eq!(s.level, Level::Ok);
        assert!(ev.last().unwrap().1.is_some());
    }

    #[test]
    fn recovery_from_minor_loss_is_quiet() {
        let mut s = state();
        feed(&mut s, 0, 60_000, |_, _| Some(8.0));
        feed(&mut s, 60_000, 140_000, |_, t| ((t / 1000) % 10 != 0).then_some(8.0));
        let ev = feed(&mut s, 140_000, 240_000, |_, _| Some(8.0));
        assert_eq!(s.level, Level::Ok);
        assert_eq!(ev.len(), 1);
        assert!(ev[0].1.is_none());
    }

    #[test]
    fn periodic_router_spikes_produce_link_note() {
        let mut s = state();
        s.wireless = true;
        feed(&mut s, 0, 60_000, |ip, t| Some(if ip == GW && (t / 1000) % 4 == 0 { 70.0 } else { 3.0 }));
        let note = s.link_note(60_000).unwrap();
        assert!(note.contains("25% of pings") && note.contains("AWDL"), "{note}");
        let mut s = state();
        feed(&mut s, 0, 60_000, |ip, t| Some(if ip == GW && t == 30_000 { 40.0 } else { 3.0 }));
        assert!(s.link_note(60_000).is_none());
    }

    #[test]
    fn scattered_loss_from_provider_is_attributed_to_it() {
        let mut s = state();
        feed(&mut s, 0, 60_000, |_, _| Some(8.0));
        // provider edge loses every 25th ping (4%), internet targets every 10th (10%)
        feed(&mut s, 60_000, 140_000, |ip, t| {
            let k = t / 1000;
            match ip {
                GW => Some(3.0),
                ISP => (k % 25 != 0).then_some(5.0),
                _ => (k % 10 != 0).then_some(8.0),
            }
        });
        assert_eq!(s.level, Level::Degraded);
        assert!(s.text.ends_with("starts at the provider"), "{}", s.text);
    }

    #[test]
    fn sleep_gap_does_not_fire_outage() {
        let mut s = state();
        feed(&mut s, 0, 30_000, |_, _| Some(8.0));
        s.mark_resume(600_000);
        let ev = feed(&mut s, 600_000, 605_000, |_, _| Some(8.0));
        assert_eq!(s.level, Level::Ok);
        assert!(ev.is_empty());
    }

    fn feed_dns(s: &mut State, from: i64, to: i64, router: Option<f64>, public: Option<f64>) -> Vec<(Event, Option<Notice>)> {
        let mut out = Vec::new();
        for t in (from..to).step_by(1000) {
            if t % 5000 == 0 {
                s.record_dns(t, DNS_ROUTER, router);
                s.record_dns(t, DNS_PUBLIC, public);
            }
            let res: Vec<_> = [GW, ISP, CLOUDFLARE, GOOGLE].iter().map(|ip| (*ip, Some(8.0))).collect();
            s.record_pings(t, &res);
            out.extend(s.step_status(t));
        }
        out
    }

    #[test]
    fn router_dns_failure_with_working_pings_is_outage() {
        let mut s = state();
        feed_dns(&mut s, 0, 30_000, Some(3.0), Some(10.0));
        assert_eq!(s.level, Level::Ok);
        let ev = feed_dns(&mut s, 30_000, 45_000, None, Some(10.0));
        assert_eq!(s.level, Level::Ok, "under the 20 s hold");
        assert!(ev.is_empty());
        let ev = feed_dns(&mut s, 45_000, 60_000, None, Some(10.0));
        assert_eq!(s.level, Level::Outage);
        assert_eq!(s.text, "No internet: DNS on the router is not answering, pings work");
        assert_eq!(ev.last().unwrap().1.as_ref().unwrap().title, "Internet is down");
        let ev = feed_dns(&mut s, 60_000, 75_000, Some(3.0), Some(10.0));
        assert_eq!(s.level, Level::Ok);
        assert_eq!(ev.last().unwrap().1.as_ref().unwrap().title, "Internet is back");
    }

    #[test]
    fn dns_failure_on_both_resolvers() {
        let mut s = state();
        feed_dns(&mut s, 0, 30_000, Some(3.0), Some(10.0));
        feed_dns(&mut s, 30_000, 60_000, None, None);
        assert_eq!(s.text, "No internet: DNS is not answering (router and 1.1.1.1), pings work");
    }

    #[test]
    fn gateway_without_dns_or_blocked_public_dns_is_not_outage() {
        let mut s = state();
        feed_dns(&mut s, 0, 90_000, None, Some(10.0));
        assert_eq!(s.level, Level::Ok);
        let mut s = state();
        feed_dns(&mut s, 0, 30_000, Some(3.0), Some(10.0));
        feed_dns(&mut s, 30_000, 90_000, Some(3.0), None);
        assert_eq!(s.level, Level::Ok);
    }

    #[test]
    fn dns_history_is_dropped_on_link_change() {
        let mut s = state();
        feed_dns(&mut s, 0, 30_000, Some(3.0), Some(10.0));
        s.reset_dns();
        feed_dns(&mut s, 30_000, 90_000, None, Some(10.0));
        assert_eq!(s.level, Level::Ok);
    }

    #[test]
    fn dns_minutes_are_stored() {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let mut s = state();
        feed_dns(&mut s, 60_000, 120_000, Some(3.0), None);
        s.minute_rollover(60_000, &store);
        s.minute_rollover(120_000, &store);
        let m = store.minutes(0);
        let r = m.iter().find(|m| m.role == DNS_ROUTER).unwrap();
        assert_eq!((r.avg, r.loss), (Some(3.0), 0.0));
        assert_eq!(m.iter().find(|m| m.role == DNS_PUBLIC).unwrap().loss, 100.0);
        let snap = s.dns_snaps(119_000);
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].stats.recv, 12);
    }

    #[test]
    fn dns_silence_across_sleep_is_not_outage() {
        let mut s = state();
        feed_dns(&mut s, 0, 30_000, Some(3.0), Some(10.0));
        s.mark_resume(600_000);
        feed_dns(&mut s, 600_000, 610_000, None, Some(10.0));
        assert_eq!(s.level, Level::Ok);
    }

    fn info(asn: u32) -> HopInfo {
        HopInfo { scope: "public".into(), asn: Some(asn), ..Default::default() }
    }

    fn hops(ips: &[&str]) -> Vec<TraceHop> {
        ips.iter()
            .enumerate()
            .map(|(i, ip)| TraceHop { ttl: i as u8 + 1, ip: (*ip != "*").then(|| ip.parse().unwrap()), rtt: Some(1.0) })
            .collect()
    }

    fn lookup(ip: IpAddr) -> Option<HopInfo> {
        match ip.to_string().as_str() {
            "185.59.156.1" | "217.30.200.201" => Some(info(49223)),
            "185.1.62.76" => Some(HopInfo { ix: Some("Giganet".into()), ..info(13335) }),
            "62.205.1.1" => Some(info(35320)),
            "1.1.1.1" => Some(info(13335)),
            _ => None,
        }
    }

    #[test]
    fn as_path_change_notifies_and_sets_isp() {
        let mut s = State::new(0);
        let a = hops(&["192.168.50.1", "185.59.156.1", "*", "217.30.200.201", "185.1.62.76", "1.1.1.1"]);
        let (_, n, ch) = s.update_route("cloudflare", CLOUDFLARE, 0, Ok(a.clone()), lookup);
        assert!(n.is_none() && ch);
        assert_eq!(s.isp, Some(ISP));
        let (ev, n, _) = s.update_route("cloudflare", CLOUDFLARE, 1, Ok(a), lookup);
        assert!(ev.is_empty() && n.is_none());
        let b = hops(&["192.168.50.1", "185.59.156.1", "217.30.200.201", "62.205.1.1", "1.1.1.1"]);
        let (ev, n, _) = s.update_route("cloudflare", CLOUDFLARE, 2, Ok(b), lookup);
        assert_eq!(n.unwrap().body, "AS49223 › IX Giganet › AS13335 → AS49223 › AS35320 › AS13335");
        assert_eq!(ev[0].level, "warn");
    }

    #[test]
    fn flapping_between_known_paths_does_not_notify() {
        let giganet = hops(&["185.59.156.1", "185.1.62.76", "1.1.1.1"]);
        let transit = hops(&["185.59.156.1", "62.205.1.1", "1.1.1.1"]);
        let mut s = State::new(0);
        s.update_route("cloudflare", CLOUDFLARE, 0, Ok(giganet.clone()), lookup);
        let (_, n, _) = s.update_route("cloudflare", CLOUDFLARE, 60_000, Ok(transit), lookup);
        assert!(n.is_some());
        let (ev, n, _) = s.update_route("cloudflare", CLOUDFLARE, 120_000, Ok(giganet), lookup);
        assert!(n.is_none());
        assert_eq!(ev[0].level, "info");
    }

    #[test]
    fn unresolved_hop_does_not_fake_change() {
        let mut s = State::new(0);
        s.update_route("cloudflare", CLOUDFLARE, 0, Ok(hops(&["185.59.156.1", "1.1.1.1"])), lookup);
        let (_, n, _) = s.update_route("cloudflare", CLOUDFLARE, 1, Ok(hops(&["185.59.156.1", "9.9.9.9", "1.1.1.1"])), lookup);
        assert!(n.is_none());
    }

    #[test]
    fn silent_ix_hop_is_not_a_change() {
        let mut s = State::new(0);
        s.update_route("cloudflare", CLOUDFLARE, 0, Ok(hops(&["185.59.156.1", "*", "1.1.1.1"])), lookup);
        let (ev, n, _) = s.update_route("cloudflare", CLOUDFLARE, 1, Ok(hops(&["185.59.156.1", "185.1.62.76", "1.1.1.1"])), lookup);
        assert!(n.is_none() && ev.is_empty());
    }

    #[test]
    fn ecmp_inside_destination_is_ignored() {
        let g = |ip: IpAddr| match ip.to_string().as_str() {
            "185.59.156.1" => Some(info(49223)),
            _ => Some(info(15169)),
        };
        let mut s = State::new(0);
        s.update_route("google", GOOGLE, 0, Ok(hops(&["185.59.156.1", "142.250.1.1", "74.125.1.1", "8.8.8.8"])), g);
        let (ev, _, _) = s.update_route("google", GOOGLE, 1, Ok(hops(&["185.59.156.1", "142.250.9.9", "8.8.8.8"])), g);
        assert!(ev.is_empty(), "{ev:?}");
    }

    #[test]
    fn trace_stopping_short_is_logged() {
        let mut s = State::new(0);
        s.update_route("cloudflare", CLOUDFLARE, 0, Ok(hops(&["192.168.50.1", "185.59.156.1", "1.1.1.1"])), lookup);
        let (ev, n, _) = s.update_route("cloudflare", CLOUDFLARE, 1, Ok(hops(&["192.168.50.1", "185.59.156.1", "*"])), lookup);
        assert!(n.is_none());
        assert_eq!(ev[0].message, "Trace to 1.1.1.1 stopped short: last reply from hop 2 185.59.156.1");
    }

    struct Print;
    impl Sink for Print {
        fn snapshot(&self, s: &Snapshot) {
            let t: Vec<String> = s.targets.iter().map(|t| format!("{}={:?}/{:.0}%", t.target.role, t.last.map(|r| r.round()), t.stats.loss)).collect();
            println!("{:?} {} | {:?} | {}", s.level, s.text, s.traffic.map(|(r, t)| (r.round(), t.round())), t.join(" "));
        }
        fn notify(&self, n: &Notice) {
            println!("NOTIFY {}: {}", n.title, n.body);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "hits the real network"]
    async fn live_probe() {
        let mon = Arc::new(Monitor::new(Store::open(std::path::Path::new(":memory:")).unwrap()));
        let sink: Arc<dyn Sink> = Arc::new(Print);
        tokio::spawn(ping_loop(mon.clone(), sink.clone()));
        tokio::spawn(trace_loop(mon.clone(), sink));
        tokio::time::sleep(Duration::from_secs(25)).await;
        let snap = mon.state.lock().unwrap().snapshot(now_ms(), &mon.lookup);
        println!("{}", serde_json::to_string_pretty(&snap.routes).unwrap());
        for e in mon.store.events(20) {
            println!("EVENT {} {} {}", e.level, e.kind, e.message);
        }
    }

    #[test]
    fn neighbour_loss_notifies_only_for_strong_links() {
        let n = |asn, power| Neighbour { asn, kind: "left".into(), power, name: Some(format!("N{asn}")) };
        let prev = vec![n(35320, 257), n(48648, 1), n(9002, 40)];
        let (ev, notice) = neighbour_changes(&prev, &[n(35320, 257), n(9002, 40), n(8772, 1)], 49223, 0);
        assert!(ev.is_empty() && notice.is_none(), "weak links come and go silently");
        let (ev, notice) = neighbour_changes(&prev, &[n(35320, 257), n(9002, 40), n(3326, 12)], 49223, 0);
        assert_eq!(ev.len(), 1);
        assert!(notice.is_none());
        let (_, notice) = neighbour_changes(&prev, &[n(35320, 257)], 49223, 0);
        assert_eq!(notice.unwrap().body, "AS49223 no longer peers with AS9002 N9002");
        assert!(neighbour_changes(&[], &prev, 49223, 0).0.is_empty());
    }

    #[test]
    fn durations() {
        assert_eq!(fmt_duration(42_000), "42s");
        assert_eq!(fmt_duration(192_000), "3m 12s");
        assert_eq!(fmt_duration(3_900_000), "1h 5m");
    }
}
