"use strict";

// The one-time token was consumed by the page load; drop it from the address bar.
if (location.search) history.replaceState(null, "", "/");

const $ = (sel) => document.querySelector(sel);
const viewEl = $("#view");
const actionsEl = $("#actions");

function el(tag, attrs, ...children) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (k === "onclick") node.addEventListener("click", v);
    else node.setAttribute(k, v);
  }
  for (const child of children.flat(Infinity)) {
    if (child === null || child === undefined) continue;
    node.append(child instanceof Node ? child : String(child));
  }
  return node;
}

function showCli(cli) {
  if (cli) $("#cli").textContent = cli;
}

// The view load in progress. When the panel cannot talk to muster at all
// (server gone, session expired), the failure is recorded on the load that
// sent the request, so a stale request never marks a newer view as failed.
// A failed view shows the problem instead of empty tables, which would
// wrongly read as "nothing configured".
let loadAttempt = { failure: null };
const pageId = Math.random().toString(36).slice(2);

// While the server is unreachable (restarting, laptop asleep) the panel shows
// a "Reconnecting" banner and probes with exponential backoff; once the server
// answers, the banner goes away and the current view reloads by itself. A 401
// is different: the server is up but the session is gone, so retrying cannot
// help and the message tells the user to reopen the panel.
let reconnectTimer = null;
let countdownTimer = null;
let reconnecting = false;
let reconnectDelay = 1000;
const RECONNECT_MAX = 15000;

function setConnBanner(message) {
  const banner = $("#conn");
  if (!banner) return;
  banner.hidden = !message;
  banner.textContent = message || "";
}

function stopReconnect() {
  reconnecting = false;
  if (reconnectTimer !== null) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
  if (countdownTimer !== null) {
    clearInterval(countdownTimer);
    countdownTimer = null;
  }
  setConnBanner("");
}

function scheduleNextProbe(delayMs) {
  if (countdownTimer !== null) clearInterval(countdownTimer);
  const targetTime = Date.now() + delayMs;
  const updateCountdown = () => {
    const left = Math.max(1, Math.round((targetTime - Date.now()) / 1000));
    setConnBanner(`Muster is not reachable. Retrying in ${left}s…`);
  };
  updateCountdown();
  countdownTimer = setInterval(() => {
    if (Date.now() >= targetTime) {
      clearInterval(countdownTimer);
      countdownTimer = null;
    } else {
      updateCountdown();
    }
  }, 1000);

  reconnectTimer = setTimeout(async () => {
    if (countdownTimer !== null) {
      clearInterval(countdownTimer);
      countdownTimer = null;
    }
    reconnectTimer = null;
    let status = 0;
    try {
      status = (await fetch("/api/onboarding")).status;
    } catch {
      reconnectDelay = Math.min(reconnectDelay * 2, RECONNECT_MAX);
      scheduleNextProbe(reconnectDelay);
      return;
    }
    if (status === 401) {
      reconnecting = false;
      setConnBanner("Session expired. Reopen the panel with `muster ui`.");
      return;
    }
    stopReconnect();
    await show(current);
  }, delayMs);
}

function startReconnect() {
  if (reconnecting) return;
  reconnecting = true;
  reconnectDelay = 1000;
  setConnBanner("Reconnecting to Muster…");
  scheduleNextProbe(reconnectDelay);
}

// Background calls pass `quiet` so they never rewrite the "CLI equivalent"
// footer that belongs to the view or the action the user is looking at.
async function api(path, body, quiet) {
  const options = body === undefined
    ? {}
    : { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) };
  const attempt = loadAttempt;
  // What a view asks for while it loads is given up when the user leaves it. The
  // number tells the server, which cannot see that this page closed a request.
  if (attempt.abort && body === undefined && (!quiet || path === "onboarding")) {
    options.signal = attempt.abort.signal;
    options.headers = { "X-Muster-Load": `${pageId}/${attempt.number}` };
  }
  let response;
  try {
    response = await fetch("/api/" + path, options);
  } catch (err) {
    if (options.signal && options.signal.aborted) return { ok: false, diagnostics: [] };
    attempt.failure = "Muster is not reachable. Is `muster ui` still running? (" + err.message + ")";
    startReconnect();
    return { ok: false, error: attempt.failure, diagnostics: [] };
  }
  // Any answer means the server is back: stop reconnecting and drop the banner.
  stopReconnect();
  const reply = await response.json().catch(() => null);
  const data = reply && typeof reply === "object" ? reply
    : { ok: false, error: "The reply from Muster was cut off or could not be read.", diagnostics: [] };
  if (response.status === 401) {
    attempt.failure = "Session expired. Reopen the panel with `muster ui`.";
    setConnBanner(attempt.failure);
    return { ok: false, error: attempt.failure, diagnostics: [] };
  }
  if (!quiet && body !== undefined) showCli(data.cli);
  return data;
}

// Backends send RFC 3339 stamps with nanoseconds; show them as local time.
function formatTime(value) {
  if (value === null || value === undefined || value === "") return "";
  const text = String(value);
  const d = new Date(text.replace(/(\.\d{3})\d+/, "$1"));
  return Number.isNaN(d.getTime()) ? text : d.toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
}

function timeCell(value) {
  if (!value) return el("span", { class: "muted" }, "—");
  return el("time", { class: "data", datetime: String(value), title: String(value) }, formatTime(value));
}

// Non-blocking status message; replaces alert() for failures.
let toastTimer = null;
function hideToast() {
  const toast = $("#toast");
  if (!toast) return;
  toast.hidden = true;
  try { if (toast.hidePopover) toast.hidePopover(); } catch (err) { /* not open */ }
}
function toast(message, kind, sticky) {
  const box = $("#toast");
  if (!box) return;
  box.setAttribute("class", "toast " + (kind || "error"));
  box.replaceChildren(el("span", {}, message), button("Dismiss", hideToast));
  box.hidden = false;
  // A modal <dialog> lives in the top layer, above any z-index; a manual
  // popover joins the top layer too so the toast stays visible over it.
  try {
    box.setAttribute("popover", "manual");
    if (box.hidePopover) box.hidePopover();
    if (box.showPopover) box.showPopover();
  } catch (err) { /* popover unsupported: z-index fallback applies */ }
  clearTimeout(toastTimer);
  // Errors and actionable instructions stay until dismissed.
  if (!sticky && (kind || "error") === "info") toastTimer = setTimeout(hideToast, 6000);
}

// Disable a control while its request is in flight; `gate` says whether it
// must stay disabled afterwards (preview-gated Save buttons).
const pendingLabels = {
  "Sync now": "Syncing...", "Enable": "Enabling...",
  "Turn on": "Turning on...", "Save": "Saving...", "Turn off": "Turning off...",
};
async function busy(node, run, gate) {
  const wasFocused = document.activeElement === node;
  const plain = node.children && node.children.length === 0;
  const original = plain ? node.textContent : null;
  node.disabled = true;
  node.setAttribute("aria-busy", "true");
  if (plain && original) node.textContent = pendingLabels[original.trim()] || "Working...";
  try {
    return await run();
  } finally {
    node.setAttribute("aria-busy", "false");
    if (plain && original && node.textContent !== original) node.textContent = original;
    node.disabled = gate ? gate() : false;
    // Restore focus if the button stayed in place (e.g. a dialog closed while
    // the button was temporarily disabled) or fell back to #main after re-render.
    if (wasFocused) {
      const lost = document.activeElement === document.body || !document.activeElement;
      if (lost && node.isConnected && !node.disabled && typeof node.focus === "function") {
        // Without scrolling: rows added above the button must stay in sight.
        node.focus({ preventScroll: true });
      } else if (lost && !node.isConnected) {
        const main = $("#main");
        if (main) main.focus();
      }
    }
  }
}

// A response's diagnostics, with a failed request added as an error row.
function collectDiagnostics(data) {
  const list = (data.diagnostics || []).slice();
  if (data.error) list.push({ severity: "error", code: "http", message: data.error });
  return list;
}

function diagnosticsTable(list) {
  const tone = { error: "danger", warning: "warning" };
  return table(["Severity", "Code", "Message", "Suggestion"],
    list.map((d) => [el("span", { class: "badge " + (tone[d.severity] || "") }, d.severity),
      el("code", { class: "diag-code" }, d.code), d.message, d.suggestion || ""]));
}

function diagnostics(data) {
  const list = collectDiagnostics(data);
  return list.length ? diagnosticsTable(list) : null;
}

function table(headers, rows, empty, cls, widths) {
  if (!rows.length) return empty instanceof Node ? empty : el("p", { class: "empty" }, empty || "Nothing to show.");
  const label = headers.filter(Boolean).join(", ");
  // Column widths travel as wN classes on the header cells (the panel's CSP
  // blocks inline styles, so inline style attributes and <col> width styles are silently dropped),
  // switching the table to fixed layout like .fleet-table: auto layout gave
  // every column its one-line content width, overflowed the container and
  // crushed the Actions column to a sliver on wide fleets.
  const fixed = Array.isArray(widths) && widths.length === headers.length;
  return el("div", { class: "table-wrap" + (cls ? " " + cls : "") + (fixed ? " fixed-cols" : ""), role: "region", "aria-label": label },
    el("table", {},
      el("thead", {}, el("tr", {}, headers.map((h, i) => {
        const attrs = fixed ? { scope: "col", class: "w" + widths[i] } : { scope: "col" };
        return el("th", attrs, h || el("span", { class: "sr-only" }, "Actions"));
      }))),
      el("tbody", {}, rows.map(tableRow))));
}

function tableRow(cells) {
  const isActions = (cell) => cell instanceof Node
    && (cell.tagName === "BUTTON" || (cell.getAttribute("class") || "").includes("actions"));
  return el("tr", {}, cells.map((cell) =>
    el("td", isActions(cell) ? { class: "cell-actions" } : {}, cell)));
}

// History lists only grow, so the view asks for their newest rows and adds
// older ones on request: as many again as it already shows, up to a limit.
const HISTORY_PAGE = 50;
const HISTORY_PAGE_MAX = 500;

// One history list (`generations` or `events`), newest first. While the server
// holds older rows, a line under the table says how many of the total are shown.
function historyTable(list, result, headers, row, empty) {
  const rowsOf = (page) => (page[list] || []).slice().reverse().map(row);
  const first = rowsOf(result);
  const wrap = table(headers, first, empty);
  let cursor = (result.older || {})[list];
  if (!cursor) return wrap;
  let shown = first.length;
  const note = el("span", { class: "muted", role: "status", tabindex: "-1" });
  const describe = () => note.replaceChildren(cursor
    ? `Showing the newest ${shown.toLocaleString()} of ${result.total[list].toLocaleString()} ${list}.`
    : `Showing all ${shown.toLocaleString()} ${list}.`);
  const more = button(`Show older ${list}`, async () => {
    const data = await api(`history?limit=${Math.min(shown, HISTORY_PAGE_MAX)}&before=${encodeURIComponent(cursor)}`);
    if (!data.ok) return toast(failMessage(data));
    const rows = rowsOf(data.result);
    wrap.querySelector("tbody").append(...rows.map(tableRow));
    shown += rows.length;
    cursor = data.result.older[list];
    describe();
    syncScrollRegions();
    if (!cursor) {
      more.hidden = true;
      note.focus({ preventScroll: true });
    }
  });
  describe();
  return [wrap, el("div", { class: "actions table-more" }, note, more)];
}

// Diff rendering shared by the plan preview and every edit preview.
function diffPre(diff) {
  return el("pre", { class: "diff" }, diff || "(no changes)");
}

// The plan preview: what applying would do, and per agent a count of the files
// that stay as they are. An account has thousands of those, so they are asked
// for and drawn only on request: as many again as are already shown, up to a
// limit. Every reply is a new plan, so all of the preview is drawn from it.
const UNCHANGED_PAGE = 100;
const UNCHANGED_PAGE_MAX = 500;

const touched = (f) => f.changed || f.drift;

// The agents of a plan, and the managed files that belong to no agent.
function planOwners(plan) {
  const own = plan.files || [];
  const files = own.length || plan.unchanged
    ? [{ id: "Managed files", status: own.some(touched) ? "planned" : "unchanged", files: own, unchanged: plan.unchanged }]
    : [];
  return [...(plan.agents || []), ...files];
}

// What the plan would do, to tell whether two plans are the same.
function planEffect(plan) {
  return JSON.stringify([plan.installs || [], plan.approvals || [],
    planOwners(plan).map((o) => [o.id, o.status, (o.files || []).filter(touched)])]);
}

function planPreview(first) {
  const token = navToken;
  const box = el("div", { class: "plan-preview" });
  // Unchanged files asked for, by owner.
  const wanted = {};
  let drawn = first;
  let requests = 0;
  let controls = {};
  const ask = () => api(`plan?unchanged=${Math.max(0, ...Object.values(wanted))}`);

  const owner = (o) => {
    const files = (list, empty) => table(["File", "Action", "Drift", "Diff"], list.map((f) => [
      f.path, f.action, f.drift ? "yes" : "no",
      f.diff ? diffPre(f.diff) : (f.private ? "private (redacted)" : ""),
    ]), empty);
    const total = o.unchanged || 0;
    const blocks = [
      el("h2", {}, `${o.id} (${o.status})`),
      files((o.files || []).filter(touched), total ? "No changes." : "No files in this plan."),
    ];
    if (!total) return blocks;
    const shown = (o.files || []).filter((f) => !touched(f)).slice(0, wanted[o.id] || 0);
    const note = el("span", { class: "muted", role: "status", tabindex: "-1" }, !shown.length ? countFiles(total)
      : shown.length < total ? `Showing the first ${shown.length.toLocaleString()} of ${countFiles(total)}.`
        : `Showing all ${countFiles(total)}.`);
    const more = shown.length < total ? button("Show unchanged files", () => showMore(o.id, shown.length)) : null;
    if (more) more.setAttribute("aria-label", `Show unchanged files for ${o.id}`);
    controls[o.id] = more || note;
    return [...blocks, shown.length ? files(shown) : null, el("div", { class: "actions table-more" }, note, more)];
  };

  const draw = (data) => {
    const plan = data.result || {};
    drawn = data;
    controls = {};
    const also = [
      ...(plan.installs || []).map((i) => ["Install", i.agent, i.version]),
      ...(plan.approvals || []).map((a) => ["Needs approval", a.name, a.detail]),
    ];
    box.replaceChildren(...[
      el("p", {}, `${plan.changes || 0} change(s) planned for ${plan.target || "global"}.`),
      also.length ? table(["Kind", "Name", "Detail"], also) : null,
      planOwners(plan).map(owner),
      diagnostics(data),
    ].flat(Infinity).filter(Boolean));
    syncScrollRegions();
  };

  const showMore = async (id, shown) => {
    wanted[id] = shown + Math.min(shown || UNCHANGED_PAGE, UNCHANGED_PAGE_MAX);
    const request = requests += 1;
    const data = await ask();
    // A later request asked for these files too, and its plan is newer.
    if (token !== navToken || request !== requests) return;
    if (!data.result) {
      wanted[id] = shown;
      toast(failMessage(data));
      return;
    }
    const changed = planEffect(data.result) !== planEffect(drawn.result || {});
    const scrollers = [document.scrollingElement, $("#main")].filter(Boolean).map((node) => [node, node.scrollTop]);
    draw(data);
    for (const [node, top] of scrollers) node.scrollTop = top;
    const lost = !document.activeElement || document.activeElement === document.body;
    if (lost && controls[id]) controls[id].focus({ preventScroll: true });
    if (changed) toast("The plan changed since it was shown. This is the new one.", "info");
  };

  // Apply what was on screen when the button was pressed, or nothing.
  const apply = () => {
    const seen = planEffect(drawn.result || {});
    return act("Apply this plan now?", "sync", undefined, undefined, async () => {
      const request = requests += 1;
      const data = await ask();
      const same = Boolean(data.result) && planEffect(data.result) === seen;
      const here = token === navToken;
      // A request made since then may have drawn another plan, or be about to.
      const newest = request === requests;
      if (same && here && newest) return true;
      if (here && newest && data.result) draw(data);
      toast(!data.result ? failMessage(data)
        : !here ? "Nothing was applied, because you left the plan before it was checked."
          : !newest ? "Nothing was applied, because the plan was loaded again meanwhile. Review it and apply it again."
            : "The plan changed after it was shown, so nothing was applied. Review the new plan and apply it again.", "error", true);
      return false;
    });
  };

  draw(first);
  return { box, apply };
}

function countFiles(n) {
  return `${n.toLocaleString()} unchanged ${n === 1 ? "file" : "files"}`;
}

function failMessage(data) {
  return (data.diagnostics || [])
    .map((d) => (d.suggestion ? `${d.message} (${d.suggestion})` : d.message))
    .join("\n") || data.error || "failed";
}

// Every panel button is disabled while its handler is in flight, so a double
// click cannot submit twice. `gate` keeps preview-gated Save buttons locked.
function button(label, onclick, cls, gate) {
  const node = el("button", { type: "button", class: "btn " + (cls || ""),
    "data-action": String(label).toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "") }, label);
  node.addEventListener("click", async () => {
    if (node.disabled || node.dataset.locked === "1") return undefined;
    // A handler that asks for confirmation (act) claims the trigger and shows
    // progress only once the request is really in flight.
    const ctx = { node, gate, claimed: false };
    node.dataset.locked = "1";
    triggerCtx = ctx;
    let pending;
    try {
      pending = onclick();
    } catch (err) {
      pending = Promise.reject(err);
    } finally {
      triggerCtx = null;
    }
    try {
      if (ctx.claimed) return await pending;
      return await busy(node, () => pending, gate);
    } finally {
      delete node.dataset.locked;
    }
  });
  return node;
}
let triggerCtx = null;

