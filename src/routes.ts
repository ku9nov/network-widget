import { api, ago, esc, Ioda, lossClass, ms, networkName, pct, RouteSnap, HopSnap, ROLE_HELP, TargetSnap } from "./api";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import { sparkline } from "./chart";

const iodaCache = new Map<number, Promise<Ioda>>();
let hopIndex = new Map<string, HopSnap>();
let tip: HTMLDivElement | null = null;

export function routeTable(r: RouteSnap, compact: boolean): string {
  for (const h of r.hops) hopIndex.set(`${r.dest}:${h.ttl}`, h);
  const rows = r.hops
    .map((h) => {
      const net = networkName(h.info, h.ip);
      const asn = h.info?.asn && !h.info.ix ? `AS${h.info.asn}` : "";
      const lc = lossClass(h.eff_loss);
      const avg = h.stats?.avg ?? null;
      const cells = compact
        ? `<td class="num muted">${h.ttl}</td>
           <td><div class="net">${esc(net)}</div><div class="sub mono">${h.ip ?? "*"}</div></td>
           <td class="num">${ms(avg)}</td>
           <td class="num ${lc}">${h.ip ? pct(h.eff_loss) : ""}</td>`
        : `<td class="num muted">${h.ttl}</td>
           <td class="mono">${h.ip ?? "*"}</td>
           <td><span class="net">${esc(net)}</span> <span class="muted">${asn}</span></td>
           <td class="num">${ms(h.last)}</td>
           <td class="num">${ms(avg)}</td>
           <td class="num">${ms(h.stats?.jitter)}</td>
           <td class="num muted">${h.ip ? pct(h.stats?.loss) : ""}</td>
           <td class="num ${lc}">${h.ip ? pct(h.eff_loss) : ""}</td>`;
      return `<tr data-hop="${r.dest}:${h.ttl}" class="${h.ip ? "" : "silent"} ${lc}">${cells}</tr>`;
    })
    .join("");
  const head = compact
    ? `<tr><th class="num">#</th><th>Network</th><th class="num">Avg</th><th class="num">Loss</th></tr>`
    : `<tr><th class="num">#</th><th>Address</th><th>Network</th><th class="num">Last</th><th class="num">Avg 60s</th><th class="num">Jitter</th><th class="num">Ping loss</th><th class="num">Real loss</th></tr>`;
  const status = r.error
    ? `<div class="route-note bad">${esc(r.error)}</div>`
    : !r.reached && r.hops.length
      ? `<div class="route-note warn">Trace did not reach ${r.ip}</div>`
      : "";
  return `${status}<table class="route ${compact ? "compact" : ""}"><thead>${head}</thead><tbody>${rows}</tbody></table>
    <div class="route-foot muted">traced ${ago(r.ts)} · hover a hop for details</div>`;
}

export function resetHopIndex() {
  hopIndex = new Map();
}

export function bindHopTooltips(root: HTMLElement) {
  bindTooltips(root, "tr[data-hop]", (row, still) => {
    const hop = hopIndex.get(row.dataset.hop!);
    if (!hop?.ip) return false;
    renderHopTip(hop, still);
    return true;
  });
}

export function targetTip(t: TargetSnap, linkNote: string | null): AsnTip {
  const st = t.stats;
  const i = t.info;
  const rows: [string, string][] = [
    ["Target", t.label],
    ["Address", t.ip],
  ];
  if (i?.holder) rows.push(["Network", `${i.holder}${i.asn ? ` (AS${i.asn})` : ""}`]);
  rows.push(
    ["Last / avg", `${ms(t.last)} / ${ms(st.avg)}`],
    ["Min / max", `${ms(st.min)} / ${ms(st.max)}`],
    ["Jitter", ms(st.jitter)],
    ["Loss, 60 s", `${pct(st.loss)} of ${st.sent}`],
  );
  const note = [ROLE_HELP[t.role], t.role === "gateway" ? linkNote : null].filter(Boolean).join(" ");
  return { rows, note, asn: i?.scope === "public" ? (i.asn ?? null) : null };
}

export interface AsnTip {
  rows: [string, string][];
  asn: number | null;
  note?: string;
}

