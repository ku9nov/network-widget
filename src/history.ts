import { api, clock, esc, networkName, Neighbour, Neighbours, RouteRecord } from "./api";
import { AsnTip, bindAsnTooltips } from "./routes";

type Hop = RouteRecord["hops"][number];

function isSubseq(short: string[], long: string[]): boolean {
  let i = 0;
  for (const s of short) {
    while (i < long.length && long[i] !== s) i++;
    if (i++ >= long.length) return false;
  }
  return true;
}

function samePath(a: string[] | null, b: string[] | null): boolean {
  if (!a || !b) return true;
  return isSubseq(a, b) || isSubseq(b, a);
}

function sourceLabel(s: string | null): string {
  return s ?? "live trace";
}

function hopTip(h: Hop): AsnTip {
  const i = h.info;
  const rows: [string, string][] = [
    ["Address", h.ip ?? "*"],
    ["Network", i?.ix ? `${i.ix} (exchange point)` : (i?.holder ?? networkName(i, h.ip))],
  ];
  if (i?.asn) rows.push([i.ix ? "Peer AS" : "AS", `AS${i.asn}`]);
  if (i?.prefix) rows.push(["Prefix", i.prefix]);
  if (h.rtt != null) rows.push(["Trace RTT", `${h.rtt.toFixed(1)} ms`]);
  return { rows, asn: i?.scope === "public" ? (i.asn ?? null) : null };
}

export function routeHistoryCard(card: HTMLElement) {
  card.innerHTML = `
    <div class="card-head">
      <h2>Route history</h2>
      <div class="tabs">
        <button data-dest="cloudflare" class="on">to 1.1.1.1</button>
        <button data-dest="google">to 8.8.8.8</button>
      </div>
      <span class="muted">a new entry is saved whenever the path changes; pick one to compare with the latest</span>
    </div>
    <div class="hist">
      <ul class="hist-list"></ul>
      <div class="hist-compare"></div>
    </div>`;
  const list = card.querySelector<HTMLUListElement>(".hist-list")!;
  const cmp = card.querySelector<HTMLDivElement>(".hist-compare")!;
  let dest = "cloudflare";
  let recs: RouteRecord[] = [];
  let sel = -1;
  let picked = false;
  const tips = new Map<string, AsnTip>();
  bindAsnTooltips(cmp, (k) => tips.get(k));

  card.querySelectorAll<HTMLButtonElement>(".tabs button").forEach((b) =>
    b.addEventListener("click", () => {
      dest = b.dataset.dest!;
      card.querySelectorAll(".tabs button").forEach((x) => x.classList.toggle("on", x === b));
      picked = false;
      refresh();
    }),
  );
  list.addEventListener("click", (e) => {
    const li = (e.target as HTMLElement).closest<HTMLLIElement>("li[data-i]");
    if (!li) return;
    sel = Number(li.dataset.i);
    picked = true;
    render();
  });

  async function refresh() {
    recs = await api.routeHistory(dest);
    if (!picked || sel >= recs.length - 1) {
      const latest = recs[recs.length - 1]?.as_path ?? null;
      const diff = [...recs.keys()].reverse().find((i) => i < recs.length - 1 && !samePath(recs[i].as_path, latest));
      sel = diff ?? 0;
    }
    render();
  }

  function render() {
    if (!recs.length) {
      list.innerHTML = `<li class="muted">No routes saved yet</li>`;
      cmp.innerHTML = "";
      return;
    }
    list.innerHTML = recs
      .map((r, i) => {
        const changed = i > 0 && !samePath(recs[i - 1].as_path, r.as_path);
        const path = r.as_path ? r.as_path.join(" › ") : "resolving…";
        return `<li data-i="${i}" class="${i === sel ? "on" : ""} ${i === recs.length - 1 ? "latest" : ""}">
          <div class="hist-meta"><span class="mono">${clock(r.ts, true)}</span>
            <span class="muted">${esc(sourceLabel(r.source))}</span>
            ${changed ? `<span class="badge chg"><i class="dot"></i>AS path changed</span>` : ""}
            ${i === recs.length - 1 ? `<span class="badge">latest</span>` : ""}</div>
          <div class="hist-path">${esc(path)}</div>
        </li>`;
      })
      .reverse()
      .join("");
    const latest = recs[recs.length - 1];
    const then = recs[sel];
    tips.clear();
    if (!then || then === latest) {
      cmp.innerHTML = `<div class="muted pad">Only one route saved so far. Changes will appear here.</div>`;
      return;
    }
    const thenIps = new Set(then.hops.map((h) => h.ip).filter(Boolean));
    const nowIps = new Set(latest.hops.map((h) => h.ip).filter(Boolean));
    cmp.innerHTML = `<div class="two">
      ${side("then", then, nowIps)}
      ${side("now", latest, thenIps)}
    </div>
    <div class="muted hist-legend"><span class="swatch diff"></span> address not on the other route</div>`;
  }

  function side(name: string, r: RouteRecord, other: Set<string | null>): string {
    const rows = r.hops
      .map((h, i) => {
        const key = `${name}:${i}`;
        tips.set(key, hopTip(h));
        const diff = h.ip && !other.has(h.ip);
        return `<tr data-tip="${key}" class="${diff ? "diff" : ""} ${h.ip ? "" : "silent"}">
          <td class="num muted">${h.ttl}</td><td class="mono">${h.ip ?? "*"}</td>
          <td>${esc(networkName(h.info, h.ip))}</td></tr>`;
      })
      .join("");
    const title = name === "then" ? "Then" : "Latest";
    return `<div><div class="hist-side-head"><b>${title}</b> · ${clock(r.ts, true)} · <span class="muted">${esc(sourceLabel(r.source))}</span></div>
      <table class="route compact"><thead><tr><th class="num">#</th><th>Address</th><th>Network</th></tr></thead><tbody>${rows}</tbody></table></div>`;
  }

  return { refresh };
}

