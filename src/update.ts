import { listen } from "@tauri-apps/api/event";
import { api, UpdateView } from "./api";

// Server-provided text (version, changelog) only ever goes through textContent.
export async function updateBox(el: HTMLElement) {
  el.innerHTML = `
    <div class="update-head"><b class="update-title"></b><span class="update-crit" hidden>Critical</span></div>
    <div class="update-log"></div>
    <div class="bar"><i></i></div>
    <div class="update-foot">
      <span class="muted update-state"></span>
      <button class="btn primary" id="update-restart" hidden>Restart and update</button>
    </div>`;
  const $ = <T extends HTMLElement>(s: string) => el.querySelector<T>(s)!;
  const button = $<HTMLButtonElement>("#update-restart");
  button.addEventListener("click", async () => {
    button.disabled = true;
    $(".update-state").textContent = "Installing…";
    try {
      await api.installUpdate();
    } catch (e) {
      $(".update-state").textContent = `Install failed: ${String(e)}`;
      button.disabled = false;
    }
  });

  function render(u: UpdateView | null) {
    el.hidden = !u;
    if (!u) return;
    $(".update-title").textContent = `Update available: ${u.version}`;
    $(".update-crit").hidden = !u.critical;
    $(".update-log").textContent = u.changelog;
    $(".update-log").hidden = !u.changelog;
    const pct = u.ready ? 100 : u.total ? Math.min(100, (100 * u.received) / u.total) : 0;
    $<HTMLElement>(".bar i").style.width = `${pct}%`;
    $(".bar").hidden = !!u.error;
    button.hidden = !u.ready || !!u.error;
    $(".update-state").textContent = u.error
      ? `Update failed: ${u.error}. Nothing was installed.`
      : u.ready
        ? "Downloaded and verified."
        : `Downloading… ${Math.round(pct)}%`;
  }

  render(await api.update());
  await listen<UpdateView>("update", (e) => render(e.payload));
}

export async function settingsCard(el: HTMLElement) {
  const s = await api.settings();
  el.hidden = !s.updates;
  if (!s.updates) return;
  el.innerHTML = `
    <div class="card-head"><h2>Settings</h2></div>
    <label class="toggle">
      <input type="checkbox" id="telemetry" />
      <span>Send anonymous usage statistics and error reports
        <span class="muted hint">A random ID for this installation, the app version, platform and update channel.
        Nothing this app measures about your network is ever sent. When off, update checks still run, but this
        Mac is left out of staged rollouts and only gets updates released to everyone.</span>
      </span>
    </label>`;
  const box = el.querySelector<HTMLInputElement>("#telemetry")!;
  box.checked = s.telemetry;
  box.addEventListener("change", () => api.setTelemetry(box.checked));
}