// Rows carry data-tip=<key>; lookup(key) supplies what to show.
export function bindAsnTooltips(root: HTMLElement, lookup: (key: string) => AsnTip | undefined) {
  bindTooltips(root, "[data-tip]", (row, still) => {
    const t = lookup(row.dataset.tip!);
    if (!t) return false;
    fillTip(t.rows, t.note ?? "", t.asn, still);
    return true;
  });
}

let currentKey: string | null = null;
let pinned = false;
let hideTimer = 0;
let copyText = "";

function ensureTip(): HTMLDivElement {
  if (tip) return tip;
  const t = document.createElement("div");
  t.className = "hop-tip";
  t.hidden = true;
  document.body.appendChild(t);
  t.addEventListener("mouseenter", () => clearTimeout(hideTimer));
  t.addEventListener("mouseleave", () => scheduleHide());
  t.addEventListener("click", (e) => {
    const b = (e.target as HTMLElement).closest<HTMLButtonElement>("button[data-act]");
    if (!b) return;
    if (b.dataset.act === "close") return hideNow();
    copy(copyText).then(
      () => (b.textContent = "Copied"),
      () => (b.textContent = "Copy failed"),
    );
  });
  document.addEventListener("keydown", (e) => e.key === "Escape" && hideNow());
  document.addEventListener("scroll", () => !pinned && hideNow(), true);
  document.addEventListener("mousedown", (e) => {
    const el = e.target as HTMLElement;
    if (pinned && !t.contains(el) && !el.closest("[data-hop],[data-tip]")) hideNow();
  });
  tip = t;
  return t;
}

// Through the clipboard plugin: WKWebView's navigator.clipboard depends on gesture rules.
function copy(text: string) {
  return writeText(text);
}

function hideNow() {
  clearTimeout(hideTimer);
  pinned = false;
  currentKey = null;
  if (tip) tip.hidden = true;
}

function scheduleHide() {
  if (pinned) return;
  clearTimeout(hideTimer);
  hideTimer = window.setTimeout(hideNow, 250);
}

// Hover shows the details; moving into the popup keeps it open so text can be selected,
// and a click on the row pins it until Esc or a click elsewhere.
function bindTooltips(root: HTMLElement, selector: string, render: (row: HTMLElement, still: () => boolean) => boolean) {
  const t = ensureTip();
  const keyOf = (row: HTMLElement) => `${selector}|${row.dataset.hop ?? row.dataset.tip}`;
  const show = (row: HTMLElement) => {
    const key = keyOf(row);
    clearTimeout(hideTimer);
    if (key === currentKey && !t.hidden) return;
    currentKey = key;
    if (!render(row, () => currentKey === key)) return hideNow();
    t.classList.toggle("pinned", pinned);
    place(row);
  };
  root.addEventListener("mouseover", (e) => {
    const row = (e.target as HTMLElement).closest<HTMLElement>(selector);
    if (row && !pinned) show(row);
  });
  root.addEventListener("mouseout", (e) => {
    const to = (e as MouseEvent).relatedTarget as HTMLElement | null;
    if (!to?.closest(selector) && !t.contains(to)) scheduleHide();
  });
  root.addEventListener("click", (e) => {
    const row = (e.target as HTMLElement).closest<HTMLElement>(selector);
    if (!row) return;
    if (pinned && keyOf(row) === currentKey) return hideNow();
    pinned = false;
    currentKey = null;
    show(row);
    pinned = !t.hidden;
    t.classList.toggle("pinned", pinned);
  });
}

function place(row: HTMLElement) {
  const r = row.getBoundingClientRect();
  const t = tip!;
  t.hidden = false;
  const w = t.offsetWidth;
  const h = t.offsetHeight;
  let left = r.left + 24;
  if (left + w > window.innerWidth - 8) left = window.innerWidth - w - 8;
  let top = r.bottom + 2;
  if (top + h > window.innerHeight - 8) top = Math.max(8, r.top - h - 2);
  t.style.left = `${Math.max(8, left)}px`;
  t.style.top = `${top}px`;
}