// In-app confirmation: an accessible modal <dialog> (focus trapped on Confirm, Escape cancels).
function askConfirm(message, title, actionLabel) {
  if (typeof document === "undefined" || !document.body || typeof document.body.appendChild !== "function") {
    return Promise.resolve(typeof confirm === "function" ? confirm(message) : true);
  }
  return new Promise((resolve) => {
    const opener = document.activeElement;
    const ok = el("button", { type: "button", class: "btn primary", id: "confirm-ok" }, actionLabel || "Confirm");
    const cancel = el("button", { type: "button", class: "btn", id: "confirm-cancel" }, "Cancel");
    const dlg = el("dialog", { class: "confirm-dialog", "aria-labelledby": "confirm-title", "aria-describedby": "confirm-desc" },
      el("h2", { id: "confirm-title" }, title || "Please confirm"),
      el("p", { class: "confirm-message", id: "confirm-desc" }, message),
      el("div", { class: "actions confirm-actions" }, cancel, ok));
    let result = false;
    ok.addEventListener("click", () => { result = true; dlg.close(); });
    cancel.addEventListener("click", () => dlg.close());
    dlg.addEventListener("keydown", (e) => {
      if (e.key === "Escape") { e.preventDefault(); dlg.close(); return; }
      if (e.key !== "Tab") return;
      const first = e.shiftKey ? ok : cancel;
      const last = e.shiftKey ? cancel : ok;
      if (document.activeElement === last) { e.preventDefault(); first.focus(); }
    });
    dlg.addEventListener("close", () => {
      dlg.remove();
      if (opener && opener.isConnected && typeof opener.focus === "function") opener.focus();
      resolve(result);
    });
    document.body.appendChild(dlg);
    if (typeof dlg.showModal === "function") dlg.showModal();
    ok.focus();
  });
}
async function openConfirm({ title, message, onConfirm }) {
  const confirmed = await askConfirm(message, title);
  if (confirmed && onConfirm) return onConfirm();
  return confirmed;
}

// In-app prompt: an accessible modal <dialog> (focus trapped, Escape cancels).
function askPrompt(message, defaultValue, title, actionLabel, opts) {
  if (typeof document === "undefined" || !document.body || typeof document.body.appendChild !== "function") {
    return Promise.resolve(typeof prompt === "function" ? prompt(message, defaultValue || "") : null);
  }
  return new Promise((resolve) => {
    const opener = document.activeElement;
    const multiline = Boolean(opts && opts.multiline);
    const input = multiline
      ? el("textarea", { id: "prompt-input", rows: "5", spellcheck: "false", placeholder: (opts && opts.placeholder) || "" })
      : el("input", { id: "prompt-input", type: "text", autocomplete: "off", placeholder: (opts && opts.placeholder) || "" });
    input.value = defaultValue || "";
    const ok = el("button", { type: "submit", class: "btn primary", id: "prompt-ok" }, actionLabel || "OK");
    const cancel = el("button", { type: "button", class: "btn", id: "prompt-cancel" }, "Cancel");
    const form = el("form", { class: "prompt-form" },
      el("h2", { id: "prompt-title" }, title || "Enter a value"),
      el("label", { class: "prompt-message", for: "prompt-input", id: "prompt-desc" }, message),
      input,
      el("div", { class: "actions confirm-actions" }, cancel, ok));
    const dlg = el("dialog", { class: "confirm-dialog prompt-dialog", "aria-labelledby": "prompt-title", "aria-describedby": "prompt-desc" }, form);
    let result = null;
    form.addEventListener("submit", (e) => {
      e.preventDefault();
      result = input.value;
      dlg.close();
    });
    cancel.addEventListener("click", () => dlg.close());
    const focusables = [input, cancel, ok];
    dlg.addEventListener("keydown", (e) => {
      if (e.key === "Escape") { e.preventDefault(); dlg.close(); return; }
      if (e.key !== "Tab") return;
      const idx = focusables.indexOf(document.activeElement);
      if (e.shiftKey) {
        if (idx <= 0) { e.preventDefault(); focusables[focusables.length - 1].focus(); }
      } else if (idx === focusables.length - 1) {
        e.preventDefault();
        focusables[0].focus();
      }
    });
    dlg.addEventListener("close", () => {
      dlg.remove();
      if (opener && opener.isConnected && typeof opener.focus === "function") opener.focus();
      resolve(result);
    });
    document.body.appendChild(dlg);
    if (typeof dlg.showModal === "function") dlg.showModal();
    input.focus();
  });
}

