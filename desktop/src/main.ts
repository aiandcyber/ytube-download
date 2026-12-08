import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import { mountAgentPanel } from "./agentPanel";

type DownloadResult = { path: string; message: string };
type AuthInfo = { signed_in: boolean; email: string | null; access_token?: string | null };
type SizeEstimate = { bytes: number; label: string; approximate: boolean };

const VIDEO_QUALITIES = [
  { id: "360", label: "360p" },
  { id: "480", label: "480p" },
  { id: "720", label: "720p" },
  { id: "1080", label: "1080p" },
  { id: "best", label: "Best available" },
];

const AUDIO_QUALITIES = [
  { id: "128", label: "128 kbps" },
  { id: "192", label: "192 kbps" },
  { id: "256", label: "256 kbps" },
  { id: "320", label: "320 kbps" },
];

let audioOnly = false;
let busy = false;
let estimateTimer: number | undefined;
let estimateSeq = 0;
const SAVE_KEY = "ytube-save-dir";

function setStatus(text: string, kind: "ok" | "err" | "" = "") {
  const el = document.querySelector("#status");
  if (!el) return;
  el.textContent = text;
  el.className = `status${kind ? ` ${kind}` : ""}`;
}

function setEstimate(text: string, kind: "ready" | "err" | "" = "") {
  const el = document.querySelector("#size-estimate");
  if (!el) return;
  el.textContent = text;
  el.className = `estimate${kind ? ` ${kind}` : ""}`;
}

function fillQuality() {
  const select = document.querySelector<HTMLSelectElement>("#quality");
  const label = document.querySelector("#quality-label");
  if (!select) return;
  const options = audioOnly ? AUDIO_QUALITIES : VIDEO_QUALITIES;
  const preferred = audioOnly ? "192" : "720";
  select.innerHTML = options
    .map((o) => `<option value="${o.id}"${o.id === preferred ? " selected" : ""}>${o.label}</option>`)
    .join("");
  if (label) label.textContent = audioOnly ? "Audio quality" : "Video quality";
}

function setBusy(next: boolean) {
  busy = next;
  const run = document.querySelector<HTMLButtonElement>("#run");
  const cancel = document.querySelector<HTMLButtonElement>("#cancel");
  if (run) {
    run.disabled = next;
    run.textContent = next ? "Downloading…" : "Download";
  }
  cancel?.classList.toggle("hidden", !next);
}

function renderAuth(info: AuthInfo) {
  const label = document.querySelector("#account-label");
  const btn = document.querySelector<HTMLButtonElement>("#auth-btn");
  if (label) {
    label.textContent = info.signed_in ? info.email || "Signed in" : "Not signed in";
  }
  if (btn) btn.textContent = info.signed_in ? "Sign out" : "Sign in";
}

const TOOLS_API = (import.meta.env.VITE_TOOLS_API_BASE as string | undefined)?.replace(/\/$/, "")
  || "https://api.tools.ai-forall.org";

async function refreshAuth() {
  try {
    renderAuth(await invoke<AuthInfo>("get_auth"));
  } catch {
    renderAuth({ signed_in: false, email: null });
  }
}

async function restoreSession() {
  try {
    renderAuth(await invoke<AuthInfo>("restore_session"));
  } catch {
    await refreshAuth();
  }
}

async function loadContactFromServer() {
  const emailEl = document.querySelector<HTMLAnchorElement>("#contact-email");
  const webEl = document.querySelector<HTMLAnchorElement>("#contact-website");
  if (!emailEl || !webEl) return;
  try {
    const res = await fetch(`${TOOLS_API}/api/desktop/contact`);
    if (!res.ok) throw new Error(String(res.status));
    const data = (await res.json()) as { email?: string; website_url?: string };
    const email = (data.email || "").trim();
    const website = (data.website_url || "").trim();
    if (email) {
      emailEl.href = `mailto:${email}`;
      emailEl.textContent = email;
    }
    if (website) {
      webEl.href = website;
      webEl.textContent = website;
    }
  } catch {
    emailEl.textContent = "Unavailable";
    webEl.textContent = "Unavailable";
  }
}