function renderHopTip(h: HopSnap, still: () => boolean) {
  const i = h.info;
  const st = h.stats;
  const raw = st?.loss ?? null;
  const limited = raw != null && h.eff_loss != null && raw - h.eff_loss >= 5;
  const rows: [string, string][] = [
    ["Address", h.ip!],
    ["Network", i?.ix ? `${i.ix} (exchange point)` : (i?.holder ?? networkName(i, h.ip))],
  ];
  if (i?.asn) rows.push([i.ix ? "Peer AS" : "AS", `AS${i.asn}${i.ix && i.holder ? ` ${i.holder}` : ""}`]);
  if (i?.prefix) rows.push(["Prefix", i.prefix]);
  rows.push(
    ["Last / avg", `${ms(h.last)} / ${ms(st?.avg)}`],
    ["Min / max", `${ms(st?.min)} / ${ms(st?.max)}`],
    ["Ping loss", `${pct(raw)} of ${st?.sent ?? 0}`],
    ["Real loss", pct(h.eff_loss)],
  );
  const note = limited
    ? "Loss here does not continue to later hops: this router just deprioritizes ping replies to itself. Traffic through it is fine."
    : "";
  fillTip(rows, note, i?.scope === "public" ? (i.asn ?? null) : null, still);
}

function fillTip(rows: [string, string][], note: string, asn: number | null, still: () => boolean) {
  const n = note ? `<div class="tip-note">${esc(note)}</div>` : "";
  copyText = [...rows.map(([k, v]) => `${k}: ${v}`), ...(note ? [note] : [])].join("\n");
  tip!.innerHTML = `<div class="tip-bar"><span class="muted tip-hint"></span>
      <button data-act="copy">Copy</button><button data-act="close" aria-label="Close">×</button></div>
    <dl>${rows.map(([k, v]) => `<dt>${k}</dt><dd>${esc(v)}</dd>`).join("")}</dl>${n}<div class="ioda"></div>`;
  const box = tip!.querySelector<HTMLDivElement>(".ioda")!;
  if (!asn) return;
  box.innerHTML = `<div class="muted">IODA, last 24h…</div>`;
  let p = iodaCache.get(asn);
  if (!p) {
    p = api.ioda(asn);
    iodaCache.set(asn, p);
    setTimeout(() => iodaCache.delete(asn), 5 * 60_000);
  }
  p.then((d) => {
    if (!still()) return;
    const sig = d.signals
      .map((s) => {
        const last = lastValue(s.values);
        const max = Math.max(...s.values.filter((v): v is number => v != null));
        const share = last != null && max > 0 ? `${Math.round((100 * last) / max)}% of 24h max` : "";
        return `<div class="ioda-row"><span>${s.label}<small>${IODA_UNIT[s.source] ?? ""}</small></span>
          ${sparkline(s.values, 100, 22, "--series-1")}
          <b>${last != null ? fmtCount(last) : "—"}<small>${share}</small></b></div>`;
      })
      .join("");
    const alerts = d.alerts.length
      ? `<div class="tip-note warn">${d.alerts.length} IODA alert${d.alerts.length > 1 ? "s" : ""} in 24h, last ${ago(d.alerts[d.alerts.length - 1].time * 1000)}</div>`
      : `<div class="muted">No IODA alerts in 24h</div>`;
    box.innerHTML = `<div class="ioda-title">IODA · AS${asn} · 24h</div>${sig || '<div class="muted">No signals</div>'}${alerts}
      <div class="muted ioda-foot">Raw counts. The IODA website shows normalized values by default.</div>`;
  }).catch((e) => {
    iodaCache.delete(asn);
    if (still()) box.innerHTML = `<div class="muted">IODA unavailable: ${esc(String(e))}</div>`;
  });
}

// Units as IODA's own chart legends name them.
const IODA_UNIT: Record<string, string> = {
  bgp: "visible /24s",
  "ping-slash24": "/24s up",
  "merit-nt": "source IPs",
};

function lastValue(v: (number | null)[]): number | null {
  for (let i = v.length - 1; i >= 0; i--) if (v[i] != null) return v[i];
  return null;
}

function fmtCount(v: number): string {
  return v < 10 && !Number.isInteger(v) ? v.toFixed(1) : Math.round(v).toLocaleString("en-US");
}