function shellQuote(word) {
  const s = String(word || "");
  if (s && /^[A-Za-z0-9_.\-/:@=+,%]+$/.test(s)) return s;
  return "'" + s.replace(/'/g, "'\\''") + "'";
}

async function copyCommand(command, note) {
  let copied = false;
  try {
    if (typeof navigator !== "undefined" && navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
      await navigator.clipboard.writeText(command);
      copied = true;
    }
  } catch (err) { /* clipboard unavailable: the command is still shown in the toast */ }
  const prefix = note
    ? (copied ? `Copied (${note}): ` : `${note}: `)
    : (copied ? "Copied: " : "Run in your terminal: ");
  toast(prefix + command, "info", true);
}

function commandBlock(command, copyLabel, note) {
  return el("div", { class: "cmd-block" },
    el("pre", { class: "cmd-code" }, el("code", {}, command)),
    button(copyLabel || "Copy", () => copyCommand(command, note)));
}

function buildJoinCommands(remoteUrl, signerFingerprint) {
  const join = `muster join ${shellQuote(remoteUrl)}`
    + (signerFingerprint ? ` --expect-signer ${shellQuote(signerFingerprint)}` : "");
  return join;
}

const ONBOARDING_DISMISSED_KEY = "muster-onboarding-dismissed";
let skillsDotLoaded = false;

async function fetchOnboarding() {
  const data = await api("onboarding", undefined, true);
  if (data && data.ok && data.result && typeof data.result === "object") return data.result;
  return null;
}

function refreshSkillsDot() {
  skillsDotLoaded = true;
  api("skills", undefined, true).then((data) => updateSkillsDot(data.result)).catch(() => {});
}

// Stable identity of the focused control, so focus can return to its replacement.
function focusKey() {
  const a = document.activeElement;
  if (!a || a === document.body) return null;
  if (a.id) return "#" + CSS.escape(a.id);
  if (a.dataset && a.dataset.action) return `[data-action="${a.dataset.action}"]`;
  return null;
}
function restoreFocus(key) {
  const target = key && document.querySelector(key);
  if (target && typeof target.focus === "function") { target.focus(); return; }
  const main = $("#main");
  if (main) main.focus();
}

// "Connect with ...": the panel opens the provider in a new tab, Muster waits
// for the redirect on a loopback port, and this tab polls for the outcome.
async function startConnect(service, id) {
  // Open the tab inside the click so pop-up blockers allow it.
  const tab = typeof window !== "undefined" && typeof window.open === "function" ? window.open("", "_blank") : null;
  const body = { service };
  if (id && id !== service) body.id = id;
  const started = await api("connection/connect", body);
  if (!started.ok) {
    if (tab) tab.close();
    toast(failMessage(started));
    return;
  }
  const url = started.result.authorize_url;
  if (tab) {
    tab.opener = null;
    tab.location.href = url;
    toast("Authorize Muster in the new tab. This page updates when you are done.", "info", true);
  } else {
    // The browser blocked the new tab: offer a real link, which a click opens.
    const link = el("a", { href: url, target: "_blank", rel: "noopener noreferrer", class: "btn primary", id: "connect-link" },
      "Open the authorization page");
    viewEl.prepend(el("div", { class: "callout callout-info", role: "status" },
      el("strong", {}, "Authorize Muster"),
      el("p", {}, "Your browser blocked the new tab. Open the provider's page to finish connecting:"), link));
  }
  const attempt = started.result.attempt;
  for (let i = 0; i < 400; i += 1) {
    await new Promise((resolve) => setTimeout(resolve, 1500));
    const status = await api("connection/attempt?id=" + encodeURIComponent(attempt), undefined, true);
    const result = status.result || {};
    if (!status.ok || result.state !== "done") continue;
    if (result.ok) toast(`Connected ${result.result.reference}.`, "info");
    else toast(failMessage(result));
    if (current === "connections") await show("connections");
    return;
  }
}

// Run a state-changing command after an explicit confirmation, then reload.
// `check` runs once the user has confirmed; when it answers false nothing is sent.
async function act(question, path, body, trigger, check) {
  const ctx = trigger ? { node: trigger } : triggerCtx;
  triggerCtx = null;
  if (ctx && !trigger) ctx.claimed = true;
  const key = focusKey();
  const label = ctx && ctx.node.textContent ? ctx.node.textContent.trim() : "";
  if (!(await askConfirm(question, label || undefined, label || undefined))) return;
  const run = async () => {
    if (check && !(await check())) return undefined;
    const data = await api(path, Object.assign({ confirm: true }, body || {}));
    if (!data.ok) toast(failMessage(data));
    await show(current);
    restoreFocus(key);
    // The reload shows the view's own command; the action just run is what the
    // user wants to learn from, so it takes the footer back.
    if (data.cli) showCli(data.cli);
    return data;
  };
  return ctx ? busy(ctx.node, run, ctx.gate) : run();
}

// Create (or re-issue) a remote agent identity and show its token once.
async function openRemoteAgentAdd(existing) {
  const id = existing || await askPrompt("Identity id in kebab-case, for example claude-web or openclaw-sales.",
    "", "New remote agent", "Next", { placeholder: "claude-web" });
  if (!id) return;
  const label = existing ? "" : await askPrompt("Optional label shown in this list.", "", "Label", "Create token");
  if (label === null) return;
  const body = { id: id.trim(), confirm: true };
  if (label) body.label = label.trim();
  if (existing) body.rotate = true;
  const data = await api("remote-agent/add", body);
  if (!data.ok) { toast(failMessage(data)); return; }
  await showTokenOnce(data.result.id, data.result.token);
  await show(current);
  if (data.cli) showCli(data.cli);
}

function showTokenOnce(id, token) {
  if (typeof document === "undefined" || !document.body || typeof document.body.appendChild !== "function") {
    return Promise.resolve();
  }
  return new Promise((resolve) => {
    const done = el("button", { type: "button", class: "btn primary", id: "token-done" }, "I copied it");
    const dlg = el("dialog", { class: "confirm-dialog token-dialog", "aria-labelledby": "token-title" },
      el("h2", { id: "token-title" }, `Token for ${id}`),
      el("p", {}, "Shown once. Muster keeps only its hash. The agent sends it as an HTTP header:"),
      commandBlock(`Authorization: Bearer ${token}`, "Copy header", "header"),
      el("p", { class: "muted" }, `Grant it a secret with: muster secret allow <reference> --entry ${id}`),
      el("div", { class: "actions confirm-actions" }, done));
    done.addEventListener("click", () => dlg.close());
    dlg.addEventListener("close", () => { dlg.remove(); resolve(); });
    document.body.appendChild(dlg);
    if (typeof dlg.showModal === "function") dlg.showModal();
    done.focus();
  });
}

// A labelled form control used by the inline admin forms.
function labelled(label, control) {
  return el("label", { class: "field" }, label + " ", control);
}

function textInput(label, attrs) {
  return el("input", Object.assign({ type: "text", autocomplete: "off", "aria-label": label }, attrs || {}));
}

function selectInput(label, values) {
  return el("select", { "aria-label": label }, values.map((v) => el("option", { value: v }, v || "(none)")));
}

// One-line description under each page title.
const descriptions = {
  "Proposals": "Configuration changes proposed for review before they touch the config repository.",
  "Find context": "Search the text agents receive, to see which file and layer it comes from.",
  "Dashboard": "Fleet health, periodic sync and anything that needs a decision.",
  "Machines": "Devices enrolled in this fleet and requests waiting for approval.",
  "Members & groups": "People who can read the vault, and the groups that scope access.",
  "AI providers": "Subscription sign-in status on this machine, and optional custom endpoints for agents.",
  "Secrets": "Vault entries by reference. Values stay encrypted until you reveal them.",
  "Connections": "Accounts connected with OAuth. Muster keeps and renews the tokens; agents use them without ever seeing them.",
  "Skills": "Skills installed for your agents, their sources and update status.",
  "Effective": "The configuration each agent actually receives on this machine.",
  "Profiles & diff preview": "Agent profiles and MCP servers declared in muster.toml.",
  "History & generations": "Applied generations you can roll back to, and the audit trail.",
  "Doctor": "Health checks for this machine and the fleet.",
};

// The small count chip next to the title ("1 machine"); empty hides it.
function setCount(text) {
  const chip = $("#page-count");
  if (!chip) return;
  chip.textContent = text || "";
  chip.hidden = !text;
}

function render(title, actions, ...blocks) {
  $("#title").textContent = title;
  const desc = $("#page-desc");
  if (desc) desc.textContent = descriptions[title] || "";
  setCount("");
  actionsEl.replaceChildren(...actions.flat(Infinity).filter(Boolean));
  viewEl.replaceChildren(...blocks.flat(Infinity).filter(Boolean));
  syncScrollRegions();
}

// A table wrapper joins the tab order only while it really scrolls sideways.
function syncScrollRegions() {
  if (typeof viewEl.querySelectorAll !== "function") return;
  for (const wrap of viewEl.querySelectorAll(".table-wrap")) {
    if (wrap.scrollWidth > wrap.clientWidth) wrap.setAttribute("tabindex", "0");
    else wrap.removeAttribute("tabindex");
  }
}
if (typeof addEventListener === "function") addEventListener("resize", syncScrollRegions);

// Last sync as clean tabular text (the coloured pill is reserved for the Status column).
function lastSyncCell(value, status) {
  if (!value) {
    if (status === "enrolled") {
      return el("span", { class: "muted data" }, "Never");
    }
    return el("span", { class: "muted data" }, "—");
  }
  const d = new Date(value);
  const text = Number.isNaN(d.getTime()) ? String(value)
    : d.toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
  return el("time", { class: "data sync-time", datetime: String(value), title: String(value) }, text);
}

// Raw drift reasons from the backend, shown as state (not action) labels.
// Unknown future reasons fall back to a humanized form of the code.
const DRIFT_REASON_LABELS = {
  machines_drifted: "Machines out of sync",
  profile_not_applied: "Profile not applied",
  profile_outdated: "Profile outdated",
  sync_pending: "Sync pending",
  approval_pending: "Awaiting approval",
  skills_missing: "Skills missing",
  subagents_missing: "Subagents missing",
  instructions_missing: "Instructions missing",
  identity_missing: "Identity missing",
  hash_mismatch: "Content mismatch",
  git_missing: "Git not installed",
};
function driftReasonLabel(reason) {
  if (DRIFT_REASON_LABELS[reason]) return DRIFT_REASON_LABELS[reason];
  const text = String(reason || "").replace(/_/g, " ");
  return text.charAt(0).toUpperCase() + text.slice(1);
}

// Friendly empty state: a title, a helper line, and optional block actions/commands.
function emptyCard(title, ...items) {
  const inline = [];
  const blocks = [];
  for (const item of items.flat(Infinity)) {
    if (item === null || item === undefined) continue;
    if (item instanceof Node && (item.tagName === "DIV" || item.tagName === "PRE")) blocks.push(item);
    else inline.push(item);
  }
  return el("div", { class: "empty-card" },
    el("strong", {}, title),
    inline.length ? el("p", {}, ...inline) : null,
    ...blocks);
}

function renderWelcome(ob) {
  showCli("muster init --only-detected --import");
  const configPath = ob && ob.config_path ? ob.config_path : "~/.config/muster";
  const checkBtn = button("Check again", () => show("dashboard"), "primary");
  const welcomeCard = el("section", { class: "welcome-card", "aria-labelledby": "welcome-title" },
    el("h2", { id: "welcome-title" }, "Welcome to Muster"),
    el("p", { class: "welcome-lead" },
      "No Muster configuration was found at ",
      el("code", {}, configPath),
      ". Choose one of the two ways below to set up this machine in your terminal."),
    el("div", { class: "welcome-options" },
      el("div", { class: "welcome-option" },
        el("h3", {}, el("span", { class: "welcome-step-num", "aria-hidden": "true" }, "1"), "Start a new fleet on this machine"),
        el("p", {}, "Create your config repository, local machine identity, and offline recovery key."),
        commandBlock("muster init --only-detected --import", "Copy command", "run in your terminal")),
      el("div", { class: "welcome-option" },
        el("h3", {}, el("span", { class: "welcome-step-num", "aria-hidden": "true" }, "2"), "Join an existing fleet"),
        el("p", {}, "Pull your fleet repository from Git and submit an enrollment request for this machine."),
        commandBlock("muster join <git-url>", "Copy command", "run on this machine"))),
    el("div", { class: "welcome-foot" },
      el("p", {}, "After running either command in your terminal, click Check again to open the live Dashboard."),
      button("Check again", () => show("dashboard"), "primary")));
  render("Dashboard", [checkBtn], welcomeCard);
}

function renderUninitializedTab(tabTitle, ob) {
  showCli("muster init --only-detected --import");
  const configPath = ob && ob.config_path ? ob.config_path : "~/.config/muster";
  render(tabTitle || "Setup required", [button("Check again", () => show(current), "primary")],
    el("section", { class: "empty-card setup-notice", "aria-labelledby": "setup-notice-title" },
      el("strong", { id: "setup-notice-title" }, `Initialize Muster before opening ${tabTitle || "this view"}`),
      el("p", {},
        "No Muster configuration exists at ",
        el("code", {}, configPath),
        " yet. Start a new fleet with the guided command below, or join an existing fleet with ",
        el("code", {}, "muster join <git-url>"), "."),
      commandBlock("muster init --only-detected --import", "Copy command", "run in your terminal"),
      el("div", { class: "empty-actions" },
        button("Go to Welcome setup", () => show("dashboard"), "primary"),
        button("Check again", () => show(current)))));
}

function buildOnboardingChecklist(ob, scheduleEnabled) {
  if (!ob || ob.initialized !== true || ob.team_mode) return null;
  if (localStorage.getItem(ONBOARDING_DISMISSED_KEY) === "1") return null;
  const unmanagedCount = Number(ob.unmanaged_skills_count || 0);
  const step1Done = Boolean(ob.has_agent_config) && unmanagedCount === 0;
  const step2Done = Boolean(ob.has_remote) && Boolean(ob.has_synced);
  const step3Done = Number(ob.machine_count || 0) > 1;
  const step4Done = Boolean(ob.schedule_enabled || scheduleEnabled);

  const steps = [
    {
      title: "Configure or import your agents",
      done: step1Done,
      detail: unmanagedCount > 0
        ? `${unmanagedCount} unmanaged ${unmanagedCount === 1 ? "skill" : "skills"} found on disk ready to import into Muster.`
        : step1Done
          ? "Shared agent configuration is set up."
          : "Add shared instructions (AGENTS.md), skills, or MCP servers for your agents.",
      actions: step1Done ? [] : [
        button(unmanagedCount > 0 ? `Open Skills (${unmanagedCount})` : "Open Skills", () => show("skills")),
        button("Profiles & diff", () => show("profiles")),
      ],
    },
    {
      title: "Sync to a Git remote",
      done: step2Done,
      detail: step2Done
        ? (ob.remote_url ? `Synced with ${ob.remote_url}.` : "Git remote configured and synced.")
        : ob.has_remote
          ? `${ob.remote_url ? `Remote ${ob.remote_url} is configured` : "Git remote is configured"}, but no successful sync has completed yet. Click Sync now or run muster sync.`
          : "Back up your config repository and share it across machines.",
      command: ob.has_remote ? null : "muster sync --remote <your-git-repo-url>",
      actions: [],
    },
    {
      title: "Add a second machine",
      done: step3Done,
      detail: step3Done
        ? `${ob.machine_count} machines enrolled in this fleet.`
        : (ob.has_remote && ob.remote_url)
          ? "Run these commands on your second machine, then run muster sync --pull (or click Sync now) here and approve it in Machines."
          : "Configure a Git remote first, then enroll another machine.",
      command: (!step3Done && ob.has_remote && ob.remote_url)
        ? buildJoinCommands(ob.remote_url, ob.signer_fingerprint)
        : null,
      actions: step3Done ? [] : [button("Open Machines", () => show("machines"))],
    },
    {
      title: "Turn on automatic sync",
      done: step4Done,
      detail: step4Done
        ? "Automatic sync is turned on for this machine."
        : "Keep this machine's AI agent setup synced automatically on a schedule.",
      actions: step4Done ? [] : [button("Configure automatic sync", () => {
        const target = $("#ops-enable") || $("#ops-title");
        if (target) {
          if (typeof target.scrollIntoView === "function") target.scrollIntoView({ behavior: "smooth", block: "center" });
          if (typeof target.focus === "function") target.focus();
        }
      })],
    },
  ];

  const completed = steps.filter((step) => step.done).length;
  if (completed === steps.length) return null;

  const card = el("section", { class: "checklist-card", "aria-labelledby": "checklist-title" },
    el("div", { class: "checklist-head" },
      el("div", { class: "checklist-head-text" },
        el("h2", { id: "checklist-title" }, "Get started"),
        el("span", { class: "badge info" }, `${completed} of ${steps.length} complete`)),
      button("Dismiss", () => {
        localStorage.setItem(ONBOARDING_DISMISSED_KEY, "1");
        if (typeof card.remove === "function") card.remove();
        else card.hidden = true;
      })),
    el("ol", { class: "checklist-list" }, steps.map((step) => el("li", { class: "checklist-item" + (step.done ? " is-done" : "") },
      el("span", { class: "checklist-mark", "aria-hidden": "true" }, step.done ? "✓" : ""),
      el("div", { class: "checklist-body" },
        el("span", { class: "checklist-title" }, step.title),
        el("p", { class: "checklist-detail" }, step.detail),
        step.command ? commandBlock(step.command, "Copy") : null,
        step.actions && step.actions.length ? el("div", { class: "checklist-actions" }, step.actions) : null)))));
  return card;
}

// Machine identity shared by Dashboard and Machines: name over platform, plus an optional status pill.
const MACHINE_STATUS_KIND = { current: "live", active: "live", enrolled: "idle", pending: "wait", drifted: "wait", revoked: "alert" };
function machineState(status) {
  return el("span", { class: "state state-" + (MACHINE_STATUS_KIND[status] || "idle") },
    el("span", { class: "state-dot", "aria-hidden": "true" }), sentenceCase(status));
}

// Display-only: capitalise the first letter of a status label; data values stay as sent.
function sentenceCase(text) {
  const s = String(text);
  return s ? s.charAt(0).toUpperCase() + s.slice(1) : s;
}

// Section header shared by Dashboard and Machines: h2, optional count pill, same rhythm everywhere.
function sectionHead(title, id, badge) {
  return el("div", { class: "section-head" }, el("h2", id ? { id } : {}, title), badge || null);
}

function machineIdentity(m, current) {
  const sub = [m.platform || "unknown platform", m.host ? `ssh ${m.host}` : null].filter(Boolean).join(" · ");
  return el("div", { class: "name-cell" },
    el("div", { class: "name-line" },
      el("span", { class: "board-name" }, m.name),
      current ? el("span", { class: "badge info" }, "this machine") : null),
    el("code", { class: "data muted" }, sub));
}

// A common word can match tens of thousands of lines, so Find context draws the
// first ones and adds the rest on request: as many again as it already shows,
// up to a limit.
const WHY_PAGE = 100;
const WHY_PAGE_MAX = 500;

// The matches of one search. While there are more than it shows, a line under
// the table says how many of the total are shown. `search` repeats the search
// with another limit; `stale` tells that its answer came too late to show.
function whyMatches(data, search, stale) {
  const matchesOf = (page) => (page.result || {}).matches || [];
  const draw = (list) => table(["File", "Line", "Layer", "Agents", "Excerpt"], list.map((m) => [
    el("code", {}, m.file || ""), String(m.line || ""), m.layer || m.kind || "",
    (m.agents || []).join(", "), el("code", {}, m.excerpt || "")]),
  data.ok ? "No matches." : "");
  let shown = matchesOf(data);
  let total = (data.result || {}).total || 0;
  const wrap = draw(shown);
  if (total <= shown.length) return wrap;
  const note = el("span", { class: "muted", role: "status", tabindex: "-1" });
  const describe = () => note.replaceChildren(total > shown.length
    ? `Showing the first ${shown.length.toLocaleString()} of ${total.toLocaleString()} matches.`
    : `Showing all ${shown.length.toLocaleString()} matches.`);
  const more = button("Show more matches", async () => {
    const page = await search(shown.length + Math.min(shown.length, WHY_PAGE_MAX));
    if (stale()) return;
    if (!page.ok) return toast(failMessage(page));
    const before = shown;
    shown = matchesOf(page);
    total = page.result.total;
    // Only the new rows are added, so the page does not move. When a file
    // changed in between, the rows on screen are out of date: draw them all.
    if (JSON.stringify(shown.slice(0, before.length)) === JSON.stringify(before)) {
      if (shown.length > before.length) wrap.querySelector("tbody").append(...draw(shown.slice(before.length)).querySelector("tbody").children);
    } else {
      wrap.replaceChildren(...draw(shown).children);
    }
    describe();
    if (page.cli) showCli(page.cli);
    syncScrollRegions();
    if (total <= shown.length) {
      more.hidden = true;
      note.focus({ preventScroll: true });
    }
  });
  describe();
  return [wrap, el("div", { class: "actions table-more" }, note, more)];
}

const views = {
  async dashboard(token, ob) {
    // The full status plans every agent's files, which can take seconds. The
    // quick one has all the page shows except the diagnostics of that plan, so
    // it is drawn first and says that the check is still running.
    const [data, schedule, agentsData] = await Promise.all([api("status?quick=true"), api("schedule"), api("agents")]);
    if (token !== undefined && token !== navToken) return;
    // Both fetches race to set the footer hint; the dashboard's own command wins.
    showCli("muster status");
    const r = data.result || {};
    const machines = r.machines || [];
    const s = schedule.result || {};
    const defaultInterval = s.interval_minutes || 60;
    const interval = el("input", { type: "number", min: "1", value: String(defaultInterval), "aria-label": "Minutes between syncs" });
    const intervalError = el("span", { id: "ops-interval-error", class: "error-text", role: "alert" });
    const clearIntervalError = () => {
      interval.removeAttribute("aria-invalid");
      interval.removeAttribute("aria-errormessage");
      intervalError.textContent = "";
    };
    interval.addEventListener("input", clearIntervalError);
    const everyText = (n) => (n === 1 ? "every minute" : `every ${n} minutes`);
    const enableBtn = button(s.enabled ? "Save" : "Turn on", () => {
      const raw = interval.value.trim();
      const val = Number(raw);
      if (!raw || !Number.isInteger(val) || val < 1) {
        interval.setAttribute("aria-invalid", "true");
        interval.setAttribute("aria-errormessage", "ops-interval-error");
        intervalError.textContent = "Enter a whole number of minutes (1 or more).";
        interval.focus();
        toast("Please enter a valid interval of 1 or more minutes", "error", true);
        return undefined;
      }
      clearIntervalError();
      return act(s.enabled
        ? `Change automatic sync to ${everyText(val)}?`
        : `Turn on automatic sync? This machine will check for changes ${everyText(val)}.`,
      "schedule/enable", { interval: val });
    });
    if (s.enabled) {
      // Nothing to save until the number differs from the running schedule.
      const syncSave = () => { enableBtn.disabled = interval.value.trim() === String(defaultInterval); };
      interval.addEventListener("input", syncSave);
      syncSave();
    }
    enableBtn.id = "ops-enable";
    const state = (kind, label) => el("span", { class: "state state-" + kind },
      el("span", { class: "state-dot", "aria-hidden": "true" }), sentenceCase(label));
    const resultKind = (text) => (/^(ok|success|synced|applied|current)/i.test(text) ? "live"
      : /fail|error|drift|denied|revoked/i.test(text) ? "alert"
        : /pending|waiting/i.test(text) ? "wait" : "idle");
    const plate = (label, figure, sub, attention, fallback) => el("div", { class: "plate" + (attention ? " plate-attention" : "") },
      el("dt", { class: "plate-label" }, label),
      el("dd", { class: "plate-figure num" + (fallback ? " is-fallback" : "") }, figure),
      el("dd", { class: "plate-sub" }, sub));

    // Last sync: the local time of r.sync.ts as the figure, the date and result as its state.
    const syncDate = r.sync ? new Date(r.sync.ts) : null;
    const syncValid = Boolean(syncDate) && !Number.isNaN(syncDate.getTime());
    const syncFigure = !r.sync ? "Never"
      : el("time", { datetime: r.sync.ts, title: r.sync.ts },
        syncValid ? syncDate.toLocaleTimeString(undefined, { timeStyle: "short" }) : String(r.sync.ts));
    const syncSub = !r.sync ? "No sync recorded"
      : [syncValid ? syncDate.toLocaleDateString(undefined, { dateStyle: "medium" }) : "",
        r.sync.result ? state(resultKind(String(r.sync.result)), r.sync.result) : null];

    const byStatus = {};
    for (const m of machines) byStatus[m.status] = (byStatus[m.status] || 0) + 1;
    const fleetSub = machines.length
      ? Object.entries(byStatus).map(([status, count]) => `${count} ${status}`).join(", ")
      : "None enrolled";
    // What needs a decision, from the quick status while `checking` the rest
    // and then from the full one.
    const attention = (status, checking) => {
      const r = status.result || {};
      const pendingMembers = (r.pending && r.pending.members) || [];
      const pendingMachines = (r.pending && r.pending.machines) || [];
      const pendingSecrets = r.pending_secret_approvals || [];
      const pendingRows = [
        ...pendingMembers.map((p) => ["Member", el("code", {}, typeof p === "string" ? p : p.name)]),
        ...pendingMachines.map((p) => [
          "Machine",
          typeof p === "string"
            ? el("code", {}, p)
            : el("span", {},
              el("code", {}, p.name),
              p.approvals_required ? ` (${(p.approvals || []).length}/${p.approvals_required} approvals)` : ""),
        ]),
        ...pendingSecrets.map((p) => [
          "Secret",
          el("span", {},
            el("code", {}, p.reference),
            ` for ${p.agent}`),
        ]),
      ];
      const drift = r.drift || {};
      const driftCount = (drift.members || []).length + (drift.machines || []).length;
      const found = collectDiagnostics(status);
      // A failed check is a problem to show even when it does not say why.
      if (!status.ok && !found.some((d) => d.severity === "error")) {
        found.push({ severity: "error", code: "check_failed", message: "The check failed without giving a reason.", suggestion: "Open Dashboard again to repeat it." });
      }
      const diags = [...found, ...collectDiagnostics(schedule)];
      const flagged = diags.filter((d) => d.severity === "warning" || d.severity === "error").length;
      const attentionCount = pendingRows.length + driftCount + flagged;
      const attentionSub = attentionCount
        ? [pendingRows.length ? `${pendingRows.length} pending` : null,
          driftCount ? "Drift detected" : null,
          flagged ? `${flagged} ${flagged === 1 ? "diagnostic" : "diagnostics"}` : null].filter(Boolean).join(", ")
        : "Fleet converged";

      const driftRows = [
        ...(drift.members || []).map((d) => [sentenceCase("member"), el("code", {}, d.name), el("span", { class: "reason" }, driftReasonLabel(d.reason))]),
        ...(drift.machines || []).map((d) => [sentenceCase("machine"), el("code", {}, d.name), el("span", { class: "reason" }, driftReasonLabel(d.reason))]),
      ];
      const attentionBlocks = [
        pendingRows.length
          ? [el("h3", {}, `Pending approvals (${pendingRows.length})`),
            table(["Kind", "Name"], pendingRows, null, "narrow"),
            pendingMachines.length ? el("p", {}, button("Review machines", () => show("machines"))) : null,
            pendingSecrets.length ? el("p", {}, button("Review secret approvals", () => show("secrets"))) : null]
          : null,
        driftCount
          ? table(["Kind", "Name", "Reason"], driftRows, null, "narrow drift-table")
          : null,
        diags.length
          ? [el("h3", {}, `Diagnostics (${diags.length})`), diagnosticsTable(diags)]
          : null,
      ].filter(Boolean);

      const attentionSection = el("section", { class: "attention", "aria-labelledby": "attention-title" },
        sectionHead("Needs attention", "attention-title",
          attentionCount ? el("span", { class: "badge warning count", "aria-label": `${attentionCount} items` }, String(attentionCount)) : null),
        el("p", { class: "section-desc" }, attentionBlocks.length ? "Drift, pending approvals and diagnostics that need a decision." : "Pending approvals, drift and diagnostics appear here."),
        attentionBlocks.length
          ? attentionBlocks
          : el("p", { class: "quiet", role: "status" }, checking
            ? "Still checking whether this machine matches the shared setup."
            : "Nothing needs attention: no pending approvals, no drift and no diagnostics."));
      const figure = attentionCount || !checking ? String(attentionCount) : "Checking";
      const sub = !checking ? attentionSub : attentionCount ? `${attentionSub}, still checking` : "Comparing this machine with the shared setup";
      return {
        count: attentionCount,
        sub,
        section: attentionSection,
        plate: plate("Needs attention", figure, sub, attentionCount > 0, checking && !attentionCount),
      };
    };

    const hasRemote = machines.some((m) => !m.is_current);
    const fleet = machines.length
      ? table(["Machine", "Version", "Status", "Last sync", hasRemote ? "Actions" : null].filter((h) => h !== null),
        machines.map((m) => [
          machineIdentity(m, m.is_current),
          el("code", { class: "data" }, m.version || "—"),
          machineState(m.status),
          lastSyncCell(m.last_sync, m.status),
          hasRemote ? (m.is_current ? "" : button("Sync", () => act(`Sync machine ${m.name} over SSH now?`, "machine/sync", { name: m.name }))) : null,
        ].filter((c) => c !== null)))
      : el("div", { class: "empty-state" },
        el("p", {},
          "No machines in fleet. To start a new fleet here, run ",
          el("code", {}, "muster init --only-detected --import"),
          ". To join an existing fleet, run ",
          el("code", {}, "muster join <url>"),
          ", or run ",
          el("code", {}, "muster machine add <host>"),
          " from an admin machine."),
        button("Open Machines", () => show("machines")));
    if (machines.length) fleet.setAttribute("class", "table-wrap board fleet-table" + (hasRemote ? " actions-end" : ""));

    // Honest agent summary: enabled/detected/available are three different
    // facts; none of them promises connectivity or authentication.
    const agentsList = (agentsData.result && agentsData.result.agents) || [];
    const agentRow = (a) => {
      const cell = (on, label) => el("span", { class: "state state-" + (on === "yes" ? "live" : "idle"), title: label },
        el("span", { class: "state-dot", "aria-hidden": "true" }), on === "yes" ? "Yes" : on === "no" ? "No" : "?");
      // `available` is the adapter's own platform support computation.
      const platformOk = a.available === true ? "yes" : a.available === false ? "no" : "unknown";
      return [
        el("span", {},
          el("span", { class: "board-name" }, a.id),
          a.experimental ? el("span", { class: "badge info" }, "experimental") : null),
        cell(a.enabled === true ? "yes" : "no", "Enabled in the shared config"),
        cell(a.detected === true ? "yes" : "no", "This agent's files were found on this machine"),
        cell(platformOk, "Supported on this platform"),
      ];
    };
    const agentsSection = el("section", { class: "board agents-board", "aria-labelledby": "agents-title" },
      sectionHead("Agents on this machine", "agents-title"),
      el("p", { class: "section-desc" },
        "Enabled comes from the shared config, detection only means the agent's files exist here, and availability is about the platform. None of these say the agent is signed in or reachable."),
      table(["Agent", "Enabled", "Detected", "This platform"],
        agentsList.map(agentRow), "No agents known."));

    const statusPill = state(s.enabled ? "live" : "idle", s.enabled ? "On" : "Off");
    if (s.enabled && s.backend) statusPill.setAttribute("title", `Runs in the background using ${s.backend}`);
    const statusText = !s.enabled ? "This machine only syncs when you click Sync now."
      : !s.interval_minutes ? "Checks for changes on a schedule"
        : s.interval_minutes === 60 ? "Checks for changes every hour"
          : `Checks for changes ${everyText(s.interval_minutes)}`;

    const manualDesc = hasRemote
      ? "Get the latest shared setup, apply it to this machine and sync reachable fleet machines over SSH."
      : "Get the latest shared setup and apply it to this machine now.";
    const manualPrompt = hasRemote
      ? "Sync this machine and reachable fleet machines now? Muster will apply the latest shared setup here and over SSH."
      : "Sync this machine now? Muster will get the latest shared setup and apply it.";
    const checklist = buildOnboardingChecklist(ob, Boolean(s.enabled));
    const checking = data.ok;
    let shown = attention(data, checking);
    const plates = (state) => [
      plate("Machines", String(machines.length), fleetSub),
      state.plate,
      plate("Last sync", syncFigure, syncSub, false, !r.sync)];
    const plateList = el("dl", { class: "plates", "aria-label": "Fleet status" }, plates(shown));
    const fleetHead = sectionHead("Fleet");
    render("Dashboard", [],
      plateList,
      checklist,
      shown.count > 0 ? shown.section : null,
      fleetHead,
      fleet,
      agentsSection,
      sectionHead("Automatic sync", "ops-title"),
      el("p", { class: "ops-intro" }, "Keeps this machine's AI agent setup (instructions, skills, MCP servers and secrets) matching your shared Muster setup."),
      el("section", { class: "ops", "aria-labelledby": "ops-title" },
        el("div", { class: "ops-row ops-manual" },
          el("div", { class: "ops-info" },
            el("span", { class: "ops-desc" }, manualDesc)),
          button("Sync now", () => act(manualPrompt, "sync"), "primary")),
        el("div", { class: "ops-row ops-periodic" },
          el("div", { class: "ops-info" },
            el("div", { class: "ops-heading" }, statusPill, el("span", { class: "ops-title" }, statusText))),
          el("div", { class: "ops-form" },
            el("label", { class: "ops-interval" },
              "Check every ", interval, " minutes"),
            intervalError,
            el("div", { class: "ops-controls" },
              enableBtn,
              s.enabled ? button("Turn off", () => act("Turn off automatic sync? This machine will only sync when you click Sync now.", "schedule/disable")) : "")))),
      shown.count > 0 ? null : shown.section);
    setCount(`${machines.length} ${machines.length === 1 ? "machine" : "machines"}`);
    if (!checking) return;
    // Not awaited: the page is usable while the check runs. Only the attention
    // plate and section change when it ends, so nothing typed here is lost.
    api("status").then((full) => {
      if (token !== undefined && token !== navToken) return;
      const before = shown;
      const focused = document.activeElement;
      const key = focused && before.section.contains(focused) ? focusKey() : null;
      shown = attention(Object.assign({}, full, { result: full.result || data.result }), false);
      plateList.replaceChildren(...plates(shown));
      before.section.remove();
      viewEl.insertBefore(shown.section, shown.count > 0 ? fleetHead : null);
      syncScrollRegions();
      if (key) restoreFocus(key);
      const announcer = $("#status-announcer");
      if (announcer) announcer.textContent = `${full.ok ? "Check finished" : "The check failed"}. ${shown.sub}.`;
    });
  },

  async providers(token) {
    const data = await api("providers");
    if (token !== undefined && token !== navToken) return;
    showCli("muster provider list");
    const providers = (data.result || {}).providers || [];
    const subscriptions = (data.result || {}).subscriptions || [];
    const field = (id, label, attrs) => el("label", { class: "field", for: id }, label + " ",
      el("input", Object.assign({ id, type: "text", autocomplete: "off" }, attrs || {})));
    const kind = el("select", { id: "provider-kind" },
      ["anthropic", "openai", "openai-compatible", "ollama", "google"].map((value) => el("option", { value }, value)));
    const kindField = el("label", { class: "field", for: "provider-kind" }, "Kind ", kind);
    const form = el("form", { id: "provider-form", class: "skill-form" },
      field("provider-id", "ID", { required: "", pattern: "[a-z0-9-]+" }),
      kindField,
      field("provider-url", "Base URL", { type: "url" }),
      field("provider-model", "Default model"),
      field("provider-key", "Key reference (not a key value)", { placeholder: "native://app/key or env://VARIABLE" }),
      el("button", { type: "submit", class: "btn primary" }, "Add provider"));
    form.addEventListener("submit", async (event) => {
      event.preventDefault();
      const body = { id: $("#provider-id").value.trim(), kind: kind.value };
      for (const [name, id] of [["base-url", "provider-url"], ["default-model", "provider-model"], ["key", "provider-key"]]) {
        const value = $("#" + id).value.trim();
        if (value) body[name] = value;
      }
      const submit = form.querySelector("button");
      await act("Add or replace this AI provider?", "provider/add", body, submit);
    });

    const agentList = ["claude", "codex", "opencode", "pi", "hermes", "antigravity", "cursor", "copilot"];
    const useProv = selectInput("Provider", providers.map((p) => p.id));
    const useAgent = selectInput("Agent", agentList);
    const useForm = el("div", { class: "skill-form" },
      labelled("Provider", useProv),
      labelled("Agent", useAgent),
      button("Set as default", () => {
        if (!useProv.value) return toast("Select a provider.");
        return act(`Set ${useProv.value} as default provider for ${useAgent.value}?`, "provider/use", { id: useProv.value, agent: useAgent.value });
      }, "primary"),
      button("Clear default", () => {
        return act(`Clear default provider for ${useAgent.value}?`, "provider/use", { agent: useAgent.value, clear: true });
      }));

    const agentName = { claude: "Claude", codex: "Codex" };
    const subscriptionRows = subscriptions.map((sub) => {
      const status = !sub.installed ? "Not installed" : sub.logged_in ? "Signed in" : "Not signed in";
      const tone = !sub.installed ? "" : sub.logged_in ? "success" : "warning";
      return [agentName[sub.agent] || sub.agent,
        el("span", { class: "badge " + tone }, status),
        sub.installed && !sub.logged_in ? el("code", {}, "muster provider login " + sub.agent) : ""];
    });
    const custom = el("details", Object.assign({ class: "custom-endpoints" }, providers.length ? { open: "" } : {}),
      el("summary", {}, "Custom endpoints (advanced)"),
      el("p", { class: "muted" }, "Only needed for API keys, proxies (LiteLLM, OpenRouter, Bedrock gateways), local models (Ollama), or agents without their own subscription (OpenCode, Pi)."),
      table(["ID", "Kind", "Base URL", "Default model", "Key reference", "Receiving agents", ""],
        providers.map((p) => [p.id, p.kind, p.base_url || "", p.default_model || "", p.key || "", (p.agents || []).join(", "),
          button("Remove", () => act(`Remove provider ${p.id}?`, "provider/rm", { id: p.id }), "danger")]),
        emptyCard("No custom providers configured",
          "Add a custom endpoint below if you use API keys, a proxy gateway like LiteLLM or OpenRouter, or local Ollama models.",
          el("div", { class: "empty-actions" }, button("Add a provider", () => {
            const input = $("#provider-id");
            if (input) {
              if (typeof input.scrollIntoView === "function") input.scrollIntoView({ behavior: "smooth", block: "center" });
              input.focus();
            }
          })))),
      el("h2", {}, "Default provider for agent"),
      useForm,
      el("h2", {}, "Add provider"), form);

    render("AI providers", [],
      el("h2", {}, "Subscriptions on this machine"),
      el("p", { class: "muted" }, "Claude Pro/Max and ChatGPT plan logins stay on this machine and need no setup here. To sign in, run the command in a terminal."),
      table(["Agent", "Status", "Sign in"], subscriptionRows,
        emptyCard("No subscription agents detected",
          "Install Claude Code or Codex on this machine to check subscription sign-in status here.")),
      custom,
      diagnostics(data));
  },

  async machines(token, ob) {
    const data = await api("machines");
    if (token !== undefined && token !== navToken) return;
    const r = data.result || {};
    const machines = r.machines || [];
    const pending = r.pending || [];
    const quorum = (p) => {
      const approvals = p.approvals || [];
      if (p.approvals_required === undefined) return "";
      return `${approvals.length}/${p.approvals_required}`
        + (approvals.length ? ` (${approvals.join(", ")})` : "");
    };
    const tags = (list) => ((list || []).length
      ? el("div", { class: "tags" }, list.map((a) => el("span", { class: "tag" }, a)))
      : el("span", { class: "muted" }, "—"));
    const hasRole = machines.some((m) => m.role);
    const hasProfile = machines.some((m) => m.profile);
    const hasActions = machines.some((m) => !m.is_current);
    const nameCell = (m, current) => machineIdentity(m, current);
    const statusCell = (m) => (m.status ? machineState(m.status) : el("span", { class: "muted" }, "—"));
    const addMachineBtn = button("Add a machine", () => openAddMachineDialog(ob), "primary");
    const assignMachine = selectInput("Machine", machines.map((m) => m.name));
    const assignRole = textInput("Role", { placeholder: "role (optional)" });
    const assignProfile = textInput("Profile", { placeholder: "profile (optional)" });
    const assignHost = textInput("SSH host", { placeholder: "user@host or alias (optional)" });
    const assignForm = machines.length
      ? el("div", { class: "skill-form" },
        labelled("Machine", assignMachine), labelled("Role", assignRole), labelled("Profile", assignProfile), labelled("SSH host", assignHost),
        button("Assign", () => {
          const body = { name: assignMachine.value };
          if (assignRole.value.trim()) body.role = assignRole.value.trim();
          if (assignProfile.value.trim()) body.profile = assignProfile.value.trim();
          if (assignHost.value.trim()) body.host = assignHost.value.trim();
          if (!body.role && !body.profile && !body.host) return toast("Enter a role, profile or SSH host to assign.");
          return act(`Assign ${[body.role && "role " + body.role, body.profile && "profile " + body.profile, body.host && "SSH host " + body.host].filter(Boolean).join(" and ")} to ${body.name}?`, "machine/assign", body);
        }, "primary"))
      : null;
    const headers = ["Machine", "Version", hasRole ? "Role" : null, hasProfile ? "Profile" : null, "Agents", "Status", "Last sync", hasActions ? "Actions" : null].filter((h) => h !== null);
    // Percentages for the fixed column layout; Actions fits Sync + Remove side by side.
    const colPct = { Machine: 20, Version: 8, Role: 10, Profile: 12, Agents: 30, Status: 12, "Last sync": 14, Actions: 16 };
    const widths = headers.map((h) => colPct[h]);
    render("Machines", [addMachineBtn],
      sectionHead("Enrolled"),
      table(headers,
        machines.map((m) => [nameCell(m, m.is_current),
          el("code", { class: "data" }, m.version || "—"),
          hasRole ? (m.role || el("span", { class: "muted" }, "—")) : null,
          hasProfile ? (m.profile || el("span", { class: "muted" }, "—")) : null,
          tags(m.agents),
          statusCell(m),
          lastSyncCell(m.last_sync, m.status),
          hasActions ? (m.is_current ? "" : el("span", { class: "actions" },
            button("Sync", () => act(`Sync machine ${m.name} over SSH now?`, "machine/sync", { name: m.name })),
            button("Remove", () => act(`Remove machine ${m.name}?`, "machine/rm", { name: m.name }), "danger"))) : null].filter((c) => c !== null)),
        emptyCard("No machines enrolled yet", "Run ", el("code", {}, "muster init --only-detected --import"), " on this machine to start a fleet, or ", el("code", {}, "muster machine add <host>"), " to enroll another machine over SSH."),
        "machines-table" + (hasActions ? " actions-end" : ""),
        widths),
      assignForm ? [sectionHead("Assign role or profile"), assignForm] : null,
      sectionHead("Pending enrollment requests"),
      el("p", { class: "section-desc" }, "Machines waiting for approval before they can join."),
      table(["Machine", "Version", "Agents", "Approvals", ""],
        pending.map((p) => [nameCell(p, false), el("code", { class: "data" }, p.version || "—"),
          tags(p.agents), quorum(p),
          el("span", { class: "actions" },
            button("Approve", () => act(`Approve enrollment of machine ${p.name}?`, "approve", { name: p.name })),
            button("Reject", () => act(`Reject the enrollment request of machine ${p.name}? Its recorded approvals are discarded.`, "reject", { name: p.name }), "danger"))]),
        emptyCard("No pending requests", "On the new machine, run ", el("code", {}, "muster join <url>"), ", or run ", el("code", {}, "muster machine add <host>"), " from an enrolled admin machine over SSH.")),
      diagnostics(data));
    setCount(`${machines.length} ${machines.length === 1 ? "machine" : "machines"}`
      + (pending.length ? `, ${pending.length} pending` : ""));
  },

  async team(token, ob) {
    const [members, groups] = await Promise.all([api("members"), api("groups")]);
    if (token !== undefined && token !== navToken) return;
    showCli("muster member list");
    const mList = (members.result && members.result.members) || [];
    const gList = (groups.result && groups.result.groups) || [];
    const teamMode = ob && typeof ob.team_mode === "boolean" ? ob.team_mode : mList.length > 0;

    const memberRows = mList.map((m) => {
      const actions = [];
      if (m.status === "pending") {
        actions.push(button("Approve", () => act(`Approve member ${m.name}?`, "member/approve", { name: m.name })));
        actions.push(button("Reject", () => act(`Reject member ${m.name}? Their invitation and recorded approvals are discarded.`, "member/reject", { name: m.name }), "danger"));
      } else {
        const nextRole = m.role === "admin" ? "member" : "admin";
        actions.push(button("Set profile", async () => {
          const next = await askPrompt(`Profile for ${m.name} (leave empty to clear):`, m.profile || "", "Set member profile", "Continue");
          if (next === null) return undefined;
          return act(`${next.trim() ? "Assign profile " + next.trim() : "Clear profile"} for ${m.name}?`, "member/profile", { name: m.name, profile: next.trim() });
        }));
        actions.push(button(`Make ${nextRole}`, () => act(`Change role of ${m.name} to ${nextRole}?`, "member/role", { name: m.name, role: nextRole })));
        actions.push(button("Remove", () => act(`Revoke member ${m.name} and all their machines?`, "member/rm", { name: m.name }), "danger"));
      }
      return [
        m.name, m.role, m.status, (m.groups || []).join(", "), m.profile || "",
        el("span", { class: "actions" }, actions),
      ];
    });

    const formatReaders = (readers) => {
      if (!readers || typeof readers !== "object") return "";
      const parts = [];
      const known = new Set(["machines", "members", "groups", "recipients"]);
      for (const key of ["machines", "members", "groups", "recipients"]) {
        const val = readers[key];
        if (Array.isArray(val) && val.length) parts.push(`${key}: ${val.join(", ")}`);
      }
      for (const [k, v] of Object.entries(readers)) {
        if (known.has(k)) continue;
        if (v && (!Array.isArray(v) || v.length)) {
          parts.push(`${k}: ${Array.isArray(v) ? v.join(", ") : v}`);
        }
      }
      return parts.join("; ") || "none";
    };

    const groupRows = gList.map((g) => {
      const gName = g.name || g.group || "";
      return [
        gName, formatReaders(g.readers), g.profile || "",
      ];
    });

    // Add member form
    const newMemberName = textInput("Member name", { placeholder: "alice", pattern: "[a-z0-9-]+" });
    const newMemberRole = selectInput("Role", ["member", "admin"]);
    const newMemberProfile = textInput("Profile (optional)", { placeholder: "profile (optional)" });
    const addMemberForm = el("div", { class: "skill-form" },
      labelled("Name", newMemberName),
      labelled("Role", newMemberRole),
      labelled("Profile", newMemberProfile),
      button("Invite member", () => {
        const name = newMemberName.value.trim();
        if (!name) return toast("Enter a member name.");
        const role = newMemberRole.value;
        const profile = newMemberProfile.value.trim();
        const ctx = triggerCtx;
        triggerCtx = null;
        if (ctx) ctx.claimed = true;
        return (async () => {
          if (!(await askConfirm(`Invite ${name} as ${role}${profile ? " with profile " + profile : ""}?`, "Invite member", "Invite"))) return;
          const run = async () => {
            const added = await api("member/add", { confirm: true, name, role });
            if (!added.ok) toast(failMessage(added));
            else if (profile) {
              const set = await api("member/profile", { confirm: true, name, profile });
              if (!set.ok) toast(failMessage(set));
            }
            await show(current);
          };
          return ctx ? busy(ctx.node, run, ctx.gate) : run();
        })();
      }, "primary"));

    // Create group form
    const newGroupName = textInput("Group name", { placeholder: "dev", pattern: "[a-z0-9-]+" });
    const newGroupProfile = textInput("Profile (optional)", { placeholder: "profile (optional)" });
    const createGroupForm = el("div", { class: "skill-form" },
      labelled("Group", newGroupName),
      labelled("Profile", newGroupProfile),
      button("Create group", () => {
        const name = newGroupName.value.trim();
        if (!name) return toast("Enter a group name.");
        const body = { group: name };
        if (newGroupProfile.value.trim()) body.profile = newGroupProfile.value.trim();
        return act(`Create group ${name}?`, "group/create", body);
      }, "primary"));

    // Grant / revoke reader form
    const grantGroup = selectInput("Group", gList.map((g) => g.name || g.group || ""));
    const grantReader = textInput("Reader", { placeholder: "alice or vps (member, machine or group)" });
    const grantForm = gList.length
      ? el("div", { class: "skill-form" },
        labelled("Group", grantGroup),
        labelled("Reader", grantReader),
        button("Grant access", () => {
          const reader = grantReader.value.trim();
          if (!reader) return toast("Enter a reader (member, machine or group name).");
          return act(`Grant ${reader} access to group ${grantGroup.value}?`, "group/grant", { group: grantGroup.value, reader });
        }, "primary"),
        button("Revoke access", () => {
          const reader = grantReader.value.trim();
          if (!reader) return toast("Enter a reader to revoke.");
          return act(`Revoke ${reader} access from group ${grantGroup.value}?`, "group/revoke", { group: grantGroup.value, reader });
        }, "danger"))
      : null;

    const soloCallout = !teamMode
      ? el("div", { class: "callout callout-info", role: "note" },
        el("strong", {}, "Solo mode"),
        el("p", {}, "You are currently in solo mode (implicit owner). Inviting your first member activates team mode."))
      : null;

    render("Members & groups", [],
      soloCallout,
      el("h2", {}, "Members"), table(["Name", "Role", "Status", "Groups", "Profile", ""], memberRows,
        emptyCard("No members configured",
          "Invite teammates when you want to share secrets and manage role-based access across multiple people.",
          el("div", { class: "empty-actions" }, button("Invite first member", () => {
            if (typeof newMemberName.scrollIntoView === "function") newMemberName.scrollIntoView({ behavior: "smooth", block: "center" });
            newMemberName.focus();
          })))),
      el("h3", {}, "Invite member"), addMemberForm,
      el("h2", {}, "Groups"), table(["Group", "Readers", "Profile"], groupRows,
        emptyCard("No groups configured",
          "Groups scope which people and machines can decrypt a set of vault secrets.",
          el("div", { class: "empty-actions" }, button("Create first group", () => {
            if (typeof newGroupName.scrollIntoView === "function") newGroupName.scrollIntoView({ behavior: "smooth", block: "center" });
            newGroupName.focus();
          })))),
      el("h3", {}, "Create group"), createGroupForm,
      grantForm ? [el("h3", {}, "Grant or revoke group access"), grantForm] : null,
      diagnostics(members), diagnostics(groups));
  },

  async connections(token) {
    const [data, providers] = await Promise.all([api("connections"), api("connection/providers")]);
    if (token !== undefined && token !== navToken) return;
    showCli("muster connection list");
    const connections = Array.isArray(data.result) ? data.result : [];
    const catalog = Array.isArray(providers.result) ? providers.result : [];
    const STATE = {
      active: ["success", "Active"],
      expiring: ["warning", "Expires soon"],
      needs_reconnect: ["danger", "Needs reconnect"],
      not_connected: ["", "Not connected here"],
      unreadable: ["danger", "Unreadable"],
    };
    const stateCell = (c) => {
      const [tone, label] = STATE[c.state] || ["", c.state || "unknown"];
      return el("span", {},
        el("span", { class: "badge " + tone, "data-state": c.state || "" }, label),
        c.message ? el("p", { class: "muted" }, c.message) : null);
    };
    const connectionRows = connections.map((c) => [
      el("code", {}, c.reference),
      c.service || "",
      stateCell(c),
      timeCell(c.expires_at),
      (c.allow || []).length ? (c.allow || []).join(", ") : el("span", { class: "muted" }, "no agent yet"),
      el("div", { class: "actions" },
        c.state !== "active" && c.service ? button("Reconnect", () => startConnect(c.service, c.id)) : null,
        button("Disconnect", () => act(`Disconnect ${c.reference}? Muster revokes its access at the provider when it can and deletes the tokens.`, "connection/rm", { id: c.id }), "danger")),
    ]);
    const providerRows = catalog.map((p) => [
      el("strong", {}, p.display_name),
      p.app_configured
        ? el("span", { class: "badge success" }, "App configured")
        : el("span", {}, el("span", { class: "badge" }, "No app yet"),
          el("p", { class: "muted" }, "Register an OAuth app, then pipe its client id and secret, one per line, to:"),
          commandBlock(`muster connection app ${p.id} --value-stdin`)),
      (p.default_scopes || []).join(" ") || el("span", { class: "muted" }, "—"),
      el("div", { class: "actions" },
        p.app_configured ? button("Connect", () => startConnect(p.id), "primary") : null,
        p.setup_url ? el("a", { href: p.setup_url, target: "_blank", rel: "noopener noreferrer", class: "btn" }, "Register app") : null),
    ]);
    render("Connections", [],
      el("p", {}, "Connect an account instead of pasting an API key. Muster stores the tokens encrypted on this machine, renews them, and agents use them through secret_fetch without seeing them."),
      el("h2", {}, "Connected accounts"),
      table(["Reference", "Service", "State", "Access token expires", "Allowed agents", ""], connectionRows,
        emptyCard("No connections yet", "Press Connect next to a provider below.")),
      el("h2", {}, "Providers"),
      table(["Provider", "OAuth app", "Default scopes", ""], providerRows),
      diagnostics(data), diagnostics(providers));
  },

  async secrets(token) {
    const [data, requests, leases, remote] = await Promise.all([
      api("secrets"), api("secret/requests"), api("secret/leases"), api("remote-agents"),
    ]);
    if (token !== undefined && token !== navToken) return;
    showCli("muster secret list");
    const secrets = Array.isArray(data.result) ? data.result : [];
    const policyCell = (s) => {
      // The four states are distinct on purpose: "no policy" (deny by
      // default, human CLI can still reveal), "approval only" (no allow
      // list, but a per-use approval requirement), "deny all" (explicit
      // empty allow) and a list of allowed agents.
      const entries = s.allow || [];
      const approvalNote = s.approval === "each"
        ? ` · per-use approval (${s.approval_ttl || "15m"})` : "";
      const badge = (cls, label, title) => el("span", { class: "badge " + cls, title: title || "" }, label);
      if (s.policy_state === "deny_all") {
        return el("span", {}, badge("warning", "deny all", "Explicit allow = []: no agent may receive it"), approvalNote ? el("span", { class: "muted" }, approvalNote) : null);
      }
      if (s.policy_state === "approval_only") {
        return el("span", {}, badge("", "no allow list", "No allow list is declared: agents never receive it; the per-use approval policy still applies"),
          approvalNote ? el("span", { class: "muted" }, approvalNote) : null);
      }
      if (s.policy_state === "allows" && entries.length) {
        return el("span", {}, badge("success", `allowed: ${entries.join(", ")}`, "These agents may receive the secret; agent@project only in that project"),
          approvalNote ? el("span", { class: "muted" }, approvalNote) : null);
      }
      return el("span", {}, badge("", "no policy", "No policy declared: agents never receive it; the human CLI still can"));
    };
    render("Secrets", [
      button("New secret", () => openSecretEdit(), "primary"),
      button("Check providers", async () => {
        const check = await api("secret/check");
        if (!check.ok) toast(failMessage(check));
        else {
          const list = (check.result && check.result.providers) || [];
          const bad = list.filter((p) => p.available === false);
          const summary = `${list.length - bad.length} of ${list.length} secret providers available.`;
          if (bad.length) {
            toast(summary + "\n" + bad.map((p) => `${p.provider}: ${p.message || p.code || "unavailable"}`).join("\n"));
          } else {
            toast(summary, "info");
          }
        }
      }),
    ],
      el("p", {}, "Metadata only. Revealing a value needs explicit confirmation and is recorded."),
      table(["Reference", "Access policy", "Updated", "By", "Readers", ""],
        secrets.map((s) => [s.reference, policyCell(s), timeCell(s.updated_at), s.updated_by || "",
          (s.readers || []).map((r) => r.machine || r.recipient).join(", "),
          el("div", { class: "actions" },
            button("Edit policy", () => openPolicyEdit(s)),
            button("Reveal…", () => openReveal(s.reference)),
            button("Change value", () => openSecretEdit(s.reference)),
            button("Delete", () => act(`Delete secret ${s.reference}?`, "secret/rm", { path: s.reference }), "danger"))]),
        emptyCard("No secrets yet",
          "Store API keys and tokens encrypted with age; agents only receive secrets you explicitly allow.",
          el("div", { class: "empty-actions" }, button("New secret", () => openSecretEdit(), "primary")))),
      el("h2", {}, "Secret approvals"),
      el("p", {}, "Approve access for the configured duration. Revoking prevents new reveals; agents may retain keys already received."),
      table(["Pending reference", "Agent", "Requested", ""],
        (requests.result || []).map((r) => [r.reference, r.project ? `${r.agent}@${r.project}` : r.agent, timeCell(new Date(r.requested_at * 1000).toISOString()),
          el("div", { class: "actions" },
            button("Approve", () => secretApproval("approve", r.id)),
            button("Deny", () => secretApproval("deny", r.id), "danger"))]),
        "No pending requests."),
      el("h3", {}, "Active approvals"),
      table(["Approved reference", "Agent", "Expires", ""],
        (leases.result || []).map((l) => [l.reference, l.project ? `${l.agent}@${l.project}` : l.agent, timeCell(new Date(l.expires_at * 1000).toISOString()),
          button("Revoke", () => secretApproval("revoke", l.id))]),
        "No active approvals."),
      el("h2", { id: "remote-agents" }, "Remote agents"),
      el("p", {}, "Agents outside this machine (Claude web, Hermes, OpenClaw) connect to `muster mcp --http` with a bearer token. "
        + "They use secrets through secret_fetch and never receive the value. Revoking cuts the next request."),
      el("div", { class: "actions" }, button("New remote agent", () => openRemoteAgentAdd(), "primary")),
      table(["Identity", "Status", "Label", "Last used", ""],
        ((remote.result && remote.result.agents) || []).map((a) => [a.id,
          el("span", { class: "badge " + (a.status === "active" ? "success" : a.status === "revoked" ? "warning" : "") }, a.status),
          a.label || "", a.last_used_at ? timeCell(a.last_used_at) : "never",
          a.status === "active"
            ? button("Revoke", () => act(`Revoke remote agent ${a.id}? Its next request is refused.`, "remote-agent/revoke", { id: a.id }), "danger")
            : button("New token", () => openRemoteAgentAdd(a.id))]),
        "No remote agents yet."),
      diagnostics(data), diagnostics(requests), diagnostics(leases), diagnostics(remote));
  },

  async effective(token) {
    const data = await api("effective");
    if (token !== undefined && token !== navToken) return;
    const r = data.result || {};
    // `instructions` is a list of sources (user scope plus, with --project,
    // the project scope); a single object is tolerated from older payloads.
    const instructions = Array.isArray(r.instructions)
      ? r.instructions
      : r.instructions && r.instructions.source ? [r.instructions] : [];
    const skills = Array.isArray(r.skills) ? r.skills : [];
    const mcp = Array.isArray(r.mcp) ? r.mcp : [];
    const subagents = Array.isArray(r.subagents) ? r.subagents : [];
    const providers = Array.isArray(r.providers) ? r.providers : [];
    const entries = [
      ...instructions.map((i) => ["Instructions", i.source, i.layer, i]),
      ...skills.map((s) => ["Skill", s.name, s.origin, s]),
      ...mcp.map((s) => ["MCP", s.name, s.layer, s]),
      ...subagents.map((s) => ["Subagent", s.name, s.layer, s]),
      ...providers.map((p) => {
        // Metadata and origin, no secret values: `key` is a reference.
        const meta = [p.kind, p.default_model, p.key].filter(Boolean).join(" · ");
        return ["Provider", p.id, [p.layer, meta].filter(Boolean).join(" · "), p];
      }),
    ];
    const extras = r.extra_on_disk || {};
    const totals = r.totals || {};
    const ids = [...new Set([...Object.keys(totals), ...Object.keys(extras),
      ...entries.flatMap((entry) => Object.keys(entry[3].adapters || {}))])].sort();
    const rows = entries.map(([kind, name, origin, entry]) => [kind, name || "", origin || "",
      ...ids.map((id) => {
        const state = (entry.adapters || {})[id]?.state;
        return state ? el("span", { class: "badge " + (state === "drifted" || state === "missing" ? "danger" : "") }, state) : "—";
      })]);
    const layers = Array.isArray(r.layers) ? r.layers : [];
    const warnings = Array.isArray(r.warnings) ? r.warnings : [];
    render("Effective", [],
      el("h2", {}, "Layers"),
      table(["Kind", "Name"], layers.map((layer) => [layer.kind || "", layer.name || ""]), "No layers."),
      el("h2", {}, "Configuration by adapter"),
      table(["Type", "Name", "Origin", ...ids], rows,
        emptyCard("No agent configuration yet",
          "Shared instructions (AGENTS.md), skills, MCP servers, and providers appear here once configured.",
          el("div", { class: "empty-actions" },
            button("Open Skills", () => show("skills")),
            button("Open Profiles & diff", () => show("profiles"))))),
      el("h2", {}, "Approximate tokens"),
      table(["Adapter", "Tokens"], Object.entries(totals).map(([id, count]) => [id, count]), "No token totals."),
      el("h2", {}, "Unmanaged extras on disk"),
      table(["Adapter", "Names"], Object.entries(extras).map(([id, names]) => [id, Array.isArray(names) ? names.join(", ") : ""]), "No unmanaged extras."),
      warnings.length ? el("div", {}, el("h2", {}, "Warnings"), el("ul", {}, warnings.map((warning) => el("li", {}, typeof warning === "string" ? warning : JSON.stringify(warning))))) : null,
      diagnostics(data));
  },

  async skills(token) {
    const [data, usage] = await Promise.all([api("skills"), api("usage")]);
    if (token !== undefined && token !== navToken) return;
    const r = data.result || {};
    const skills = r.skills || [];
    updateSkillsDot(r);
    const badgeClass = {
      local: "", up_to_date: "success", update_available: "info",
      deprecated: "warning", upstream_removed: "danger", unknown: "",
    };
    const statusLabel = {
      local: "own", up_to_date: "up to date", update_available: "update available",
      deprecated: "deprecated", upstream_removed: "removed upstream", unknown: "unknown",
    };
    const hasModifiedSubscribed = skills.some((s) => s.origin !== "local" && (s.modified || s.status === "modified"));
    const rows = skills.map((s) => {
      const isModified = Boolean(s.modified || s.status === "modified");
      const status = el("span", { class: "badge " + (badgeClass[s.status] || "") }, statusLabel[s.status] || s.status);
      if (s.reason) status.setAttribute("title", s.reason);
      // `enabled` is absent from older payloads: treat that as enabled.
      const enabled = s.enabled !== false;
      const actions = [
        enabled
          ? button("Disable", () => act(`Disable skill ${s.name}?`, "disable", { item: `skill:${s.name}` }))
          : button("Enable", () => act(`Enable skill ${s.name}?`, "enable", { item: `skill:${s.name}` })),
        button("Edit", () => openSkillEdit(s.name)),
        button(s.customized ? "Clear customization" : "Customize", () => customizeSkill(s)),
      ];
      if (s.origin === "local" && (!s.locked || isModified)) {
        actions.push(button("Pin", () => act(`Approve the current contents of ${s.name} (pin in skills.lock)?`, "skills/pin", { name: s.name })));
      }
      if (s.status === "upstream_removed") {
        actions.push(button("Keep as own", () => act(`Keep ${s.name} as an own skill and stop following ${s.origin}?`, "skills/rm", { name: s.name, detach: true })));
        actions.push(button("Delete", () => act(`Delete skill ${s.name} and its files?`, "skills/rm", { name: s.name }), "danger"));
      } else {
        if (s.origin !== "local" && isModified) {
          actions.push(button("Keep as own", () => act(`Keep ${s.name} as an own skill and stop following ${s.origin}? Your local changes will be preserved.`, "skills/rm", { name: s.name, detach: true })));
        }
        if (s.origin !== "local") actions.push(button("Update", () => updateSkill(s)));
        actions.push(button("Remove", () => act(`Delete skill ${s.name} and its files?`, "skills/rm", { name: s.name }), "danger"));
      }
      const nameCell = s.customized
        ? el("span", {}, s.name, " ", el("span", { class: "badge info", title: "Has a local overlay on top of the base skill" }, "customized"))
        : s.name;
      return [
        nameCell,
        el("span", { class: "badge" + (s.origin === "local" ? "" : " info") }, s.origin === "local" ? "own" : s.origin),
        s.version || "",
        timeCell(s.updated_at),
        el("span", { class: "state state-" + (enabled ? "live" : "idle") },
          el("span", { class: "state-dot", "aria-hidden": "true" }), enabled ? "Enabled" : "Disabled"),
        el("span", { class: "skill-status" },
          status,
          isModified ? el("span", { class: "badge warning", title: "Edited locally since it was vendored. Use Keep as own (muster skill rm --detach) to keep your edits as an own skill, or Customize (muster skill customize) so upstream updates don't overwrite them." }, "modified") : ""),
        el("span", { class: "actions" }, actions),
      ];
    });
    const unmanagedRows = (r.unmanaged || []).map((u) => {
      const src = u.source || null;
      const btn = src
        ? button("Subscribe", () => act(`Subscribe to ${src.name} for skill ${u.name}? Muster will follow the upstream repository and replace the on-disk copy.`, "skills/import", { name: u.name, adapter: u.adapter }))
        : button("Import as own", () => act(`Import skill ${u.name} into Muster as an own skill?`, "skills/import", { name: u.name, adapter: u.adapter }));
      if (!u.valid) {
        btn.disabled = true;
      }
      return [
        u.name,
        src ? src.name : "own",
        (u.adapters || []).join(", "),
        u.valid ? (u.description || "") : el("span", { class: "badge warning" }, u.problem || "missing SKILL.md frontmatter"),
        btn,
      ];
    });
    const name = el("input", { type: "text", placeholder: "new-skill", "aria-label": "Skill name" });
    const description = el("input", { type: "text", placeholder: "Description", "aria-label": "Skill description" });
    const url = el("input", { type: "url", placeholder: "https://github.com/org/skills", "aria-label": "Repository URL" });
    const path = el("input", { type: "text", placeholder: "path (optional)", "aria-label": "Skills directory in the repository" });
    const include = el("input", { type: "text", placeholder: "only: a,b (optional)", "aria-label": "Skills to include" });
    render("Skills", [
      button("Check repositories", async () => {
        const checked = await api("skills/check", {});
        if (!checked.ok) toast(failMessage(checked));
        await show("skills");
      }, "primary"),
      button("Update all", () => updateAll()),
      button(r.auto_update ? "Auto-update: on" : "Auto-update: off", () => act(
        r.auto_update
          ? "Turn off automatic skill updates during sync?"
          : "Apply upstream updates of subscribed skills automatically during sync? Locally edited skills are never overwritten.",
        "skills/auto-update", { state: r.auto_update ? "off" : "on" })),
    ],
      el("p", {}, r.checked_at ? `Last upstream check: ${formatTime(r.checked_at)}.` : "Upstream sources not checked yet on this machine."),
      hasModifiedSubscribed
        ? el("p", { class: "section-desc" },
          "Locally modified subscribed skills are protected from overwrite. Click \"Keep as own\" (or run ",
          el("code", {}, "muster skill rm <name> --detach"),
          ") to keep your edits as an own skill, or move your additions into \"Customize\" (",
          el("code", {}, "muster skill customize <name> --append <text>"),
          ", followed by ",
          el("code", {}, "muster sync"),
          " to apply to agent files) and then update with --force.")
        : null,
      // Fixed column widths keep the Name column readable at ~1280px and let
      // the action buttons wrap instead of crushing every other column.
      table(["Name", "Origin", "Version", "Updated", "State", "Status", ""], rows,
        "No skills yet. Add one below.", "skills-table", [20, 10, 10, 14, 10, 12]),
      el("h2", {}, "On disk, not managed by Muster"),
      el("p", {}, "Skills installed directly in an agent's skills folder. Skills installed from a known repository are subscribed, so they keep receiving updates; the rest are copied into your config repo as own skills. The original files stay untouched."),
      (r.unmanaged || []).some((u) => u.valid) ? el("p", {}, button("Import all", () => importAll())) : null,
      table(["Name", "Source", "Found in", "Description", ""], unmanagedRows, "No unmanaged skills found on disk."),
      el("h2", {}, "Usage"),
      (() => {
        const u = usage.result || {};
        const scanned = Object.entries(u.sessions_scanned || {})
          .map(([a, count]) => `${a}: ${count}`)
          .join(", ");
        const unsupp = (Array.isArray(u.sources) ? u.sources : [])
          .filter((s) => s.status === "unsupported")
          .map((s) => s.agent)
          .join(", ");
        const coverageMsg = (Object.values(u.sessions_scanned || {}).reduce((a, b) => a + b, 0) === 0)
          ? "No transcript sessions scanned yet on this machine."
          : `Sessions scanned: ${scanned || "none"}${unsupp ? ` (unsupported: ${unsupp})` : ""}.`;
        const items = (u.items || []).filter((it) => it.uses > 0).map((it) => [it.kind, it.name, String(it.uses), timeCell(it.last_used)]);
        const unused = (u.unused || []).map((it) => [it.kind, it.name, it.suggestion || "—"]);
        return el("div", { class: "usage-section" },
          el("p", { class: "coverage-note" }, coverageMsg),
          el("h3", {}, "Active items"),
          table(["Kind", "Name", "Uses", "Last used"], items, "No active item usage recorded."),
          el("h3", {}, "Unused items"),
          table(["Kind", "Name", "Suggestion"], unused, "No unused items flagged for pruning."));
      })(),
      diagnostics(usage),
      el("h2", {}, "Add an own skill"),
      el("div", { class: "skill-form" }, name, description,
        button("Create", () => act(`Create skill ${name.value}?`, "skills/add", { name: name.value, description: description.value || undefined }))),
      el("h2", {}, "Subscribe to a repository"),
      el("div", { class: "skill-form" }, url, path, include,
        button("Subscribe", () => act(`Subscribe to ${url.value}?`, "skills/add", {
          url: url.value,
          path: path.value || undefined,
          include: include.value ? include.value.split(",").map((x) => x.trim()).filter(Boolean) : undefined,
        }))),
      diagnostics(data));
  },

  async profiles(token) {
    const [planData, listData, mcpData] = await Promise.all([api("plan?unchanged=0"), api("profiles"), api("mcp-servers")]);
    if (token !== undefined && token !== navToken) return;
    const preview = planPreview(planData);
    const profiles = (listData.result && listData.result.profiles) || [];
    const servers = (mcpData.result && mcpData.result.servers) || [];
    const usage = (u) => {
      const used = u || {};
      const parts = [];
      if (used.groups && used.groups.length) parts.push(`groups: ${used.groups.join(", ")}`);
      if (used.members && used.members.length) parts.push(`members: ${used.members.join(", ")}`);
      if (used.machines && used.machines.length) parts.push(`machines: ${used.machines.join(", ")}`);
      return parts.join("; ") || "unused";
    };
    render("Profiles & diff preview", [
      button("New profile", () => openProfileEdit(null), "primary"),
      button("Apply (sync)", preview.apply),
      button("Refresh", () => show("profiles")),
    ],
      el("p", {}, "Agent profiles and MCP servers declared in muster.toml. Every edit shows its diff before saving."),
      el("h2", {}, "Agent profiles"),
      table(["Name", "Assigned to", ""], profiles.map((p) => [
        p.name, usage(p.used_by),
        el("span", { class: "actions" },
          button("Edit", () => openProfileEdit(p.name)),
          button("Remove", () => act(`Remove profile ${p.name}?`, "profile/rm", { name: p.name }), "danger")),
      ]), emptyCard("No profiles yet",
        "Profiles override agent models, instructions, or MCP servers for specific machines, members, or groups.",
        el("div", { class: "empty-actions" }, button("New profile", () => openProfileEdit(null), "primary")))),
      diagnostics(listData),
      el("h2", {}, "MCP servers"),
      table(["Name", "Transport", "Target", "Env / headers", "State", ""], servers.map((s) => {
        const server = s.server || {};
        const settings = Object.entries(server.env || {}).map(([k, v]) => `${k}=${v}`)
          .concat(Object.entries(server.headers || {}).map(([k, v]) => `${k}=${v}`));
        const enabled = s.enabled !== false;
        const actions = [
          enabled
            ? button("Disable", () => act(`Disable MCP server ${s.name}?`, "disable", { item: `mcp:${s.name}` }))
            : button("Enable", () => act(`Enable MCP server ${s.name}?`, "enable", { item: `mcp:${s.name}` })),
          button("Edit", () => openMcpEdit(s)),
          button("Remove", () => act(`Remove MCP server ${s.name}?`, "mcp-server/rm", { name: s.name }), "danger"),
        ];
        return [s.name, s.transport, server.command || server.url || "", settings.join(", "),
          el("span", { class: "state state-" + (enabled ? "live" : "idle") },
            el("span", { class: "state-dot", "aria-hidden": "true" }), enabled ? "Enabled" : "Disabled"),
          el("span", { class: "actions" }, actions)];
      }), emptyCard("No MCP servers declared",
        "Declare shared stdio or remote MCP servers below so Muster syncs them across your enabled agents.",
        el("div", { class: "empty-actions" }, button("Add MCP server", () => {
          const input = $("#mcp-name");
          if (input) {
            if (typeof input.scrollIntoView === "function") input.scrollIntoView({ behavior: "smooth", block: "center" });
            input.focus();
          }
        })))),
      mcpForm(),
      el("pre", { id: "mcp-diff", hidden: true }, ""),
      el("p", { id: "mcp-error", class: "form-error", role: "alert" }),
      diagnostics(mcpData),
      el("h2", {}, "Plan preview"),
      preview.box);
  },

  async history(token) {
    const data = await api("history?limit=" + HISTORY_PAGE);
    if (token !== undefined && token !== navToken) return;
    const r = data.result || {};
    const commits = r.commits || [];
    render("History & generations", [],
      el("h2", {}, "Generations"),
      historyTable("generations", r, ["#", "Created", "Kind", "Files", ""], (g) => [
        g.number, timeCell(g.created_at), g.rollback_of ? `${g.kind} of ${g.rollback_of}` : g.kind, g.file_count,
        button("Roll back", () => act(`Restore generation ${g.number}?`, "rollback", { generation: g.number })),
      ], "No generations yet."),
      el("h2", {}, "Events"),
      el("p", { class: "section-desc" }, "Local audit trail of sensitive actions on this machine. The actor is what the local process recorded, not a cryptographically verified identity."),
      historyTable("events", r, ["When", "Action", "Subject", "Actor"], (e) => [timeCell(e.at), e.action, e.subject,
        e.actor ? el("code", { class: "data" }, e.actor) : el("span", { class: "muted" }, "unknown")], "No events recorded."),
      el("h2", {}, "Config repository commits (unverified Git metadata)"),
      el("p", { class: "section-desc" }, "Git commit authors and Muster-Actor trailers are unverified Git metadata for audit visibility only. Cryptographically verified fleet authority lives in fleet.state.json (`muster trust show`)."),
      table(["Commit", "When", "Summary", "Claimed actor (trailer)", "Git author (unverified)"], commits.map((c) => [
        el("code", { class: "data", title: c.commit || "" }, c.short_commit || c.commit || ""),
        timeCell(c.committed_at),
        c.subject || "",
        c.muster_actor ? el("code", { class: "data" }, c.muster_actor) : el("span", { class: "muted" }, "—"),
        c.git_author || `${c.git_author_name || ""}${c.git_author_email ? ` <${c.git_author_email}>` : ""}`,
      ]), "No Git commits recorded."),
      diagnostics(data));
  },

  async proposals(token) {
    const data = await api("proposals");
    if (token !== undefined && token !== navToken) return;
    const list = Array.isArray(data.result) ? data.result : [];
    const path = textInput("File path", { placeholder: "skills/review/SKILL.md" });
    const message = textInput("Message", { placeholder: "Why this change (optional)" });
    const contents = el("textarea", { rows: "6", spellcheck: "false", "aria-label": "Proposed file contents", placeholder: "Proposed file contents" });
    const form = el("div", { class: "skill-form" },
      labelled("Path", path), labelled("Message", message), labelled("Contents", contents),
      button("Propose change", () => {
        if (!path.value.trim()) return toast("Enter the file path in the config repository.");
        const body = { path: path.value.trim(), contents: contents.value };
        if (message.value.trim()) body.message = message.value.trim();
        return act(`Record a proposal for ${body.path}?`, "proposal/create", body);
      }, "primary"));
    render("Proposals", [],
      table(["ID", "Path", "Message", "Created", ""], list.map((p) => [
        el("code", {}, p.id || ""), p.path || "", p.message || "", timeCell(p.created_at),
        button("Accept", () => act(`Apply proposal ${p.id} to the config repository?`, "proposal/accept", { id: p.id }), "primary"),
      ]), emptyCard("No pending proposals",
        "Proposals stage file changes for review before applying them to your config repository.",
        el("div", { class: "empty-actions" }, button("Create a proposal", () => {
          if (typeof path.scrollIntoView === "function") path.scrollIntoView({ behavior: "smooth", block: "center" });
          path.focus();
        })))),
      el("h2", {}, "New proposal"), form,
      diagnostics(data));
    setCount(list.length ? `${list.length} pending` : "");
  },

  async why(token) {
    const query = textInput("Text to find", { placeholder: "text or regular expression" });
    const regex = el("input", { type: "checkbox", "aria-label": "Regular expression" });
    const results = el("div", { class: "why-results" }, el("p", { class: "quiet" }, "Enter text to find where agents get it from."));
    let searches = 0;
    const run = async () => {
      const text = query.value.trim();
      if (!text) return;
      // An answer is dropped when the user left the view or searched again.
      const view = navToken;
      const number = searches += 1;
      const stale = () => view !== navToken || number !== searches;
      const params = new URLSearchParams({ text });
      if (regex.checked) params.set("regex", "true");
      const search = (limit) => {
        params.set("limit", String(limit));
        return api("why?" + params.toString());
      };
      const data = await search(WHY_PAGE);
      if (stale()) return;
      showCli(data.cli || `muster why ${text}`);
      results.replaceChildren(...[
        data.ok ? null : el("p", { class: "form-error", role: "alert" }, failMessage(data)),
        whyMatches(data, search, stale),
      ].flat().filter(Boolean));
      syncScrollRegions();
    };
    query.addEventListener("keydown", (event) => { if (event.key === "Enter") run(); });
    if (token !== undefined && token !== navToken) return;
    render("Find context", [],
      el("div", { class: "skill-form" },
        labelled("Search", query),
        el("label", { class: "check" }, regex, " Regular expression"),
        button("Search", run, "primary")),
      results);
  },

  async doctor(token) {
    const data = await api("doctor");
    if (token !== undefined && token !== navToken) return;
    const r = data.result || {};
    const diags = collectDiagnostics(data);
    const errors = diags.filter((d) => d.severity === "error").length;
    const warnings = diags.filter((d) => d.severity === "warning").length;
    const summaryText = errors > 0
      ? `Problems found (${errors} ${errors === 1 ? "error" : "errors"}${warnings ? `, ${warnings} ${warnings === 1 ? "warning" : "warnings"}` : ""}).`
      : warnings > 0
        ? `Healthy with ${warnings} ${warnings === 1 ? "warning" : "warnings"}.`
        : (r.healthy === false ? "Problems found." : "Healthy.");
    const checkTone = { ok: "success", warning: "warning", error: "danger" };
    const fixes = r.fixes || [];
    const runFixes = async () => {
      const res = await act(
        "Run `muster doctor --fix`? Safe repairs (such as tightening key permissions and re-applying drifted agent configs) will be applied; manual edits to Muster-managed config keys will be overwritten.",
        "doctor",
        { fix: true }
      );
      if (res && res.ok) {
        const applied = ((res.result && res.result.fixes) || []).filter((f) => f.applied);
        if (applied.length) {
          toast(
            `Applied ${applied.length} ${applied.length === 1 ? "fix" : "fixes"}: `
              + applied.map((f) => `${f.action}${f.consequence ? ` (${f.consequence})` : ""}`).join("; "),
            "info",
            true
          );
        } else {
          const infoDiag = (res.diagnostics || []).find((d) => d.code === "no_automatic_fixes" || d.code === "fixes_applied");
          toast(
            infoDiag
              ? (infoDiag.suggestion ? `${infoDiag.message} ${infoDiag.suggestion}` : infoDiag.message)
              : "No automatic repairs applied. Review any remaining warnings or errors below.",
            "info",
            true
          );
        }
      }
    };
    render("Doctor", [button("Apply safe fixes", runFixes, "primary")],
      el("p", {}, summaryText),
      table(["Check", "Status"], (r.checks || []).map((c) => [
        c.name,
        el("span", { class: "badge " + (checkTone[c.status] || "") }, c.status),
      ]), "No checks reported."),
      fixes.length
        ? [
          el("h2", {}, "Available repairs"),
          table(["Code", "Repair", "Consequence", "Status"], fixes.map((f) => [
            el("code", { class: "diag-code" }, f.code || ""),
            f.action || "",
            f.consequence || "",
            f.applied
              ? el("span", { class: "badge success" }, "applied")
              : (f.destructive
                ? el("span", { class: "badge warning" }, "overwrites manual edits to managed keys")
                : el("span", { class: "badge info" }, "safe repair")),
          ])),
        ]
        : null,
      diagnostics(data));
  },
};

// Skills: the tab shows a dot while anything needs a decision.
function updateSkillsDot(result) {
  $("#skills-dot").hidden = !(result && result.attention > 0);
}

function fileSummary(files) {
  const part = (label, list) => (list && list.length ? `${label}: ${list.join(", ")}` : null);
  return [part("added", files.added), part("changed", files.changed), part("removed", files.removed)]
    .filter(Boolean).join("; ") || "no file changes";
}

// Preview with a dry run, then confirm with the per-file summary.
async function confirmUpdate(body) {
  const preview = await api("skills/update", Object.assign({ dry_run: true }, body));
  if (!preview.ok) {
    toast(failMessage(preview));
    return;
  }
  const updates = (preview.result && preview.result.updated) || [];
  if (!updates.length) {
    toast("Nothing to update.", "info");
    return;
  }
  const lines = updates.map((u) => `${u.name}${u.version ? " " + u.version : ""}: ${fileSummary(u.files || {})}`);
  await act("Apply these updates?\n\n" + lines.join("\n"), "skills/update", body);
}

async function updateSkill(skill) {
  if (skill.modified && !(await askConfirm(`${skill.name} was edited locally. Updating with --force will overwrite your local changes (to keep them instead, cancel and click "Keep as own" or move edits into "Customize"). Overwrite local changes?`))) return;
  return confirmUpdate(skill.modified ? { name: skill.name, force: true } : { name: skill.name });
}

// Preview with a dry run, then import every importable unmanaged skill at once.
async function importAll() {
  const preview = await api("skills/import", { all: true, dry_run: true });
  if (!preview.ok) {
    toast(failMessage(preview));
    return;
  }
  const items = (preview.result && preview.result.imported) || [];
  if (!items.length) {
    toast("Nothing to import.", "info");
    return;
  }
  const lines = items.map((i) => `${i.name}: ${i.source ? "subscribe to " + i.source.name : "own skill"}`);
  await act("Import these skills?\n\n" + lines.join("\n"), "skills/import", { all: true });
}

function updateAll() {
  return confirmUpdate({ all: true });
}

let current = "dashboard";
// Navigation token: guards against tab-switch races where slow inflight
// fetches from an earlier view resolve after the user navigated elsewhere.
let navToken = 0;
const tabs = Array.from(document.querySelectorAll("#nav [role=tab]"));

// Under 60rem the sidebar is a top bar: a menu button opens and closes the list.
const menuBtn = $("#menu");
const sidePanel = $("#side-body");
function setMenu(open) {
  if (!menuBtn || !sidePanel) return;
  menuBtn.setAttribute("aria-expanded", String(open));
  sidePanel.classList.toggle("open", open);
}
if (menuBtn) {
  menuBtn.addEventListener("click", () => setMenu(menuBtn.getAttribute("aria-expanded") !== "true"));
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && menuBtn.getAttribute("aria-expanded") === "true") {
      setMenu(false);
      menuBtn.focus();
    }
  });
}