async function toggleAuth() {
  const btn = document.querySelector<HTMLButtonElement>("#auth-btn");
  if (btn) btn.disabled = true;
  setStatus("");
  try {
    const current = await invoke<AuthInfo>("get_auth");
    const info = current.signed_in
      ? await invoke<AuthInfo>("sign_out")
      : await invoke<AuthInfo>("sign_in");
    renderAuth(info);
    if (info.signed_in) setStatus("Signed in.", "ok");
  } catch (err) {
    setStatus(String(err), "err");
  } finally {
    if (btn) btn.disabled = false;
  }
}

async function pickFolder() {
  try {
    const selected = await open({ directory: true, multiple: false });
    if (typeof selected === "string" && selected) {
      const input = document.querySelector<HTMLInputElement>("#save-dir");
      if (input) input.value = selected;
      localStorage.setItem(SAVE_KEY, selected);
    }
  } catch (err) {
    setStatus(String(err), "err");
  }
}

function scheduleEstimate() {
  window.clearTimeout(estimateTimer);
  estimateTimer = window.setTimeout(() => {
    void refreshEstimate();
  }, 550);
}

async function refreshEstimate() {
  const input = document.querySelector<HTMLInputElement>("#url");
  const quality = document.querySelector<HTMLSelectElement>("#quality");
  const url = (input?.value || "").trim();
  if (!url) {
    setEstimate("");
    return;
  }
  if (!url.includes("youtube.com") && !url.includes("youtu.be")) {
    setEstimate("Paste a valid YouTube link to estimate size.", "err");
    return;
  }

  const seq = ++estimateSeq;
  setEstimate("Estimating file size…");
  try {
    const result = await invoke<SizeEstimate>("estimate_download_size", {
      url,
      audioOnly,
      quality: quality?.value || (audioOnly ? "192" : "720"),
    });
    if (seq !== estimateSeq) return;
    setEstimate(`Estimated size: ${result.label}`, "ready");
  } catch (err) {
    if (seq !== estimateSeq) return;
    const msg = String(err);
    setEstimate(msg.split("\n")[0] || "Size estimate unavailable.", "err");
  }
}

type ToolsStatus = { ready: boolean; message: string };
type ProgressEvent = { phase: string; percent: number | null; detail: string };

const STEP_ORDER = ["preparing", "downloading", "merging", "saving"] as const;

function showProgress(on: boolean) {
  document.querySelector("#progress-panel")?.classList.toggle("hidden", !on);
}

function setProgressUI(ev: ProgressEvent) {
  showProgress(true);
  const phaseEl = document.querySelector("#progress-phase");
  const fill = document.querySelector<HTMLElement>("#progress-fill");
  const bar = document.querySelector("#progress-bar");
  const pctEl = document.querySelector("#progress-pct");
  const detailEl = document.querySelector("#progress-detail");
  if (phaseEl) phaseEl.textContent = ev.detail || ev.phase;
  if (detailEl) detailEl.textContent = "";
  const pct = ev.percent == null ? null : Math.max(0, Math.min(100, ev.percent));
  if (fill) fill.style.width = pct == null ? "15%" : `${pct}%`;
  if (bar) bar.setAttribute("aria-valuenow", pct == null ? "0" : String(Math.round(pct)));
  if (pctEl) pctEl.textContent = pct == null ? "" : `${Math.round(pct)}%`;

  let active = ev.phase;
  if (active === "done") active = "saving";
  if (active === "error") active = "";
  const activeIdx = STEP_ORDER.indexOf(active as (typeof STEP_ORDER)[number]);
  document.querySelectorAll<HTMLElement>(".progress-steps li").forEach((li) => {
    const step = li.dataset.step || "";
    const idx = STEP_ORDER.indexOf(step as (typeof STEP_ORDER)[number]);
    li.classList.remove("active", "done");
    if (activeIdx >= 0 && idx >= 0 && idx < activeIdx) li.classList.add("done");
    if (step === active) li.classList.add("active");
    if (ev.phase === "done" && step === "saving") {
      li.classList.remove("active");
      li.classList.add("done");
    }
  });
}