const KIND: Record<string, string> = { left: "upstream side", right: "downstream side", uncertain: "unclear" };
const WEAK = 5;

export function neighboursCard(card: HTMLElement) {
  card.innerHTML = `
    <div class="card-head"><h2>Provider's BGP neighbours</h2><span class="nb-sub muted"></span></div>
    <p class="explain">A traceroute shows only the one path used to reach a single destination. These are all the networks your
    provider exchanges routes with, i.e. its possible ways out. <b>Strength</b> is how many RIPE route collectors see the link:
    the bigger it is, the more of the internet reaches your provider through that neighbour. Links below ${WEAK} are a weak
    observation: they come and go with a few observers' own routing, so they are greyed out and don't raise events.</p>
    <div class="nb-body"></div>`;
  const body = card.querySelector<HTMLDivElement>(".nb-body")!;
  let data: Neighbours | null = null;
  let base = 0;
  const tips = new Map<string, AsnTip>();
  bindAsnTooltips(body, (k) => tips.get(k));

  body.addEventListener("change", (e) => {
    const s = e.target as HTMLSelectElement;
    if (s.matches("select")) {
      base = Number(s.value);
      render();
    }
  });

  async function refresh() {
    data = await api.neighbours();
    render();
  }

  function render() {
    const sub = card.querySelector(".nb-sub")!;
    if (!data || !data.snapshots.length) {
      sub.textContent = "";
      body.innerHTML = `<div class="muted pad">Waiting for the provider to be identified…</div>`;
      return;
    }
    sub.textContent = `AS${data.asn} ${data.holder ?? ""}`;
    const snaps = data.snapshots;
    const now = snaps[snaps.length - 1];
    if (base >= snaps.length - 1) base = 0;
    const then = snaps.length > 1 ? snaps[base] : null;
    const byAsn = new Map<number, { now?: Neighbour; then?: Neighbour }>();
    for (const n of now.list) byAsn.set(n.asn, { now: n });
    for (const n of then?.list ?? []) byAsn.set(n.asn, { ...byAsn.get(n.asn), then: n });
    const strength = (v: { now?: Neighbour; then?: Neighbour }) => Math.max(v.now?.power ?? 0, v.then?.power ?? 0);
    const isWeak = (v: { now?: Neighbour; then?: Neighbour }) => strength(v) < WEAK;
    const rows = [...byAsn.entries()].sort(
      (a, b) =>
        Number(isWeak(a[1])) - Number(isWeak(b[1])) ||
        (b[1].now?.power ?? -1) - (a[1].now?.power ?? -1) ||
        (b[1].then?.power ?? 0) - (a[1].then?.power ?? 0),
    );
    const max = Math.max(1, ...rows.map(([, v]) => Math.max(v.now?.power ?? 0, v.then?.power ?? 0)));
    tips.clear();
    const tr = rows
      .map(([asn, v]) => {
        const n = v.now ?? v.then!;
        const key = String(asn);
        tips.set(key, {
          rows: [
            ["AS", `AS${asn}`],
            ["Network", n.name ?? "unknown"],
            ["Link", isWeak(v) ? `${KIND[n.kind] ?? n.kind}, weak observation` : (KIND[n.kind] ?? n.kind)],
            ["Strength now", v.now ? String(v.now.power) : "gone"],
          ],
          asn,
        });
        const weak = isWeak(v);
        let change = "";
        let cls = weak ? "weak" : "";
        if (then && !v.then) [change, cls] = ["new", weak ? "weak" : "chg-new"];
        else if (then && !v.now) [change, cls] = ["gone", weak ? "weak" : "chg-gone"];
        else if (then && v.now && v.then && v.now.power !== v.then.power) {
          const d = v.now.power - v.then.power;
          change = d > 0 ? `+${d}` : `−${-d}`;
        }
        return `<tr data-tip="${key}" class="${cls}">
          <td class="mono">AS${asn}</td><td>${esc(n.name ?? "…")}</td><td class="muted">${weak ? "weak observation" : (KIND[n.kind] ?? n.kind)}</td>
          ${then ? `<td class="num">${v.then?.power ?? "—"}</td>` : ""}
          <td class="num">${v.now?.power ?? "—"}</td>
          <td><div class="meter"><span style="width:${((v.now?.power ?? 0) / max) * 100}%"></span></div></td>
          ${then ? `<td class="num ${cls}">${change}</td>` : ""}
        </tr>`;
      })
      .join("");
    const pick = then
      ? `<label class="muted">Compare with
          <select>${snaps
            .slice(0, -1)
            .map((s, i) => `<option value="${i}" ${i === base ? "selected" : ""}>${clock(s.ts, true)} · ${esc(s.source ?? "live")}</option>`)
            .join("")}</select></label>`
      : `<span class="muted">One snapshot so far, taken ${clock(now.ts, true)}. A new one is saved daily or when the set changes.</span>`;
    body.innerHTML = `<div class="nb-pick">${pick}</div>
      <table class="route"><thead><tr><th>AS</th><th>Network</th><th>Link</th>
        ${then ? `<th class="num">${clock(then.ts, true)}</th>` : ""}<th class="num">Now</th><th>Strength</th>${then ? `<th class="num">Change</th>` : ""}
      </tr></thead><tbody>${tr}</tbody></table>`;
  }

  return { refresh };
}
