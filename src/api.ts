import { invoke } from "@tauri-apps/api/core";

export type Level = "starting" | "ok" | "degraded" | "outage" | "offline";

export interface WindowStats {
  sent: number;
  recv: number;
  loss: number;
  avg: number | null;
  min: number | null;
  max: number | null;
  median: number | null;
  jitter: number | null;
}

export interface HopInfo {
  scope: string;
  asn: number | null;
  holder: string | null;
  prefix: string | null;
  ix: string | null;
}

export interface TargetSnap {
  role: Role;
  label: string;
  ip: string;
  last: number | null;
  stats: WindowStats;
  info: HopInfo | null;
}

export interface HopSnap {
  ttl: number;
  ip: string | null;
  trace_rtt: number | null;
  last: number | null;
  stats: WindowStats | null;
  eff_loss: number | null;
  info: HopInfo | null;
}

export interface RouteSnap {
  dest: string;
  ip: string;
  ts: number;
  error: string | null;
  reached: boolean;
  hops: HopSnap[];
}

export interface Snapshot {
  ts: number;
  level: Level;
  text: string;
  since: number;
  iface: string | null;
  vpn: string | null;
  link_note: string | null;
  traffic: [number, number] | null;
  baseline: number | null;
  events_rev: number;
  targets: TargetSnap[];
  dns: DnsSnap[];
  routes: RouteSnap[];
}

export type DnsRole = "dns_router" | "dns_public";
export const DNS_ROLES: DnsRole[] = ["dns_router", "dns_public"];
export const DNS_LABEL: Record<DnsRole, string> = { dns_router: "Router DNS", dns_public: "Cloudflare DNS" };

export interface DnsSnap {
  role: DnsRole;
  label: string;
  last: Sample | null;
  stats: WindowStats;
}

export type Role = "gateway" | "isp" | "cloudflare" | "google";
export const ROLES: Role[] = ["gateway", "isp", "cloudflare", "google"];
export const ROLE_LABEL: Record<Role, string> = {
  gateway: "Router",
  isp: "Provider edge",
  cloudflare: "Cloudflare 1.1.1.1",
  google: "Google 8.8.8.8",
};

export const ROLE_HELP: Record<Role, string> = {
  gateway:
    "Your router, measured from this computer, so it includes this computer's own Wi-Fi. Spikes here are local: Wi-Fi, walls or AWDL, not the provider.",
  isp: "First router of your provider. If it stops answering while your router is fine, the problem is at the provider.",
  cloudflare: "Internet reference point. If both Cloudflare and Google fail while the provider edge answers, the provider's upstream links are down.",
  google: "Second internet reference point, on a different path than Cloudflare, so one exchange point failing does not look like an outage.",
};

export interface Sample {
  ts: number;
  rtt: number | null;
}

export interface Live {
  targets: { role: Role; label: string; ip: string; data: Sample[] }[];
  dns: { role: DnsRole; label: string; data: Sample[] }[];
  traffic: [number, number, number][];
}

export interface History {
  minutes: { ts: number; role: Role | DnsRole; avg: number | null; loss: number }[];
  traffic: [number, number, number][];
  pauses: [number, number][];
}

export interface RouteRecord {
  ts: number;
  source: string | null;
  as_path: string[] | null;
  hops: { ttl: number; ip: string | null; rtt: number | null; info: HopInfo | null }[];
}

export interface Neighbour {
  asn: number;
  kind: string;
  power: number;
  name: string | null;
}

export interface Neighbours {
  asn: number;
  holder: string | null;
  snapshots: { ts: number; source: string | null; list: Neighbour[] }[];
}

export interface NetEvent {
  ts: number;
  level: "info" | "warn" | "crit";
  kind: string;
  message: string;
}

export interface IodaSignal {
  source: string;
  label: string;
  from: number;
  step: number;
  values: (number | null)[];
}

export interface Ioda {
  asn: number;
  signals: IodaSignal[];
  alerts: { time: number; source: string; level: string }[];
}

