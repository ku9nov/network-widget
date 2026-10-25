import { getCurrentWindow } from "@tauri-apps/api/window";
import { dashboard } from "./dashboard";
import { panel } from "./panel";

const root = document.getElementById("app")!;
const label = getCurrentWindow().label;
document.body.dataset.view = label;
(label === "panel" ? panel(root) : dashboard(root)).catch((e) => {
  root.innerHTML = `<pre class="pad">${String(e)}</pre>`;
});