const VIEW_CLI = {
  dashboard: "muster status",
  machines: "muster machine list",
  team: "muster member list",
  secrets: "muster secret list",
  connections: "muster connection list",
  providers: "muster provider list",
  skills: "muster skill list",
  effective: "muster effective",
  profiles: "muster profile list",
  proposals: "muster proposal list",
  why: 'muster why "<query>"',
  history: "muster rollback",
  doctor: "muster doctor",
};

async function show(name, opts) {
  current = name;
  const token = ++navToken;
  for (const tab of tabs) {
    const selected = tab.dataset.view === name;
    tab.setAttribute("aria-selected", String(selected));
    tab.tabIndex = selected ? 0 : -1;
    // On narrow screens the tab row scrolls: keep the active tab fully visible.
    if (selected && tab.scrollIntoView) tab.scrollIntoView({ block: "nearest", inline: "nearest" });
  }
  const menuWasOpen = menuBtn && menuBtn.getAttribute("aria-expanded") === "true";
  const keepMenu = Boolean(opts && opts.keepMenu);
  if (!keepMenu) setMenu(false);
  if (menuWasOpen && !keepMenu) { const main = $("#main"); if (main) main.focus(); }
  viewEl.setAttribute("aria-labelledby", "tab-" + name);
  const announcer = $("#status-announcer");
  if (announcer) {
    const label = tabs.find((tab) => tab.dataset.view === name);
    announcer.textContent = label ? label.textContent.trim() + " view" : "";
  }
  // The previous content stays in place while loading, so the layout holds still.
  viewEl.setAttribute("aria-busy", "true");
  actionsEl.setAttribute("aria-busy", "true");
  viewEl.inert = true;
  actionsEl.inert = true;
  // Name the destination right away; the old content stays dimmed until replaced.
  const destTab = tabs.find((tab) => tab.dataset.view === name);
  const destName = destTab && destTab.textContent ? destTab.textContent.trim() : "";
  const titleEl = $("#title");
  if (destName && titleEl) titleEl.textContent = destName;
  if (loadAttempt.abort) loadAttempt.abort.abort();
  const attempt = loadAttempt = { failure: null, number: token,
    abort: typeof AbortController === "function" ? new AbortController() : null };
  const title = tabs.find((tab) => tab.dataset.view === name);
  const failed = (message) => render(title ? title.textContent.trim() : name, [],
    el("div", { class: "load-error", role: "alert" },
      el("p", {}, message),
      button("Retry", () => show(name), "primary")));
  try {
    const ob = await fetchOnboarding();
    if (token !== navToken) return;
    if (attempt.failure) {
      failed(attempt.failure);
    } else if (ob && ob.initialized === false) {
      if (name === "dashboard") renderWelcome(ob);
      else renderUninitializedTab(destName || name, ob);
      showCli("muster init --only-detected --import");
    } else {
      if (!skillsDotLoaded && ob && ob.initialized === true) refreshSkillsDot();
      await views[name](token, ob);
      if (token === navToken && attempt.failure) failed(attempt.failure);
      // The footer names the command behind the view on screen, whatever
      // background requests finished last.
      else if (token === navToken && VIEW_CLI[name]) showCli(VIEW_CLI[name]);
    }
  } catch (err) {
    if (token !== navToken) return;
    failed("Failed to load: " + err.message);
  } finally {
    attempt.abort = null;
  }
  if (token === navToken) { viewEl.setAttribute("aria-busy", "false"); actionsEl.setAttribute("aria-busy", "false"); viewEl.inert = false; actionsEl.inert = false; }
}