export interface UpdateView {
  version: string;
  changelog: string;
  critical: boolean;
  received: number;
  total: number | null;
  ready: boolean;
  error: string | null;
  blocked: boolean;
}

export interface Settings {
  updates: boolean;
  telemetry: boolean;
  reports: boolean;
  pending_reports: number;
}

export const api = {
  live: () => invoke<Live>("get_live"),
  history: (hours: number) => invoke<History>("get_history", { hours }),
  events: (limit: number) => invoke<NetEvent[]>("get_events", { limit }),
  routeHistory: (dest: string) => invoke<RouteRecord[]>("get_route_history", { dest }),
  neighbours: () => invoke<Neighbours | null>("get_neighbours"),
  ioda: (asn: number) => invoke<Ioda>("ioda", { asn }),
  traceNow: () => invoke<void>("trace_now"),
  openDashboard: () => invoke<void>("open_dashboard"),
  update: () => invoke<UpdateView | null>("get_update"),
  installUpdate: () => invoke<void>("install_update"),
  settings: () => invoke<Settings>("get_settings"),
  setTelemetry: (on: boolean) => invoke<void>("set_telemetry", { on }),
};

export const LEVEL_LABEL: Record<Level, string> = {
  starting: "Starting",
  ok: "Online",
  degraded: "Degraded",
  outage: "Outage",
  offline: "Offline",
};

export function ms(v: number | null | undefined): string {
  if (v == null) return "—";
  return v < 10 ? `${v.toFixed(1)} ms` : `${Math.round(v)} ms`;
}

export function pct(v: number | null | undefined): string {
  if (v == null) return "—";
  return v === 0 ? "0%" : v < 1 ? "<1%" : `${Math.round(v)}%`;
}

export function bits(v: number | null | undefined): string {
  if (v == null) return "—";
  const u = ["bit/s", "kbit/s", "Mbit/s", "Gbit/s"];
  let i = 0;
  while (v >= 1000 && i < u.length - 1) {
    v /= 1000;
    i++;
  }
  return `${v < 10 && i > 0 ? v.toFixed(1) : Math.round(v)} ${u[i]}`;
}

export function clock(ts: number, withDate = false): string {
  const d = new Date(ts);
  const t = d.toLocaleTimeString([], {
    hour: "2-digit",
    minute: "2-digit",
    second: withDate ? undefined : "2-digit",
    hourCycle: "h23",
  });
  return withDate ? `${d.toLocaleDateString([], { day: "2-digit", month: "short" })} ${t}` : t;
}

export function ago(ts: number, now = Date.now()): string {
  const s = Math.max(0, Math.round((now - ts) / 1000));
  if (s < 60) return `${s}s ago`;
  if (s < 3600) return `${Math.floor(s / 60)}m ago`;
  return `${Math.floor(s / 3600)}h ${Math.floor((s % 3600) / 60)}m ago`;
}

export function networkName(info: HopInfo | null, ip: string | null): string {
  if (!ip) return "no reply";
  if (!info) return "…";
  if (info.scope === "private") return "Local network";
  if (info.scope === "cgnat") return "Carrier NAT";
  if (info.ix) return `IX ${info.ix.split(":")[0]}`;
  if (info.holder) return info.holder.split(/[\s,]+/)[0];
  return "unknown";
}

export function esc(s: string): string {
  return s.replace(/[&<>"']/g, (c) => `&#${c.charCodeAt(0)};`);
}

export function cssVar(name: string): string {
  return getComputedStyle(document.documentElement).getPropertyValue(name).trim();
}

export function lossClass(v: number | null | undefined): string {
  if (v == null) return "";
  if (v >= 20) return "bad";
  if (v >= 2) return "warn";
  return "";
}

export function hasSelectionIn(el: HTMLElement): boolean {
  const s = window.getSelection();
  return !!s && !s.isCollapsed && !!s.anchorNode && el.contains(s.anchorNode);
}