async function prepareTools(showStatus: boolean) {
  if (showStatus) {
    setProgressUI({ phase: "preparing", percent: 5, detail: "Preparing download tools…" });
    setStatus("Preparing download tools…");
  }
  try {
    const status = await invoke<ToolsStatus>("ensure_download_tools");
    if (showStatus && status.message && status.message !== "Ready.") {
      setStatus(status.message, "ok");
    }
    return true;
  } catch (err) {
    setStatus(String(err), "err");
    showProgress(false);
    return false;
  }
}

async function runDownload() {
  if (busy) return;
  const input = document.querySelector<HTMLInputElement>("#url");
  const quality = document.querySelector<HTMLSelectElement>("#quality");
  const saveDir = document.querySelector<HTMLInputElement>("#save-dir");
  const url = (input?.value || "").trim();
  if (!url) {
    setStatus("Paste a YouTube link.", "err");
    return;
  }
  setBusy(true);
  setStatus("");
  setProgressUI({ phase: "preparing", percent: 2, detail: "Preparing download tools…" });
  try {
    const ok = await prepareTools(false);
    if (!ok) return;
    setProgressUI({
      phase: "downloading",
      percent: 5,
      detail: audioOnly ? "Downloading audio…" : "Downloading video…",
    });
    const result = await invoke<DownloadResult>("download_youtube", {
      url,
      audioOnly,
      quality: quality?.value || (audioOnly ? "192" : "720"),
      saveDir: saveDir?.value?.trim() || null,
    });
    setProgressUI({ phase: "done", percent: 100, detail: result.message });
    setStatus(`${result.message}\n${result.path}`, "ok");
  } catch (err) {
    const msg = String(err);
    setStatus(msg, msg.toLowerCase().includes("cancel") ? "" : "err");
    showProgress(false);
  } finally {
    setBusy(false);
  }
}

async function cancelDownload() {
  try {
    await invoke("cancel_download");
    setStatus("Cancelling…");
  } catch (err) {
    setStatus(String(err), "err");
  }
}

window.addEventListener("DOMContentLoaded", () => {
  const mp4 = document.querySelector("#mode-mp4");
  const mp3 = document.querySelector("#mode-mp3");
  const saved = localStorage.getItem(SAVE_KEY);
  const saveInput = document.querySelector<HTMLInputElement>("#save-dir");
  if (saved && saveInput) saveInput.value = saved;

  fillQuality();
  mp4?.addEventListener("click", () => {
    audioOnly = false;
    mp4.classList.add("on");
    mp3?.classList.remove("on");
    fillQuality();
    scheduleEstimate();
  });
  mp3?.addEventListener("click", () => {
    audioOnly = true;
    mp3.classList.add("on");
    mp4?.classList.remove("on");
    fillQuality();
    scheduleEstimate();
  });
  document.querySelector("#quality")?.addEventListener("change", () => scheduleEstimate());
  document.querySelector("#url")?.addEventListener("input", () => scheduleEstimate());
  document.querySelector("#run")?.addEventListener("click", () => void runDownload());
  document.querySelector("#cancel")?.addEventListener("click", () => void cancelDownload());
  document.querySelector("#pick-folder")?.addEventListener("click", () => void pickFolder());
  document.querySelector("#auth-btn")?.addEventListener("click", () => void toggleAuth());

  const mainView = document.querySelector("#view-main");
  const contactView = document.querySelector("#view-contact");
  const showContact = (on: boolean) => {
    mainView?.classList.toggle("hidden", on);
    contactView?.classList.toggle("hidden", !on);
    if (contactView instanceof HTMLElement) contactView.hidden = !on;
  };
  document.querySelector("#contact-btn")?.addEventListener("click", () => showContact(true));
  document.querySelector("#contact-back")?.addEventListener("click", () => showContact(false));

  const agentMount = document.querySelector<HTMLElement>("#agent-root");
  if (agentMount) {
    mountAgentPanel({
      mount: agentMount,
      productHint: "YouTube Download desktop app (Windows/Mac)",
      getAccessToken: async () => {
        try {
          const info = await invoke<AuthInfo>("get_auth");
          return info.access_token || null;
        } catch {
          return null;
        }
      },
    });
  }

  void listen<ProgressEvent>("download-progress", (event) => {
    setProgressUI(event.payload);
  });

  void restoreSession();
  void loadContactFromServer();
  void prepareTools(true).then((ok) => {
    if (ok) {
      setStatus("");
      showProgress(false);
    }
  });
});