// Keyboard: arrows (the list is vertical)/Home/End move between tabs; Alt+digits 1-9 jump to a view.
$("#nav").addEventListener("keydown", (e) => {
  const i = tabs.indexOf(document.activeElement);
  if (i < 0) return;
  const next = { ArrowRight: i + 1, ArrowDown: i + 1, ArrowLeft: i - 1, ArrowUp: i - 1, Home: 0, End: tabs.length - 1 }[e.key];
  if (next === undefined) return;
  e.preventDefault();
  const tab = tabs[(next + tabs.length) % tabs.length];
  tab.focus();
  show(tab.dataset.view, { keepMenu: true });
});
// Enter/Space on a tab commits the choice: close the mobile menu, focus the page.
$("#nav").addEventListener("keydown", (e) => {
  if ((e.key !== "Enter" && e.key !== " ") || !tabs.includes(document.activeElement)) return;
  if (!menuBtn || menuBtn.getAttribute("aria-expanded") !== "true") return;
  e.preventDefault();
  show(document.activeElement.dataset.view);
});
for (const tab of tabs) tab.addEventListener("click", () => show(tab.dataset.view));
document.addEventListener("keydown", (e) => {
  const typing = e.target && typeof e.target.closest === "function"
    && e.target.closest("input, textarea, select, dialog, [contenteditable]");
  if (typing || e.metaKey || !e.altKey) return;
  const n = Number(e.key);
  if (n >= 1 && n <= tabs.length) {
    e.preventDefault();
    tabs[n - 1].focus();
    show(tabs[n - 1].dataset.view);
  }
});

// Theme: Light / Auto (system) / Dark segmented control, remembered locally.
const themeEl = $("#theme");
function applyTheme(theme) {
  if (theme === "light" || theme === "dark") document.documentElement.dataset.theme = theme;
  else delete document.documentElement.dataset.theme;
  if (themeEl && typeof themeEl.querySelectorAll === "function") {
    for (const b of themeEl.querySelectorAll("button")) {
      b.setAttribute("aria-pressed", String((b.dataset.themeChoice || "system") === (theme || "system")));
    }
  }
}
applyTheme(localStorage.getItem("muster-theme"));
themeEl.addEventListener("click", (event) => {
  const target = event.target && typeof event.target.closest === "function"
    ? event.target.closest("[data-theme-choice]") : null;
  if (!target) return;
  const choice = target.dataset.themeChoice;
  const next = choice === "light" || choice === "dark" ? choice : null;
  if (next) localStorage.setItem("muster-theme", next);
  else localStorage.removeItem("muster-theme");
  applyTheme(next);
});

// Secret reveal: a dialog, then an explicit {"confirm": true} POST.
const dialog = $("#reveal");
let revealName = null;
let revealOpener = null;
function openReveal(reference) {
  revealOpener = document.activeElement;
  revealName = reference;
  $("#reveal-name").textContent = reference;
  $("#reveal-value").textContent = "";
  showCli(`muster secret get ${reference} --reveal --yes`);
  dialog.showModal();
  $("#reveal-confirm").focus();
}
$("#reveal-confirm").addEventListener("click", async () => {
  const confirmBtn = $("#reveal-confirm");
  if (confirmBtn.disabled) return;
  await busy(confirmBtn, async () => {
    try {
      const data = await api("secret/reveal", { name: revealName, confirm: true });
      $("#reveal-value").textContent = data.ok ? data.result : failMessage(data);
    } catch (err) {
      $("#reveal-value").textContent = "Failed to reveal: " + err.message;
    }
  });
});
dialog.addEventListener("close", () => {
  $("#reveal-value").textContent = "";
  if (revealOpener && revealOpener.isConnected && typeof revealOpener.focus === "function") revealOpener.focus();
  else { const main = $("#main"); if (main) main.focus(); }
});

const editDialog = $("#secret-edit");
let secretAction = "add";
function openSecretEdit(reference) {
  secretAction = reference ? "rotate" : "add";
  $("#secret-form").reset();
  $("#secret-edit-title").textContent = reference ? "Change value" : "New secret";
  $("#secret-path").value = reference || "";
  $("#secret-path").readOnly = Boolean(reference);
  $("#secret-error").textContent = "";
  editDialog.showModal();
}
$("#secret-cancel").addEventListener("click", () => editDialog.close());
editDialog.addEventListener("close", () => $("#secret-form").reset());
$("#secret-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const input = $("#secret-input");
  const body = { path: $("#secret-path").value, value: input.value, confirm: $("#secret-confirm").checked };
  input.value = "";
  $("#secret-save").disabled = true;
  try {
    const pending = api("secret/" + secretAction, body);
    body.value = "";
    const data = await pending;
    if (data.ok) {
      editDialog.close();
      await show("secrets");
    } else {
      $("#secret-error").textContent = data.error || (data.diagnostics || []).map((d) => d.message).join("\n") || "failed";
    }
  } catch (err) {
    $("#secret-error").textContent = "Failed to save: " + err.message;
  } finally {
    body.value = "";
    input.value = "";
    $("#secret-save").disabled = false;
  }
});

// Access-policy editing: the allow side of a secret's policy (no allow
// list, deny everyone, or a list of agents), saved through `secret/allow` —
// the same signed-publication circuit as the CLI. An approval policy
// (approval/approval_ttl) is never editable here and survives every choice;
// the confirmation teaches the exact change; secret values are never read.
const policyDialog = $("#secret-policy");
let policySecret = null;
// The three editable allow states, resolved from per-radio ids (the fake DOM
// used by the Node suite does not support attribute selectors).
const POLICY_STATE_INPUTS = ["none", "deny_all", "allows"].map((state) => [state, `secret-policy-state-${state === "deny_all" ? "deny-all" : state}`]);
function policyRadio(dialog, state) {
  return dialog.querySelector(`#${POLICY_STATE_INPUTS.find(([s]) => s === state)[1]}`);
}
function policyStateOf(s) {
  // "approval_only" (no allow list, approval policy kept) edits like "none":
  // both mean "no allow list".
  if (s.policy_state === "deny_all") return "deny_all";
  if (s.policy_state === "allows" && (s.allow || []).length) return "allows";
  return "none";
}
// What each choice means for THIS secret: picking "no allow list" on a
// secret with an approval policy removes only the allow list — the
// confirmation must say the approval policy is kept, not claim "no policy".
function policyText(state, entries, s) {
  if (state === "deny_all") return "no agent may receive it (allow = [])";
  if (state === "allows") return `allow = [${entries.join(", ")}]`;
  if (s && s.approval === "each") {
    return `no allow list (the approval policy is kept: per-use approval, ttl ${s.approval_ttl || "15m"})`;
  }
  return "no access policy";
}
function openPolicyEdit(s) {
  policySecret = s;
  const state = policyStateOf(s);
  $("#secret-policy-ref").textContent = s.reference;
  const approvalNote = s.approval === "each"
    ? ` Approval "each" (ttl ${s.approval_ttl || "15m"}) is never edited here and is preserved by every choice.` : "";
  $("#secret-policy-current").textContent =
    `Current: ${policyText(state, s.allow || [], s)}.${approvalNote}`;
  const radio = policyRadio(policyDialog, state);
  if (radio) radio.checked = true;
  $("#secret-policy-entries").value = state === "allows" ? (s.allow || []).join(", ") : "";
  $("#secret-policy-error").textContent = "";
  policyDialog.showModal();
  (radio || $("#secret-policy-save")).focus();
}
$("#secret-policy-cancel").addEventListener("click", () => policyDialog.close());
$("#secret-policy-save").addEventListener("click", async () => {
  const save = $("#secret-policy-save");
  if (save.disabled || !policySecret) return;
  const state = POLICY_STATE_INPUTS
    .map(([s, id]) => [s, policyDialog.querySelector(`#${id}`)])
    .filter(([, input]) => input && input.checked)
    .map(([s]) => s)[0];
  const entries = $("#secret-policy-entries").value.split(",").map((x) => x.trim()).filter(Boolean);
  const error = $("#secret-policy-error");
  error.textContent = "";
  if (!state) return void (error.textContent = "Choose one of the three policy states.");
  if (state === "allows" && !entries.length) {
    error.textContent = "Name at least one agent, or choose \"Deny everyone\".";
    return;
  }
  const current = policyText(policyStateOf(policySecret), policySecret.allow || [], policySecret);
  const next = policyText(state, entries, policySecret);
  const confirmed = await askConfirm(
    `Change the access policy for ${policySecret.reference}? From: ${current}. To: ${next}.`,
    "Edit access policy", "Change policy");
  if (!confirmed) return;
  const body = { reference: policySecret.reference, confirm: true };
  if (state === "allows") body.entry = entries;
  else if (state === "deny_all") body.deny_all = true;
  else body.remove = true;
  await busy(save, async () => {
    try {
      const data = await api("secret/allow", body);
      if (data.ok) {
        const quorum = data.result && data.result.quorum;
        policyDialog.close();
        if (quorum && quorum.pending) {
          toast(`Change saved as a proposal: ${quorum.received} of ${quorum.required} admin signatures. Other machines keep the last accepted state until the rest co-sign.`, "info");
        }
        await show("secrets");
      } else {
        error.textContent = failMessage(data);
      }
    } catch (err) {
      error.textContent = "Failed to save: " + err.message;
    }
  });
});

// Profile editing: a dialog with the profile TOML, a dry-run diff preview and
// a confirmed save. Secret references pass through verbatim; values are never
// resolved or sent anywhere else. Save stays disabled until the exact current
// payload has been previewed; any edit disables it again until a re-preview,
// and a preview response that arrives after the form moved on is ignored.
const profileDialog = $("#profile-edit");
let profileEditing = null;

// The payload the dialog would act on, and a token identifying it exactly.
function profileBody(dryRun) {
  return {
    name: $("#profile-name").value.trim(),
    toml: $("#profile-toml").value,
    ...(dryRun ? { dry_run: true } : { confirm: true }),
  };
}
function profileToken() {
  const body = profileBody(false);
  return JSON.stringify({ name: body.name, toml: body.toml });
}
// Token of the last successful preview; anything else keeps Save disabled.
let profilePreviewToken = null;

async function openProfileEdit(name) {
  profileEditing = name;
  profilePreviewToken = null;
  $("#profile-form").reset();
  $("#profile-diff").hidden = true;
  $("#profile-diff").textContent = "";
  $("#profile-error").textContent = "";
  $("#profile-save").disabled = true;
  $("#profile-name").value = name || "";
  $("#profile-name").readOnly = Boolean(name);
  $("#profile-edit-title").textContent = name ? `Edit profile ${name}` : "New profile";
  if (name) {
    const data = await api(`profile?name=${encodeURIComponent(name)}&toml=true`);
    if (!data.ok) {
      $("#profile-error").textContent = failMessage(data);
      profileDialog.showModal();
      return;
    }
    $("#profile-toml").value = (data.result && data.result.toml) || "";
  }
  profileDialog.showModal();
}

// Shared by profile and MCP previews: run the command with dry_run and show
// the returned diff.
function showDiff(pre, data) {
  if (!data.ok) {
    pre.hidden = true;
    pre.textContent = "";
    return failMessage(data);
  }
  pre.textContent = (data.result && data.result.diff) || "(no changes)";
  pre.hidden = false;
  return null;
}

$("#profile-preview").addEventListener("click", () => {
  const previewBtn = $("#profile-preview");
  if (previewBtn.disabled) return undefined;
  return busy(previewBtn, previewProfile);
});

async function previewProfile() {
  const token = profileToken();
  const data = await api("profile/set", profileBody(true));
  // The form changed while the request was inflight: the response describes a
  // payload nobody previewed, so ignore it and keep Save disabled.
  if (profileToken() !== token) {
    $("#profile-save").disabled = true;
    return;
  }
  const problem = showDiff($("#profile-diff"), data);
  if (problem) $("#profile-error").textContent = problem;
  // Save unlocks only after a successful preview of the exact current payload.
  profilePreviewToken = problem ? null : token;
  $("#profile-save").disabled = Boolean(problem);
}

// Any edit after a preview invalidates it: Save is disabled until re-previewed.
for (const id of ["profile-name", "profile-toml"]) {
  $("#" + id).addEventListener("input", () => { $("#profile-save").disabled = true; });
}

$("#profile-cancel").addEventListener("click", () => profileDialog.close());
profileDialog.addEventListener("close", () => $("#profile-form").reset());
$("#profile-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const saveBtn = $("#profile-save");
  if (saveBtn.disabled) return;
  // Belt and braces: only the exact previewed payload may be acted on.
  if (profileToken() !== profilePreviewToken) {
    $("#profile-save").disabled = true;
    $("#profile-error").textContent = "The form changed since the preview. Preview the diff again.";
    return;
  }
  const body = profileBody(false);
  if (!(await askConfirm(`Save profile ${body.name}?`))) return;
  // Locked while saving; afterwards only a still-previewed payload may unlock it.
  await busy(saveBtn, async () => {
    const data = await api("profile/set", body);
    if (data.ok) {
      profilePreviewToken = null;
      profileDialog.close();
      await show("profiles");
    } else {
      $("#profile-error").textContent = failMessage(data);
    }
  }, () => profilePreviewToken === null || profileToken() !== profilePreviewToken);
});

// MCP server form: list fields hold JSON arrays, what the API itself accepts
// as KEY=VALUE lists. JSON keeps every value verbatim: " padded ", "" and
// commas survive the edit -> preview -> save round trip unchanged. Values that
// look like secret material must be references (e.g. native://group/name);
// they are stored verbatim and resolved only at apply time.
function jsonList(text, label) {
  if (!text.trim()) return [];
  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch {
    throw new Error(`${label} must be a JSON array of strings, e.g. ["arg1", "arg2"].`);
  }
  if (!Array.isArray(parsed) || parsed.some((item) => typeof item !== "string")) {
    throw new Error(`${label} must be a JSON array of strings.`);
  }
  return parsed;
}

function jsonPairs(text, label) {
  const list = jsonList(text, label);
  if (list.some((entry) => !entry.includes("=") || entry.startsWith("="))) {
    throw new Error(`${label} entries must be KEY=VALUE strings.`);
  }
  return list;
}

function field(id, label, placeholder) {
  return el("label", { class: "field" }, label + " ",
    el("input", { id, type: "text", placeholder, "aria-label": label }));
}

function fieldArea(id, label, placeholder) {
  return el("label", { class: "field" }, label + " ",
    el("textarea", { id, rows: 2, spellcheck: "false", placeholder, "aria-label": label }));
}

function mcpForm() {
  const boxes = [
    field("mcp-name", "Name", "docs"),
    field("mcp-command", "Command (stdio)", "npx"),
    field("mcp-url", "URL (remote)", "https://example.com/mcp"),
    fieldArea("mcp-args", "Args (JSON array)", '["-y", "server-name"]'),
    fieldArea("mcp-env", "Env KEY=reference (JSON array)", '["API_KEY=native://app/api-key"]'),
    fieldArea("mcp-header", "Headers KEY=reference (JSON array)", '["Authorization=native://app/token"]'),
  ];
  // After a request the lock holds unless the exact previewed values are still in the form.
  const save = button("Save", saveMcp, "primary",
    () => mcpPreviewToken === null || mcpToken() !== mcpPreviewToken);
  save.id = "mcp-save";
  // Like the profile dialog: Save stays disabled until the exact current
  // values have been previewed, and any edit disables it again.
  save.disabled = true;
  for (const box of boxes) {
    box.querySelector("input, textarea").addEventListener("input", () => { save.disabled = true; });
  }
  const row = el("div", { class: "skill-form" }, boxes,
    button("Preview diff", previewMcp),
    save);
  return [el("h2", {}, "Add or replace an MCP server"), row];
}

function mcpPayload() {
  const command = $("#mcp-command").value.trim();
  const url = $("#mcp-url").value.trim();
  return {
    name: $("#mcp-name").value.trim(),
    command: command || undefined,
    url: url || undefined,
    args: jsonList($("#mcp-args").value, "Args"),
    env: jsonPairs($("#mcp-env").value, "Env"),
    header: jsonPairs($("#mcp-header").value, "Headers"),
  };
}
// Token of the form's exact current payload; null when the list fields do not
// parse, so unparseable values can never match a preview.
let mcpPreviewToken = null;
function mcpToken() {
  try {
    return JSON.stringify(mcpPayload());
  } catch {
    return null;
  }
}

// Values that look like secret material must stay references; Muster stores
// exactly what is typed, so a raw value would end up in the manifest.
function looksLikeSecretValue(body) {
  return [...body.env, ...body.header].some((entry) => {
    const [key, value] = entry.split("=");
    return /token|secret|password|credential|api[_-]?key/i.test(key || "")
      && value && !value.includes("://");
  });
}

async function previewMcp() {
  let payload;
  try {
    payload = mcpPayload();
  } catch (err) {
    $("#mcp-diff").hidden = true;
    $("#mcp-diff").textContent = "";
    $("#mcp-error").textContent = err.message;
    mcpPreviewToken = null;
    $("#mcp-save").disabled = true;
    return;
  }
  const token = JSON.stringify(payload);
  const data = await api("mcp-server/add", Object.assign({ dry_run: true }, payload));
  // The form changed while the request was inflight: the response describes a
  // payload nobody previewed, so ignore it and keep Save disabled.
  if (mcpToken() !== token) {
    $("#mcp-save").disabled = true;
    return;
  }
  const problem = showDiff($("#mcp-diff"), data);
  $("#mcp-error").textContent = problem || "";
  // Save unlocks only after a successful preview of the exact current values.
  mcpPreviewToken = problem ? null : token;
  $("#mcp-save").disabled = Boolean(problem);
}

async function saveMcp() {
  let body;
  try {
    body = mcpPayload();
  } catch (err) {
    $("#mcp-save").disabled = true;
    $("#mcp-error").textContent = err.message;
    return;
  }
  // Belt and braces: only the exact previewed payload may be acted on.
  if (JSON.stringify(body) !== mcpPreviewToken) {
    $("#mcp-save").disabled = true;
    $("#mcp-error").textContent = "The form changed since the preview. Preview the diff again.";
    return;
  }
  if (!body.name) {
    $("#mcp-error").textContent = "A server name is required.";
    return;
  }
  if (looksLikeSecretValue(body)
    && !(await askConfirm("Some values look like secret values, not references (e.g. native://group/name). "
      + "Muster stores them verbatim and only resolves references at apply time. Save anyway?"))) return;
  if (!(await askConfirm(`Save MCP server ${body.name}?`))) return;
  const data = await api("mcp-server/add", Object.assign({ confirm: true }, body));
  if (data.ok) {
    mcpPreviewToken = null;
    $("#mcp-error").textContent = "";
    await show("profiles");
  } else {
    $("#mcp-error").textContent = failMessage(data);
  }
}

function openMcpEdit(server) {
  const s = server.server || {};
  // JSON arrays fill the fields verbatim: " padded ", "" and commas survive.
  $("#mcp-name").value = server.name || "";
  $("#mcp-command").value = s.command || "";
  $("#mcp-url").value = s.url || "";
  $("#mcp-args").value = JSON.stringify(s.args || [], null, 2);
  $("#mcp-env").value = JSON.stringify(
    Object.entries(s.env || {}).map(([k, v]) => `${k}=${v}`), null, 2);
  $("#mcp-header").value = JSON.stringify(
    Object.entries(s.headers || {}).map(([k, v]) => `${k}=${v}`), null, 2);
  // Any earlier preview was for other values: clear its state and lock Save.
  $("#mcp-error").textContent = "";
  mcpPreviewToken = null;
  $("#mcp-diff").hidden = true;
  $("#mcp-diff").textContent = "";
  $("#mcp-save").disabled = true;
  $("#mcp-name").focus();
}

// Add-a-machine dialog: shows remote setup guidance when no Git remote is
// configured, or a prefilled Git join command (with signer fingerprint) plus
// the SSH one-liner once a remote exists.
const machineAddDialog = $("#machine-add");
let machineAddOpener = null;
async function openAddMachineDialog(fallbackOb) {
  if (!machineAddDialog) return;
  machineAddOpener = document.activeElement;
  const ob = (await fetchOnboarding()) || fallbackOb;
  const body = $("#machine-add-body");
  const hasRemote = Boolean(ob && ob.has_remote && ob.remote_url);
  if (!hasRemote) {
    body.replaceChildren(
      el("div", { class: "machine-add-section" },
        el("h3", {}, "Connect a Git remote first"),
        el("p", {}, "Adding another machine requires a Git remote so the new machine can pull this fleet's shared config and submit its enrollment request."),
        commandBlock("muster sync --remote <your-git-repo-url>", "Copy command", "run on this machine"),
        el("p", { class: "muted" }, "Once your config repo has a remote, reopen this dialog to get the exact join commands with this fleet's signer fingerprint.")));
  } else {
    const joinCmds = buildJoinCommands(ob.remote_url, ob.signer_fingerprint);
    body.replaceChildren(
      el("div", { class: "machine-add-section" },
        el("h3", {}, "Option 1: Join via Git"),
        el("p", {}, "Run this command on the new machine to pull this fleet (verified against its signer) and submit an enrollment request:"),
        commandBlock(joinCmds, "Copy join command", "run on the new machine"),
        el("p", { class: "muted" },
          "After enrolling on the new machine, run ",
          el("code", {}, "muster sync --pull"),
          " (or click Sync now on the Dashboard) on this machine to fetch the request, then approve it under Pending enrollment requests on this page.")),
      el("div", { class: "machine-add-section" },
        el("h3", {}, "Option 2: Add over SSH"),
        el("p", {}, "For a server reachable via SSH, run this one-liner from an enrolled admin machine:"),
        commandBlock("muster machine add <ssh-host>", "Copy SSH command", "run on an enrolled admin machine over SSH")));
  }
  if (typeof machineAddDialog.showModal === "function") machineAddDialog.showModal();
  const closeBtn = $("#machine-add-close");
  if (closeBtn) closeBtn.focus();
}
if (machineAddDialog) {
  const machineAddClose = $("#machine-add-close");
  if (machineAddClose) machineAddClose.addEventListener("click", () => machineAddDialog.close());
  machineAddDialog.addEventListener("keydown", (e) => {
    if (e.key === "Escape") { e.preventDefault(); machineAddDialog.close(); return; }
    if (e.key !== "Tab" || typeof machineAddDialog.querySelectorAll !== "function") return;
    const focusables = Array.from(machineAddDialog.querySelectorAll("button, a[href], input, select, textarea, [tabindex]:not([tabindex=\"-1\"])"))
      .filter((n) => !n.disabled);
    if (!focusables.length) return;
    const first = focusables[0];
    const last = focusables[focusables.length - 1];
    if (e.shiftKey && document.activeElement === first) { e.preventDefault(); last.focus(); }
    else if (!e.shiftKey && document.activeElement === last) { e.preventDefault(); first.focus(); }
  });
  machineAddDialog.addEventListener("close", () => {
    if (machineAddOpener && machineAddOpener.isConnected && typeof machineAddOpener.focus === "function") machineAddOpener.focus();
    else { const main = $("#main"); if (main) main.focus(); }
  });
}

// Skill editor: pick a file inside the skill, edit it, save. The server
// confines every path to the skills directory and caps the size; the panel only
// ever sends the relative path it was given by `skills/files`.
const skillDialog = $("#skill-edit");
let skillEditing = null;
let skillEditSession = 0;
let skillFileLoaded = null;
let skillFileSaved = "";

async function loadSkillFile(path) {
  const session = ++skillEditSession;
  skillFileLoaded = null;
  const editor = $("#skill-text");
  editor.value = "";
  editor.readOnly = true;
  $("#skill-error").textContent = "";
  const data = await api(`skills/file?name=${encodeURIComponent(skillEditing)}&path=${encodeURIComponent(path)}`);
  if (session !== skillEditSession) return;
  if (!data.ok) {
    $("#skill-error").textContent = failMessage(data);
    return;
  }
  skillFileLoaded = path;
  skillFileSaved = (data.result && data.result.content) || "";
  editor.value = skillFileSaved;
  editor.readOnly = false;
}

// Unsaved edits are lost on file switch or close; ask first.
function skillHasUnsavedEdits() {
  return skillFileLoaded !== null && $("#skill-text").value !== skillFileSaved;
}
async function skillEditsDiscardable() {
  if (!skillHasUnsavedEdits()) return true;
  return askConfirm(`Discard unsaved changes to ${skillFileLoaded}?`, "Discard changes", "Discard");
}

async function customizeSkill(s) {
  if (s.customized) {
    const res = await act(`Remove the customization of ${s.name}? Run Sync now (muster sync) afterwards to update agent skill files.`, "skills/customize", { name: s.name, clear: true });
    if (res && res.ok) toast(`Customization removed from ${s.name}. Run Sync now (muster sync) to update agent skill files.`, "info", true);
    return;
  }
  const text = await askPrompt(
    `Markdown to append to ${s.name}'s SKILL.md:`,
    "",
    `Customize ${s.name}`,
    "Continue",
    { multiline: true, placeholder: "Additional instructions in Markdown..." }
  );
  if (!text) return;
  const res = await act(`Append this to ${s.name}?\n\n${text}`, "skills/customize", { name: s.name, append: text });
  if (res && res.ok) toast(`Saved customization for ${s.name}. Run Sync now (muster sync) to render it into agent skill files.`, "info", true);
}

async function openSkillEdit(name) {
  const session = ++skillEditSession;
  skillEditing = name;
  skillFileLoaded = null;
  $("#skill-edit-title").textContent = `Edit skill ${name}`;
  $("#skill-error").textContent = "";
  $("#skill-text").value = "";
  $("#skill-text").readOnly = true;
  const data = await api(`skills/files?name=${encodeURIComponent(name)}`);
  if (session !== skillEditSession) return;
  const select = $("#skill-file");
  const files = ((data.result || {}).files || []).map((f) => f.path);
  select.replaceChildren(...files.map((path) => el("option", { value: path }, path)));
  if (!data.ok || !files.length) {
    $("#skill-error").textContent = data.ok ? "This skill has no files." : failMessage(data);
    skillDialog.showModal();
    return;
  }
  const first = files.includes("SKILL.md") ? "SKILL.md" : files[0];
  select.value = first;
  skillDialog.showModal();
  await loadSkillFile(first);
}

const skillFileEl = $("#skill-file");
if (skillFileEl) skillFileEl.addEventListener("change", async () => {
  const next = skillFileEl.value;
  if (!(await skillEditsDiscardable())) { skillFileEl.value = skillFileLoaded; return; }
  loadSkillFile(next);
});
const skillCloseEl = $("#skill-close");
if (skillCloseEl) skillCloseEl.addEventListener("click", async () => {
  if (!skillDialog) return;
  if (!skillHasUnsavedEdits()) {
    ++skillEditSession;
    skillDialog.close();
    return;
  }
  if (await skillEditsDiscardable()) {
    ++skillEditSession;
    skillDialog.close();
  }
});
// Escape closes a <dialog> via "cancel"; guard it the same way.
if (skillDialog) skillDialog.addEventListener("cancel", (event) => {
  if (!skillHasUnsavedEdits()) {
    ++skillEditSession;
    return;
  }
  event.preventDefault();
  skillEditsDiscardable().then((discard) => {
    if (discard) {
      ++skillEditSession;
      skillDialog.close();
    }
  });
});
if (skillDialog) skillDialog.addEventListener("close", () => { if (current === "skills") show("skills"); });
const skillFormEl = $("#skill-form");
if (skillFormEl) skillFormEl.addEventListener("submit", async (event) => {
  event.preventDefault();
  const saveBtn = $("#skill-save");
  if (!saveBtn || saveBtn.disabled || skillFileLoaded === null) return;
  const session = skillEditSession;
  const name = skillEditing;
  const path = skillFileLoaded;
  const content = $("#skill-text").value;
  if (!(await askConfirm(`Save ${path} in skill ${name}?`, "Save skill file", "Save"))) return;
  if (session !== skillEditSession) return;
  await busy(saveBtn, async () => {
    const data = await api("skills/file", { name, path, content, confirm: true }, true);
    if (session !== skillEditSession) return;
    showCli(data.cli);
    if (data.ok) {
      $("#skill-error").textContent = "";
      skillFileSaved = content;
      toast(`Saved ${path}.`, "info");
      await show("skills");
    } else {
      $("#skill-error").textContent = failMessage(data);
    }
  });
});

show("dashboard");


async function secretApproval(action, id) {
  if (!(await askConfirm(`${action === "approve" ? "Approve secret use" : action === "deny" ? "Deny secret request" : "Revoke secret approval"}?`))) return;
  const data = await api("secret/" + action, { id, confirm: true });
  if (!data.ok) { toast(failMessage(data)); return; }
  await show("secrets");
}
