// Regression tests for the panel's JavaScript, run by `cargo test` through
// tests/test_web_assets.rs (and usable directly: `node tests/js/app.test.mjs`).
//
// It loads src/web/assets/app.js in a `vm` sandbox with a minimal DOM stub
// seeded from index.html, then drives the profile dialog and the MCP form:
//   - Save is enabled only after a successful preview of the exact current
//     payload; any edit disables it again, stale preview responses are ignored,
//     and Save re-checks the payload before acting (QA round-2 finding 1).
//   - List fields hold JSON arrays, so " padded ", "" and commas survive the
//     edit → preview → save round trip losslessly (QA round-2 finding 3).

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import vm from "node:vm";

const appJsPath = process.env.APP_JS || new URL("../../src/web/assets/app.js", import.meta.url);
assert.ok(appJsPath, "APP_JS must point at src/web/assets/app.js");
const appSource = readFileSync(appJsPath, "utf8");

// --- minimal DOM -------------------------------------------------------------

const allElements = [];

class FakeElement {
  constructor(tag) {
    this.tagName = tag.toUpperCase();
    this.children = [];
    this.attributes = {};
    this.listeners = {};
    this.dataset = {};
    this.value = "";
    this.textContent = "";
    this.hidden = false;
    this.disabled = false;
    this.readOnly = false;
    this.checked = false;
    this.tabIndex = 0;
    this.open = false;
    this.parentNode = null;
    allElements.push(this);
  }
  get isConnected() {
    return this.parentNode !== null;
  }
  setAttribute(name, v) {
    this.attributes[name] = String(v);
    if (name === "id") this.id = String(v);
    // Reflect hidden like a real element: views render <pre hidden>.
    if (name === "hidden") this.hidden = String(v) !== "false";
  }
  getAttribute(name) {
    return this.attributes[name] ?? null;
  }
  append(...kids) {
    for (const kid of kids) {
      if (kid === null || kid === undefined) continue;
      if (kid instanceof FakeElement) kid.parentNode = this;
      this.children.push(kid);
    }
  }
  appendChild(kid) {
    if (kid instanceof FakeElement) kid.parentNode = this;
    this.children.push(kid);
    return kid;
  }
  removeChild(kid) {
    const idx = this.children.indexOf(kid);
    if (idx >= 0) this.children.splice(idx, 1);
    if (kid instanceof FakeElement) kid.parentNode = null;
    return kid;
  }
  insertBefore(kid, next) {
    this.append(kid);
    if (next) {
      this.children.pop();
      this.children.splice(this.children.indexOf(next), 0, kid);
    }
    return kid;
  }
  remove() {
    if (this.parentNode) this.parentNode.removeChild(this);
  }
  replaceChildren(...kids) {
    for (const old of this.children) {
      if (old instanceof FakeElement) old.parentNode = null;
    }
    this.children = kids.filter((k) => k !== null && k !== undefined);
    for (const kid of this.children) {
      if (kid instanceof FakeElement) kid.parentNode = this;
    }
  }
  addEventListener(type, fn) {
    (this.listeners[type] ??= []).push(fn);
  }
  fire(type, event = {}) {
    for (const fn of this.listeners[type] ?? []) fn(event);
  }
  focus() {}
  showModal() {
    this.open = true;
  }
  close() {
    this.open = false;
    this.fire("close");
  }
  reset() {
    const clear = (node) => {
      for (const kid of node.children ?? []) {
        if (kid instanceof FakeElement) {
          if ("value" in kid) kid.value = "";
          if ("checked" in kid) kid.checked = false;
          clear(kid);
        }
      }
    };
    clear(this);
  }
  querySelector(selector) {
    const wanted = selector.split(",").map((s) => s.trim().toLowerCase());
    const walk = (node) => {
      for (const kid of node.children ?? []) {
        if (!(kid instanceof FakeElement)) continue;
        const tag = kid.tagName.toLowerCase();
        if (wanted.some((w) => w === tag || w === `#${kid.id}`)) return kid;
        const found = walk(kid);
        if (found) return found;
      }
      return null;
    };
    return walk(this);
  }
}

const byId = (id) => {
  // Views re-render and rebuild their forms: the newest element with an id is
  // the one in the live DOM.
  for (let i = allElements.length - 1; i >= 0; i--) {
    if (allElements[i].id === id) return allElements[i];
  }
  return undefined;
};
const need = (id) => {
  const el = byId(id);
  assert.ok(el, `seed is missing #${id} (index.html changed?)`);
  return el;
};

function seed(tag, id, parent) {
  const el = new FakeElement(tag);
  if (id) el.setAttribute("id", id);
  if (parent) parent.children.push(el);
  return el;
}

// Static structure of index.html (the parts app.js touches).
const view = seed("div", "view");
const actions = seed("div", "actions");
seed("code", "cli");
seed("h1", "title");
const nav = seed("nav", "nav");
const tabs = [];
for (const name of ["dashboard", "machines", "team", "secrets", "providers", "skills", "effective", "profiles", "proposals", "history", "doctor"]) {
  const tab = seed("button", null, nav);
  tab.setAttribute("role", "tab");
  tab.dataset.view = name;
  tab.textContent = name;
  tabs.push(tab);
}
seed("span", "skills-dot");
const theme = seed("button", "theme");
const revealDialog = seed("dialog", "reveal");
seed("code", "reveal-name", revealDialog);
seed("output", "reveal-value", revealDialog);
seed("button", "reveal-confirm", revealDialog);
const secretDialog = seed("dialog", "secret-edit");
const secretForm = seed("form", "secret-form", secretDialog);
seed("h2", "secret-edit-title", secretDialog);
seed("input", "secret-path", secretForm);
seed("input", "secret-input", secretForm);
seed("input", "secret-confirm", secretForm);
seed("button", "secret-save", secretForm);
seed("button", "secret-cancel", secretForm);
seed("p", "secret-error", secretForm);
const policyDialog = seed("dialog", "secret-policy");
seed("h2", "secret-policy-title", policyDialog);
seed("code", "secret-policy-ref", policyDialog);
seed("p", "secret-policy-current", policyDialog);
const policyRadios = [["none", "secret-policy-state-none"], ["deny_all", "secret-policy-state-deny-all"], ["allows", "secret-policy-state-allows"]].map(([value, id]) => {
  const radio = seed("input", id, policyDialog);
  radio.type = "radio";
  radio.name = "secret-policy-state";
  radio.value = value;
  return radio;
});
seed("input", "secret-policy-entries", policyDialog);
seed("button", "secret-policy-save", policyDialog);
seed("button", "secret-policy-cancel", policyDialog);
seed("p", "secret-policy-error", policyDialog);
const profileDialog = seed("dialog", "profile-edit");
const profileForm = seed("form", "profile-form", profileDialog);
seed("h2", "profile-edit-title", profileDialog);
seed("input", "profile-name", profileForm);
seed("textarea", "profile-toml", profileForm);
seed("button", "profile-preview", profileForm);
const profileSave = seed("button", "profile-save", profileForm);
profileSave.disabled = true; // index.html ships the Save button disabled
seed("button", "profile-cancel", profileForm);
seed("pre", "profile-diff", profileDialog);
seed("p", "profile-error", profileDialog);
const skillDialog = seed("dialog", "skill-edit");
const skillForm = seed("form", "skill-form", skillDialog);
seed("h2", "skill-edit-title", skillForm);
const skillFile = seed("select", "skill-file", skillForm);
const skillText = seed("textarea", "skill-text", skillForm);
const skillSave = seed("button", "skill-save", skillForm);
const skillClose = seed("button", "skill-close", skillForm);
const skillError = seed("p", "skill-error", skillForm);
const machineAddDialog = seed("dialog", "machine-add");
seed("h2", "machine-add-title", machineAddDialog);
const machineAddBody = seed("div", "machine-add-body", machineAddDialog);
const machineAddClose = seed("button", "machine-add-close", machineAddDialog);

// --- browser globals ----------------------------------------------------------

const calls = [];
let respond = () => ({ ok: true, result: {}, diagnostics: [], cli: "muster" });
const setResponder = (fn) => {
  respond = fn;
};

const sandbox = {
  Node: FakeElement,
  console,
  setTimeout,
  AbortController,
  location: { search: "?token=seed" },
  history: { replaceState() {} },
  localStorage: {
    store: new Map(),
    getItem(k) {
      return this.store.get(k) ?? null;
    },
    setItem(k, v) {
      this.store.set(k, v);
    },
    removeItem(k) {
      this.store.delete(k);
    },
  },
  confirm() {
    return true;
  },
  alert() {},
  URLSearchParams,
  async fetch(path, options) {
    const body = options && options.body ? JSON.parse(options.body) : undefined;
    const call = { path: path.replace(/^\/api\//, ""), method: (options && options.method) || "GET", body };
    calls.push(call);
    const payload = await respond(call);
    const status = payload && typeof payload.__status === "number" ? payload.__status : 200;
    const json = async () => {
      if (payload && payload.__cut) throw new SyntaxError("Unexpected end of JSON input");
      return payload;
    };
    return { status, ok: status >= 200 && status < 300, json };
  },
  document: {
    activeElement: null,
    documentElement: { dataset: {} },
    addEventListener() {},
    createElement: (tag) => new FakeElement(tag),
    querySelector(selector) {
      const id = selector.match(/^#([a-z-]+)$/);
      if (id) return byId(id[1]) ?? null;
      if (selector === "#nav [role=tab]") return nav.children[0] ?? null;
      return null;
    },
    querySelectorAll(selector) {
      if (selector === "#nav [role=tab]") return tabs;
      return [];
    },
  },
};
vm.createContext(sandbox);
vm.runInContext(appSource, sandbox, { filename: "app.js" });

const flush = () => new Promise((resolve) => setTimeout(resolve, 0));
// Let the load-time dashboard view finish before any test observes calls.
await flush();
const lastCall = () => calls[calls.length - 1];
const baseline = () => calls.length;
const callSince = (mark, path) => calls.slice(mark).find((c) => c.path === path);
// Views re-render: the newest matching button is the one in the live DOM.
const liveButton = (label) => allElements
  .filter((el) => el.tagName === "BUTTON" && el.children[0] === label).at(-1);

// --- tests --------------------------------------------------------------------
async function testDashboardSyncOperationsRedesign() {
  setResponder((call) => {
    if (call.path === "schedule") {
      return { ok: true, diagnostics: [], result: { enabled: false, backend: "systemd", files: [], pull: true, interval_minutes: null } };
    }
    if (call.path.startsWith("status")) {
      return { ok: true, diagnostics: [], result: { machines: [], sync: null } };
    }
    return { ok: true, diagnostics: [], result: {} };
  });
  await sandbox.show("dashboard");
  await flush();
  const text = (node) => (typeof node === "string" ? node : (node.children || []).map(text).join(" "));
  const rendered = text(view);
  assert.match(rendered, /Automatic sync/, "Dashboard heading must say 'Automatic sync'");
  assert.match(rendered, /This machine only syncs when you click Sync now\./, "Off state copy must explain manual sync");
  assert.doesNotMatch(rendered, /Sync operations/, "Must not contain 'Sync operations'");
  assert.doesNotMatch(rendered, /systemd/, "Must not display 'systemd' in visible text");

  const turnOnBtn = liveButton("Turn on");
  assert.ok(turnOnBtn, "Must show a 'Turn on' button when schedule is disabled");
  const syncNowBtn = liveButton("Sync now");
  assert.ok(syncNowBtn, "Must show a 'Sync now' button");

  setResponder((call) => {
    if (call.path === "schedule") {
      return { ok: true, diagnostics: [], result: { enabled: true, backend: "systemd", files: [], pull: false, interval_minutes: 30 } };
    }
    if (call.path.startsWith("status")) {
      return {
        ok: true,
        diagnostics: [],
        result: {
          machines: [
            { name: "omarchy", platform: "linux-x86_64", version: "0.1.0", status: "current", is_current: true, last_sync: "2026-11-06T18:57:00Z" },
            { name: "onesafe", host: "root@onesafe", platform: "linux-x86_64", version: "0.1.0", status: "drifted", is_current: false, last_sync: null },
          ],
          sync: { ts: "2026-11-06T18:57:00Z", result: "ok" },
        },
      };
    }
    return { ok: true, diagnostics: [], result: {} };
  });
  await sandbox.show("dashboard");
  await flush();
  const fleetRendered = text(view);
  assert.match(fleetRendered, /sync reachable fleet machines over SSH/, "Fleet dashboard must explain fleet SSH sync");
  assert.match(fleetRendered, /ssh root@onesafe/, "Fleet table must display machine SSH host");
  assert.ok(liveButton("Sync"), "Remote machine row must provide a Sync button");
  setResponder();
}

// #84 shipped two conflicting `.fleet-table.actions-end` width blocks: the
// later one silently won, so the earlier percentages were dead code that could
// bite the next editor. Column rules for a given table must be declared once.
async function testFleetTableColumnWidthsDeclaredOnce() {
  const css = readFileSync(join(dirname(appJsPath), "style.css"), "utf8");
  const count = (selector) => css.split(selector).length - 1;
  for (const child of [1, 2, 3, 4, 5]) {
    const selector = `.table-wrap.fleet-table.actions-end th:nth-child(${child})`;
    assert.equal(count(selector), 1, `${selector} must be declared exactly once`);
  }
  // The surviving five-column shares must partition the table width.
  const widths = [...css.matchAll(/\.table-wrap\.fleet-table\.actions-end th:nth-child\(\d\) \{ width: (\d+)%; \}/g)]
    .map((m) => Number(m[1]));
  assert.equal(widths.length, 5, "five-column fleet table needs five width rules");
  assert.equal(widths.reduce((a, b) => a + b, 0), 100, "fleet column widths must sum to 100%");
  const fourCol = [...css.matchAll(/\.table-wrap\.fleet-table th:nth-child\(\d\) \{ width: (\d+)%; \}/g)]
    .map((m) => Number(m[1]));
  assert.equal(fourCol.length, 4, "four-column fleet table needs four width rules");
  assert.equal(fourCol.reduce((a, b) => a + b, 0), 100, "four-column widths must sum to 100%");
}


async function testProfileSaveIsGatedOnPreview() {
  // Open the new-profile dialog the way the panel does (initially disabled),
  // preview, edit → Save must lock again until re-previewed.
  const save = need("profile-save");
  need("profile-name").value = "dev";
  need("profile-toml").value = '[agents.models]\nclaude = "sonnet"\n';
  assert.equal(save.disabled, true, "Save must start disabled before any preview");

  setResponder(() => ({ ok: true, result: { diff: "+[agents.models]\n" }, diagnostics: [] }));
  const mark = baseline();
  need("profile-preview").fire("click", { preventDefault() {} });
  await flush();
  assert.equal(save.disabled, false, "a successful preview enables Save");
  const previewCall = callSince(mark, "profile/set");
  assert.ok(previewCall, "the preview posts profile/set");
  assert.equal(previewCall.body.dry_run, true);
  assert.equal(previewCall.body.toml, '[agents.models]\nclaude = "sonnet"\n');

  // Any edit after the preview invalidates it.
  need("profile-toml").fire("input");
  assert.equal(save.disabled, true, "an edit after preview disables Save");
  need("profile-name").fire("input");
  assert.equal(save.disabled, true);

  // Re-previewing the (edited) payload enables Save again.
  need("profile-preview").fire("click", { preventDefault() {} });
  await flush();
  assert.equal(save.disabled, false, "re-preview enables Save again");

  // A failed preview must never enable Save.
  setResponder(() => ({ ok: false, error: "invalid profile", diagnostics: [] }));
  need("profile-preview").fire("click", { preventDefault() {} });
  await flush();
  assert.equal(save.disabled, true, "a failed preview keeps Save disabled");

  // A preview response that arrives after the form moved on is ignored: no
  // diff, Save stays disabled (QA round-2 finding 1).
  let releaseStale;
  setResponder(() => new Promise((resolve) => {
    releaseStale = () => resolve({ ok: true, result: { diff: "+stale\n" }, diagnostics: [] });
  }));
  need("profile-preview").fire("click", { preventDefault() {} });
  await flush();
  need("profile-toml").value = '[agents.models]\nclaude = "opus"\n'; // inflight edit
  releaseStale();
  await flush();
  assert.equal(save.disabled, true, "a stale preview response keeps Save disabled");
  assert.equal(need("profile-diff").hidden, true, "a stale response must not render a diff");

  // Save re-checks the payload even if the input events were bypassed by a
  // programmatic change: nothing may be acted on that was not previewed.
  setResponder(() => ({ ok: true, result: { diff: "+x\n" }, diagnostics: [] }));
  need("profile-preview").fire("click", { preventDefault() {} });
  await flush();
  assert.equal(save.disabled, false);
  need("profile-toml").value = "[agents.models]\n"; // no input event fired
  const guardMark = baseline();
  need("profile-form").fire("submit", { preventDefault() {} });
  await flush();
  assert.equal(save.disabled, true, "save re-checks the previewed payload");
  assert.ok(!callSince(guardMark, "profile/set"), "an unpreviewed payload must not be posted");
  assert.notEqual(need("profile-error").textContent, "", "the guard explains why save was blocked");
  setResponder();
}

async function testPlanPreviewDrawsChangesAndCountsTheRest() {
  const file = (n) => ({ path: `/home/.claude/skills/s/${n}.md`, action: "unchanged", changed: false, drift: false, private: false, diff: "" });
  const changed = { path: "/home/.claude/CLAUDE.md", action: "modify", changed: true, drift: false, private: false, diff: "+new line" };
  const drifted = { ...file(0), path: "/home/.claude/drifted.md", drift: true };
  const total = { claude: 8423, codex: 1, pi: 0 };
  // Like the server: changed and drifted files, and the first unchanged ones.
  const plan = (keep) => ({
    target: "global", changes: 1,
    agents: Object.entries(total).map(([id, unchanged]) => ({
      id, status: id === "claude" ? "planned" : "unchanged", unchanged,
      files: [...(id === "claude" ? [changed, drifted] : []), ...Array.from({ length: Math.min(keep, unchanged) }, (_, i) => file(i + 1))],
    })),
  });
  const answer = (call) => {
    const keep = call.path.match(/^plan\?unchanged=(\d+)$/);
    return { ok: true, diagnostics: [], result: keep ? plan(Number(keep[1])) : {} };
  };
  setResponder(answer);
  const text = (node) => (typeof node === "string" ? node : (node.children || []).map(text).join(" "));
  const rows = () => {
    const all = [];
    const walk = (node) => {
      if (!(node instanceof FakeElement)) return;
      if (node.tagName === "TBODY") all.push(node.children.length);
      else node.children.forEach(walk);
    };
    walk(view);
    return all;
  };
  const created = allElements.length;
  await sandbox.show("profiles");
  await flush();
  assert.deepEqual(rows(), [2], "only the change and the drifted file are drawn");
  assert.ok(allElements.length - created < 200, `${allElements.length - created} elements created`);
  assert.match(text(view), /\+new line/);
  assert.match(text(view), /drifted\.md/, "a drifted file is never folded away");
  assert.match(text(view), /8,423 unchanged files/);
  assert.match(text(view), /codex \(unchanged\) No changes\. .*1 unchanged file /);
  assert.match(text(view), /pi \(unchanged\) No files in this plan\./);

  const showFor = (agent) => findButton(view, `Show unchanged files for ${agent}`);
  for (const shown of [100, 200, 400, 800, 1300]) {
    showFor("claude").fire("click");
    await flush();
    assert.deepEqual(rows(), [2, shown], "the unchanged files stay reachable, a page at a time");
  }
  assert.match(text(view), /Showing the first 1,300 of 8,423 unchanged files\./);

  // A failed request keeps the rows, so the click can be repeated.
  setResponder(() => ({ ok: false, diagnostics: [{ severity: "error", message: "locked" }] }));
  showFor("claude").fire("click");
  await flush();
  assert.deepEqual(rows(), [2, 1300]);
  assert.ok(showFor("claude"));

  setResponder(answer);
  showFor("codex").fire("click");
  await flush();
  assert.deepEqual(rows(), [2, 1300, 1]);
  assert.ok(!showFor("codex"), "nothing is left to ask for");
  assert.match(text(view), /Showing all 1 unchanged file\./);
  setResponder();
}

// The live button with this aria-label or text.
function findButton(node, label) {
  if (!(node instanceof FakeElement)) return null;
  if (node.tagName === "BUTTON" && (node.attributes["aria-label"] === label || node.children[0] === label)) return node;
  for (const child of node.children) {
    const found = findButton(child, label);
    if (found) return found;
  }
  return null;
}

// Between opening the view and a click, one file is put back and another one
// changes: the page must show the new plan whole, and apply only what it shows.
async function testPlanPreviewShowsAndAppliesOnePlan() {
  const file = (path, changed) => ({
    path, action: changed ? "modify" : "unchanged", changed, drift: false, private: false, diff: changed ? `+edit of ${path}` : "",
  });
  let changed = "A";
  let extra = {};
  const plan = (keep) => {
    const files = ["A", "B", "C"].map((path) => file(path, path === changed));
    const rest = files.filter((f) => !f.changed);
    return Object.assign({
      target: "global", changes: 1,
      agents: [{ id: "claude", status: "planned", unchanged: rest.length, files: [...files.filter((f) => f.changed), ...rest.slice(0, keep)] }],
    }, extra);
  };
  const answer = (call) => {
    const keep = call.path.match(/^plan\?unchanged=(\d+)$/);
    return { ok: true, diagnostics: [], result: keep ? plan(Number(keep[1])) : {} };
  };
  setResponder(answer);
  const text = (node) => (typeof node === "string" ? node : (node.children || []).map(text).join(" "));
  const actionsOf = (path) => {
    const found = [];
    const walk = (node) => {
      if (!(node instanceof FakeElement)) return;
      if (node.tagName === "TR" && text(node.children[0]) === path) found.push(text(node.children[1]));
      node.children.forEach(walk);
    };
    walk(view);
    return found;
  };
  const open = async () => {
    await sandbox.show("profiles");
    await flush();
  };
  const apply = async () => {
    const mark = baseline();
    findButton(actions, "Apply (sync)").fire("click");
    await flush();
    await flush();
    return callSince(mark, "sync");
  };

  await open();
  assert.deepEqual([actionsOf("A"), actionsOf("B")], [["modify"], []]);
  changed = "B";
  findButton(view, "Show unchanged files for claude").fire("click");
  await flush();
  assert.deepEqual([actionsOf("A"), actionsOf("B"), actionsOf("C")], [["unchanged"], ["modify"], ["unchanged"]], "every file is shown once, as the new plan has it");
  assert.match(text(view), /\+edit of B/);
  assert.doesNotMatch(text(view), /\+edit of A/);
  assert.ok(await apply(), "the plan on screen can be applied");

  // The plan changes after it was drawn: nothing is applied, the new one is shown.
  await open();
  changed = "A";
  assert.equal(await apply(), undefined, "a plan nobody has seen is never applied");
  assert.match(text(view), /\+edit of A/);
  assert.doesNotMatch(text(view), /\+edit of B/);
  assert.ok(await apply(), "once it was shown it can be applied");

  // Changes that belong to no agent are part of what is applied: they are shown too.
  await open();
  extra = {
    files: [file("/home/.gitconfig", true)], unchanged: 0,
    installs: [{ agent: "codex", version: "9.9.9", action: "install" }],
    approvals: [{ kind: "mcp_server", name: "tools", detail: "run-tools" }],
  };
  assert.equal(await apply(), undefined);
  assert.match(text(view), /edit of \/home\/\.gitconfig/);
  assert.match(text(view), /Install codex 9\.9\.9/);
  assert.match(text(view), /Needs approval tools run-tools/);
  assert.ok(await apply());

  // A plan that cannot be read is not applied.
  setResponder(() => ({ ok: false, diagnostics: [{ severity: "error", message: "locked" }], result: null }));
  assert.equal(await apply(), undefined);

  // Of two clicks in flight, only the newest plan is drawn.
  extra = {};
  changed = "A";
  setResponder(answer);
  await open();
  const pending = [];
  setResponder((call) => new Promise((resolve) => pending.push(() => resolve(answer(call)))));
  const button = findButton(view, "Show unchanged files for claude");
  button.fire("click");
  await flush();
  const applying = apply();
  await flush();
  changed = "B";
  pending[1]();
  await flush();
  changed = "C";
  pending[0]();
  await flush();
  assert.equal(await applying, undefined);
  assert.match(text(view), /\+edit of B/, "a late reply does not replace a newer plan");

  // The check of the plan confirmed arrives after another plan was drawn: it
  // still matches what was confirmed, but no longer what would be applied.
  changed = "A";
  setResponder(answer);
  await open();
  const late = [];
  setResponder((call) => {
    const reply = answer(call);
    return new Promise((resolve) => late.push(() => resolve(reply)));
  });
  const mark = baseline();
  findButton(actions, "Apply (sync)").fire("click");
  await flush();
  await flush();
  changed = "B";
  findButton(view, "Show unchanged files for claude").fire("click");
  await flush();
  late[1]();
  await flush();
  assert.match(text(view), /\+edit of B/);
  late[0]();
  await flush();
  await flush();
  assert.equal(callSince(mark, "sync"), undefined, "an outdated check never lets a newer plan through");
  assert.match(text(view), /\+edit of B/);
  setResponder();
}

async function testMcpFormUsesJsonArrayValues() {
  // Render the profiles view so the MCP form exists.
  tabs.find((t) => t.dataset.view === "profiles").fire("click");
  await flush();

  const save = need("mcp-save");
  assert.equal(save.disabled, true, "MCP Save must start disabled before any preview");

  // JSON array values (QA round-2 finding 3): whitespace, empty strings and
  // commas must survive verbatim instead of being trimmed or split.
  need("mcp-name").value = "context";
  need("mcp-command").value = "npx";
  need("mcp-args").value = '["-y", "--cache=/tmp/a,b", " padded ", ""]';
  need("mcp-env").value = '["MSG=hello, world", "API_KEY=native://app/api-key"]';
  need("mcp-header").value = '["Authorization=native://app/token"]';

  setResponder(() => ({ ok: true, result: { diff: "+command = \"npx\"\n" }, diagnostics: [] }));
  assert.ok(liveButton("Preview diff"), "the MCP form has a Preview diff button");
  const mark = baseline();
  liveButton("Preview diff").fire("click");
  await flush();

  const previewCall = callSince(mark, "mcp-server/add");
  assert.ok(previewCall, "the preview posts mcp-server/add");
  assert.equal(previewCall.body.dry_run, true);
  assert.deepEqual(previewCall.body.args, ["-y", "--cache=/tmp/a,b", " padded ", ""]);
  assert.deepEqual(previewCall.body.env, ["MSG=hello, world", "API_KEY=native://app/api-key"]);
  assert.deepEqual(previewCall.body.header, ["Authorization=native://app/token"]);
  assert.equal(save.disabled, false, "a successful preview enables Save");

  need("mcp-command").fire("input");
  assert.equal(save.disabled, true, "an edit after preview disables Save");

  // Unparsable list values block the preview, clear the old diff and keep
  // Save disabled.
  need("mcp-args").value = "-y";
  liveButton("Preview diff").fire("click");
  await flush();
  assert.equal(save.disabled, true, "unparsable JSON keeps Save disabled");
  assert.ok(need("mcp-error").textContent.includes("JSON array"), "the parse error is shown");
  assert.equal(need("mcp-diff").hidden, true, "a failed parse clears the old diff");
  setResponder();
}

async function testFindContextDrawsTheFirstMatchesAndShowsMoreOnRequest() {
  const TOTAL = 42669;
  let total = TOTAL;
  const match = (n) => ({ file: `/skills/${n}/SKILL.md`, line: n, layer: "native", agents: ["claude"], excerpt: `deploy ${n}` });
  const answer = (call) => {
    const params = new URLSearchParams(call.path.split("?")[1]);
    const count = Math.min(Number(params.get("limit") || total), total);
    return { ok: true, diagnostics: [], cli: "muster why deploy", result: { total, matches: Array.from({ length: count }, (_, i) => match(i + 1)) } };
  };
  setResponder(answer);
  const text = (node) => (typeof node === "string" ? node : (node.children || []).map(text).join(" "));
  const rows = () => view.querySelector("tbody").children;
  const search = async (query) => {
    await sandbox.show("why");
    view.querySelector("input").value = query;
    liveButton("Search").fire("click");
    await flush();
  };
  const created = allElements.length;
  await search("deploy");
  assert.equal(rows().length, 100, "only the first matches are drawn");
  assert.ok(allElements.length - created < 2000, `${allElements.length - created} elements created`);
  assert.match(text(view), /Showing the first 100 of 42,669 matches\./, "the view says the list is partial");

  const more = liveButton("Show more matches");
  const firstRow = rows()[0];
  // What is typed after the search does not change what "more" means.
  view.querySelector("input").value = "other";
  for (const shown of [200, 400, 800, 1300]) {
    more.fire("click");
    await flush();
    assert.equal(rows().length, shown);
  }
  assert.equal(lastCall().path, "why?text=deploy&limit=1300");
  assert.match(text(rows()[1299]), /deploy 1300/);
  assert.equal(rows()[0], firstRow, "only the new rows are drawn");
  assert.match(text(view), /Showing the first 1,300 of 42,669 matches\./);

  // A failed request keeps the rows, so the click can be repeated.
  setResponder(() => ({ ok: false, diagnostics: [{ severity: "error", message: "unreadable" }] }));
  more.fire("click");
  await flush();
  assert.equal(rows().length, 1300);
  assert.equal(more.hidden, false);

  // When a file changed in between, every row is drawn again.
  total = 1500;
  setResponder((call) => {
    const page = answer(call);
    page.result.matches[0].excerpt = "deploy edited";
    return page;
  });
  more.fire("click");
  await flush();
  assert.equal(rows().length, 1500);
  assert.match(text(rows()[0]), /deploy edited/);
  assert.equal(more.hidden, true, "nothing is left to ask for");
  assert.match(text(view), /Showing all 1,500 matches\./);

  total = 7;
  setResponder(answer);
  await search("rare");
  assert.equal(rows().length, 7);
  assert.doesNotMatch(text(view), /Showing/, "a complete list needs no note");
  total = 0;
  await search("absent");
  assert.match(text(view), /No matches\./);
  setResponder();
}

async function testFindContextIgnoresAnswersThatComeTooLate() {
  const pending = [];
  const answer = (call) => {
    const params = new URLSearchParams(call.path.split("?")[1]);
    const text = params.get("text");
    return { ok: true, diagnostics: [], cli: `muster why ${text} --limit ${params.get("limit")}`, result: {
      total: 500, matches: Array.from({ length: Number(params.get("limit")) }, (_, i) => ({ file: `/${text}/${i}`, line: 1, agents: [], excerpt: text })),
    } };
  };
  const hold = () => setResponder((call) => (call.path.startsWith("why?")
    ? new Promise((resolve) => pending.push(() => resolve(answer(call))))
    : { ok: true, diagnostics: [], result: {} }));
  const release = async () => {
    pending.shift()();
    await flush();
  };
  const rows = () => view.querySelector("tbody").children;
  const text = (node) => (typeof node === "string" ? node : (node.children || []).map(text).join(" "));
  const search = (query) => {
    view.querySelector("input").value = query;
    liveButton("Search").fire("click");
  };
  const leave = async () => {
    await sandbox.show("machines");
    await flush();
    const footer = need("cli").textContent;
    await release();
    assert.equal(need("cli").textContent, footer, "the footer belongs to the view on screen");
    assert.doesNotMatch(footer, /why/);
  };

  // The first search answers after the user left.
  hold();
  await sandbox.show("why");
  search("alpha");
  await flush();
  await leave();

  // "Show more matches" answers after the user left.
  await sandbox.show("why");
  search("alpha");
  await flush();
  await release();
  assert.equal(need("cli").textContent, "muster why alpha --limit 100");
  liveButton("Show more matches").fire("click");
  await flush();
  await leave();

  // It answers after a newer search did.
  await sandbox.show("why");
  search("alpha");
  await flush();
  await release();
  liveButton("Show more matches").fire("click");
  await flush();
  view.querySelector("input").value = "beta";
  view.querySelector("input").fire("keydown", { key: "Enter" });
  await flush();
  const late = pending.shift();
  await release();
  late();
  await flush();
  assert.equal(rows().length, 100);
  assert.match(text(rows()[0]), /beta/);
  assert.equal(need("cli").textContent, "muster why beta --limit 100");
  setResponder();
}

async function testMcpPreviewIgnoresStaleResponse() {
  tabs.find((t) => t.dataset.view === "profiles").fire("click");
  await flush();
  const save = need("mcp-save");

  need("mcp-name").value = "context";
  need("mcp-args").value = '["-y"]';
  let releaseStale;
  setResponder(() => new Promise((resolve) => {
    releaseStale = () => resolve({ ok: true, result: { diff: "+stale\n" }, diagnostics: [] });
  }));
  liveButton("Preview diff").fire("click");
  await flush();
  need("mcp-args").value = '["-y", "other"]'; // inflight edit
  releaseStale();
  await flush();
  assert.equal(save.disabled, true, "a stale preview response keeps Save disabled");
  assert.equal(need("mcp-diff").hidden, true, "a stale response must not render a diff");
  setResponder();
}

async function testMcpEditClearsPreviewAndGuardsSave() {
  // The profiles view re-rendered; the server list has one Edit button wired
  // to openMcpEdit. Its values include the awkward ones, so the fill →
  // preview → save round trip must be lossless.
  const servers = [
    {
      name: "context",
      transport: "stdio",
      server: {
        command: "npx",
        args: ["-y", " padded ", ""],
        env: { MSG: "hello, world" },
        headers: {},
      },
    },
  ];
  setResponder((call) => {
    if (call.path === "mcp-servers") return { ok: true, result: { servers }, diagnostics: [] };
    if (call.path === "profiles") return { ok: true, result: { profiles: [] }, diagnostics: [] };
    if (call.path === "plan?unchanged=0") return { ok: true, result: { agents: [] }, diagnostics: [] };
    return { ok: true, result: {}, diagnostics: [], cli: "muster" };
  });
  tabs.find((t) => t.dataset.view === "profiles").fire("click");
  await flush();

  const save = need("mcp-save");

  // Preview first: Save enabled and the diff visible.
  need("mcp-name").value = "context";
  need("mcp-command").value = "npx";
  need("mcp-args").value = '["-y", " padded ", ""]';
  need("mcp-env").value = '["MSG=hello, world"]';
  liveButton("Preview diff").fire("click");
  await flush();
  assert.equal(save.disabled, false);
  assert.equal(need("mcp-diff").hidden, false);

  // Opening an edit clears the earlier preview state and locks Save (QA
  // round-2 finding 2), and the fill keeps every value verbatim.
  const edit = allElements.filter((el) => el.tagName === "BUTTON" && el.children[0] === "Edit").at(-1);
  edit.fire("click");
  assert.equal(need("mcp-args").value, JSON.stringify(["-y", " padded ", ""], null, 2));
  assert.equal(need("mcp-env").value, JSON.stringify(["MSG=hello, world"], null, 2));
  assert.equal(save.disabled, true, "opening an edit locks Save");
  assert.equal(need("mcp-diff").hidden, true, "opening an edit clears the diff");
  assert.equal(need("mcp-error").textContent, "", "opening an edit clears the error");

  // A locked Save must not post anything.
  const lockedMark = baseline();
  save.fire("click", { preventDefault() {} });
  await flush();
  assert.ok(!callSince(lockedMark, "mcp-server/add"), "a locked Save must not post");

  // Re-preview the filled values, then save round-trips them exactly.
  setResponder(() => ({ ok: true, result: { diff: "+args\n" }, diagnostics: [] }));
  liveButton("Preview diff").fire("click");
  await flush();
  assert.equal(save.disabled, false, "the filled values preview cleanly");
  const savedMark = baseline();
  save.fire("click", { preventDefault() {} });
  await flush();
  const saveCall = callSince(savedMark, "mcp-server/add");
  assert.ok(saveCall, "saving posts mcp-server/add");
  assert.equal(saveCall.body.confirm, true);
  assert.deepEqual(saveCall.body.args, ["-y", " padded ", ""]);
  assert.deepEqual(saveCall.body.env, ["MSG=hello, world"]);
  setResponder();
}

async function testProvidersViewListsReferencesAndAddsAndRemoves() {
  setResponder((call) => ({ ok: true, result: call.path === "providers" ? { providers: [{
    id: "gateway", kind: "anthropic", base_url: "https://example.invalid",
    default_model: "example-model", key: "env://EXAMPLE_KEY", agents: ["claude"]
  }], subscriptions: [
    { agent: "claude", installed: true, logged_in: true },
    { agent: "codex", installed: true, logged_in: false }
  ] } : {}, diagnostics: [] }));
  const mark = baseline();
  tabs.find((t) => t.dataset.view === "providers").fire("click");
  await flush();
  assert.ok(callSince(mark, "providers"));
  const text = (node) => node instanceof FakeElement
    ? [node.textContent, ...node.children.map(text)].join(" ") : String(node);
  for (const expected of ["gateway", "anthropic", "https://example.invalid", "example-model", "env://EXAMPLE_KEY", "claude"]) {
    assert.ok(text(view).includes(expected), `provider table includes ${expected}`);
  }
  const body = text(view);
  for (const expected of ["Subscriptions on this machine", "Signed in", "Not signed in", "muster provider login codex", "Custom endpoints (advanced)"]) {
    assert.ok(body.includes(expected), `providers view includes ${expected}`);
  }
  assert.ok(!body.includes("muster provider login claude"), "signed-in agent shows no login command");
  const details = (function find(node) {
    if (!(node instanceof FakeElement)) return null;
    if (node.tagName === "DETAILS") return node;
    for (const kid of node.children) { const f = find(kid); if (f) return f; }
    return null;
  })(view);
  assert.ok(details, "custom endpoints are in a details element");
  assert.equal(details.getAttribute("open"), "", "details open when a provider is configured");
  need("provider-id").value = "local";
  need("provider-kind").value = "ollama";
  need("provider-url").value = "http://localhost:11434/v1";
  need("provider-model").value = "local-model";
  need("provider-key").value = "env://LOCAL_KEY";
  need("provider-form").fire("submit", { preventDefault() {} });
  await flush();
  const added = callSince(mark, "provider/add");
  assert.ok(added);
  assert.equal(added.body.confirm, true);
  assert.equal(added.body.id, "local");
  assert.equal(added.body.kind, "ollama");
  assert.equal(added.body["base-url"], "http://localhost:11434/v1");
  assert.equal(added.body["default-model"], "local-model");
  assert.equal(added.body.key, "env://LOCAL_KEY");
  const rmMark = baseline();
  liveButton("Remove").fire("click");
  await flush();
  const removed = callSince(rmMark, "provider/rm");
  assert.ok(removed);
  assert.equal(removed.body.id, "gateway");
  assert.equal(removed.body.confirm, true);
  setResponder();
}

async function testSecretPolicyDialogThreeStatesAndExactChange() {
  // Secrets across the policy states, like `secret list` reports them —
  // including the approval-only state (no allow list, approval policy kept).
  setResponder((call) => {
    if (call.path === "secrets" || call.path === "secret/requests" || call.path === "secret/leases") {
      const secret = (name, extra) => Object.assign({
        reference: `native://app/${name}`, allow: [], policy_state: "none",
        approval: "none", approval_ttl: null, updated_at: "2026-11-09T12:00:00Z",
        updated_by: "box", readers: [],
      }, extra);
      const result = call.path === "secrets"
        ? [
            secret("none"),
            secret("denied", { policy_state: "deny_all" }),
            secret("shared", { policy_state: "allows", allow: ["claude"], approval: "each", approval_ttl: "30m" }),
            secret("gated", { policy_state: "approval_only", approval: "each", approval_ttl: "45m" }),
          ]
        : [];
      return { ok: true, diagnostics: [], result };
    }
    if (call.path === "secret/allow") {
      return { ok: true, diagnostics: [], result: { reference: "native://app/shared", policy_state: "deny_all", quorum: null, committed: true } };
    }
    return { ok: true, result: {}, diagnostics: [] };
  });
  await sandbox.show("secrets");
  await flush();
  const text = (node) => (typeof node === "string" ? node : (node.children || []).map(text).join(" "));
  const rendered = text(view);
  // The states render as distinct labels, never flattened.
  assert.match(rendered, /no policy/, "absent policy must be labeled");
  assert.match(rendered, /deny all/, "explicit empty allow must be labeled");
  assert.match(rendered, /allowed: claude/, "entry list must be labeled");
  assert.match(rendered, /per-use approval \(30m\)/, "approval policy must be visible");
  assert.match(rendered, /no allow list/, "approval-only policy must be labeled as such");

  // Open the editor on the third secret: the current state is taught.
  const editButtons = allElements.filter((el) => el.tagName === "BUTTON" && el.children[0] === "Edit policy");
  assert.equal(editButtons.length, 4, "every secret row gets an Edit policy button");
  editButtons[2].fire("click");
  await flush();
  assert.equal(need("secret-policy-ref").textContent, "native://app/shared");
  assert.match(need("secret-policy-current").textContent, /allow = \[claude\]/, "current entries are shown");
  assert.match(need("secret-policy-current").textContent, /Approval "each" \(ttl 30m\)/, "preserved approval is stated");
  assert.equal(byId("secret-policy-state-allows").checked, true, "current state preselected");
  assert.equal(need("secret-policy-entries").value, "claude", "entries prefilled");

  // Switch to deny-everyone and save: the exact body posts through the
  // signed circuit (`secret/allow`), with confirmation attached.
  const check = (state) => {
    // The fake DOM does not uncheck sibling radios automatically.
    for (const radio of policyRadios) radio.checked = radio.value === state;
  };
  check("deny_all");
  need("secret-policy-entries").value = "";
  const mark = baseline();
  need("secret-policy-save").fire("click");
  await flush();
  const call = callSince(mark, "secret/allow");
  assert.ok(call, "save posts secret/allow");
  assert.deepEqual(call.body, { reference: "native://app/shared", deny_all: true, confirm: true });

  // The remove state posts `remove`, the agent list posts entries.
  editButtons[0].fire("click");
  await flush();
  check("none");
  const mark2 = baseline();
  need("secret-policy-save").fire("click");
  await flush();
  assert.deepEqual(callSince(mark2, "secret/allow").body, { reference: "native://app/none", remove: true, confirm: true });

  editButtons[2].fire("click");
  await flush();
  check("allows");
  need("secret-policy-entries").value = "claude, codex@demo";
  const mark3 = baseline();
  need("secret-policy-save").fire("click");
  await flush();
  assert.deepEqual(callSince(mark3, "secret/allow").body, { reference: "native://app/shared", entry: ["claude", "codex@demo"], confirm: true });

  // "allows" without entries refuses to post.
  editButtons[0].fire("click");
  await flush();
  check("allows");
  need("secret-policy-entries").value = "";
  const mark4 = baseline();
  need("secret-policy-save").fire("click");
  await flush();
  assert.equal(callSince(mark4, "secret/allow"), undefined, "empty allows state must not post");
  assert.match(need("secret-policy-error").textContent, /Name at least one agent/);

  // Removing the allow list of an approval-only secret keeps the approval
  // policy, and the confirmation must teach exactly that — not "no policy".
  editButtons[3].fire("click");
  await flush();
  assert.match(need("secret-policy-current").textContent, /no allow list \(the approval policy is kept/, "approval-only current state is taught");
  assert.equal(byId("secret-policy-state-none").checked, true, "approval-only edits like no-allow-list");
  check("none");
  const confirmMessages = [];
  const previousConfirm = sandbox.confirm;
  sandbox.confirm = (message) => { confirmMessages.push(message); return true; };
  const mark5 = baseline();
  need("secret-policy-save").fire("click");
  await flush();
  sandbox.confirm = previousConfirm;
  assert.deepEqual(callSince(mark5, "secret/allow").body, { reference: "native://app/gated", remove: true, confirm: true });
  assert.ok(confirmMessages.length, "a confirmation was requested");
  assert.match(confirmMessages[0], /the approval policy is kept: per-use approval, ttl 45m/, "confirmation teaches the approval survival");
  assert.doesNotMatch(confirmMessages[0], /To: no access policy\./, "confirmation must not claim no policy while an approval policy remains");
  setResponder();
}

async function testDashboardAgentsSummaryIsHonest() {
  setResponder((call) => {
    if (call.path.startsWith("status")) {
      return {
        ok: true, diagnostics: [],
        result: {
          machines: [{ name: "box", platform: "linux-x86_64", version: "0.1.0", status: "current", is_current: true, last_sync: null }],
          sync: null, pending: { members: [], machines: [] }, drift: { members: [], machines: [] },
          pending_secret_approvals: [{ id: "r1", reference: "native://app/api", agent: "claude", requested_at: 1 }],
        },
      };
    }
    if (call.path === "schedule") {
      return { ok: true, diagnostics: [], result: { enabled: false } };
    }
    if (call.path === "agents") {
      return {
        ok: true, diagnostics: [],
        result: { agents: [
          { id: "claude", experimental: false, enabled: true, detected: true, available: true, platforms: ["linux"] },
          { id: "pi", experimental: true, enabled: false, detected: false, available: true, platforms: ["linux"] },
        ] },
      };
    }
    return { ok: true, result: {}, diagnostics: [] };
  });
  await sandbox.show("dashboard");
  await flush();
  const text = (node) => (typeof node === "string" ? node : (node.children || []).map(text).join(" "));
  const rendered = text(view);
  assert.match(rendered, /Agents on this machine/, "dashboard must show the agents section");
  assert.match(rendered, /Enabled comes from the shared config/, "the summary must explain what enabled/detected mean");
  assert.match(rendered, /None of these say the agent is signed in or reachable/, "must not promise connectivity or authentication");
  assert.match(rendered, /Pending approvals \(1\)/, "pending secret approvals count towards attention");
  assert.match(rendered, /native:\/\/app\/api\s+for claude/, "the pending approval names reference and agent");
  assert.ok(liveButton("Review secret approvals"), "attention links to the Secrets view");
  setResponder();
}

async function testDashboardIsDrawnBeforeTheFullStatus() {
  const machines = [{ name: "box", platform: "linux-x86_64", version: "0.1.0", status: "current", is_current: true, last_sync: null }];
  const text = (node) => (typeof node === "string" ? node : (node.children || []).map(text).join(" "));
  const load = async () => {
    let finish;
    const full = new Promise((resolve) => { finish = resolve; });
    setResponder((call) => (call.path === "status" ? full
      : { ok: true, diagnostics: [], result: call.path === "status?quick=true" ? { machines, sync: null } : {} }));
    // Not awaited: the page must be drawn while the full status is running.
    sandbox.show("dashboard");
    await flush();
    return async (answer) => { finish(answer); await flush(); };
  };
  const checkingSaysSo = () => {
    assert.match(text(view), /box/, "the machines are drawn without the full status");
    assert.match(text(view), /Needs attention Checking Comparing this machine with the shared setup/);
    assert.match(text(view), /Still checking whether this machine matches/);
    assert.doesNotMatch(text(view), /Nothing needs attention|converged/i, "an unfinished check never says all is well");
  };

  let finish = await load();
  checkingSaysSo();
  const typed = allElements.filter((node) => node.attributes["aria-label"] === "Minutes between syncs").at(-1);
  typed.value = "15";
  await finish({ ok: true, diagnostics: [{ severity: "warning", code: "skill_drift", message: "A skill changed" }], result: { machines, sync: null } });
  assert.match(text(view), /Needs attention 1 1 diagnostic/);
  assert.match(text(view), /A skill changed.*Fleet/, "the diagnostics go above the fleet");
  assert.doesNotMatch(text(view), /checking/i);
  assert.equal(allElements.filter((node) => node.attributes["aria-label"] === "Minutes between syncs").at(-1), typed, "the form is not drawn again");
  assert.equal(typed.value, "15");

  finish = await load();
  checkingSaysSo();
  await finish({ ok: true, diagnostics: [], result: { machines, sync: null } });
  assert.match(text(view), /Needs attention 0 Fleet converged/);
  assert.match(text(view), /Nothing needs attention/);

  // A check that fails is a problem to show, not a clean result.
  finish = await load();
  await finish({ ok: false, diagnostics: [{ severity: "error", code: "io", message: "unreadable file" }], result: null });
  assert.match(text(view), /box/);
  assert.match(text(view), /unreadable file/);
  assert.doesNotMatch(text(view), /Nothing needs attention|converged/i);

  // Nor is a reply that was cut off, is not an envelope, or fails without a reason.
  const announcer = byId("status-announcer") || seed("p", "status-announcer");
  for (const [answer, reason] of [
    [{ __cut: true }, /cut off or could not be read/],
    [null, /cut off or could not be read/],
    [{ ok: false, diagnostics: [] }, /failed without giving a reason/],
    [{ ok: false, diagnostics: [{ severity: "warning", code: "w", message: "minor" }], result: { machines, sync: null } }, /failed without giving a reason/],
  ]) {
    finish = await load();
    await finish(answer);
    assert.match(text(view), /box/, "what the quick status said stays");
    assert.match(text(view), reason);
    assert.match(announcer.textContent, /^The check failed\. /);
    assert.doesNotMatch(text(view) + announcer.textContent, /Nothing needs attention|converged|Check finished/i);
  }
  finish = await load();
  await finish({ ok: true, diagnostics: [], result: { machines, sync: null } });
  assert.equal(announcer.textContent, "Check finished. Fleet converged.");

  // An answer that arrives after the user left changes nothing.
  finish = await load();
  await sandbox.show("history");
  const history = text(view);
  await finish({ ok: true, diagnostics: [{ severity: "error", code: "late", message: "late" }], result: { machines, sync: null } });
  assert.equal(text(view), history);
  setResponder();
}

async function testHistoryShowsEventActor() {
  setResponder((call) => {
    if (call.path === "history?limit=50") {
      return {
        ok: true, diagnostics: [],
        result: {
          generations: [],
          commits: [],
          events: [
            { at: "2026-10-01T00:00:00Z", action: "secret.reveal", subject: "native://app/api", actor: null },
            { at: "2026-11-09T00:00:00Z", action: "secret.reveal", subject: "native://app/api", actor: "box" },
          ],
        },
      };
    }
    return { ok: true, result: {}, diagnostics: [] };
  });
  await sandbox.show("history");
  await flush();
  const text = (node) => (typeof node === "string" ? node : (node.children || []).map(text).join(" "));
  const rendered = text(view);
  assert.match(rendered, /Actor/, "events table has an Actor column");
  assert.match(rendered, /unknown/, "events without an actor show unknown");
  assert.match(rendered, /box/, "recorded actor is displayed");
  assert.match(rendered, /not a cryptographically verified identity/, "attribution is not claimed as verification");
  setResponder();
}

async function testHistoryDrawsOnePageAndShowsOlderOnRequest() {
  const range = (from, to) => Array.from({ length: to - from + 1 }, (_, i) => from + i);
  const event = (n) => ({ at: "2026-11-01T00:00:00Z", action: "secret.get", subject: `app/${n}`, actor: "box" });
  const generation = (n) => ({ number: n, created_at: "2026-11-01T00:00:00Z", kind: "apply", rollback_of: null, file_count: 3 });
  const pages = {
    "history?limit=50": {
      total: { generations: 51, events: 39000 },
      older: { generations: "generations:2", events: "events:900" },
      generations: range(2, 51).map(generation), events: range(38951, 39000).map(event), commits: [],
    },
    "history?limit=50&before=events%3A900": { older: { events: "events:800" }, events: range(38901, 38950).map(event) },
    "history?limit=100&before=events%3A800": { older: { events: "events:600" }, events: range(38801, 38900).map(event) },
    "history?limit=50&before=generations%3A2": { older: { generations: null }, generations: [generation(1)] },
  };
  setResponder((call) => ({ ok: true, diagnostics: [], result: pages[call.path] || {} }));
  const text = (node) => (typeof node === "string" ? node : (node.children || []).map(text).join(" "));
  const rows = () => {
    const bodies = [];
    const walk = (node) => {
      if (!(node instanceof FakeElement)) return;
      if (node.tagName === "TBODY") bodies.push(node.children);
      else node.children.forEach(walk);
    };
    walk(view);
    return { generations: bodies[0], events: bodies[1] };
  };
  await sandbox.show("history");
  await flush();
  assert.equal(rows().events.length, 50, "only one page of events is drawn");
  assert.equal(rows().generations.length, 50, "only one page of generations is drawn");
  assert.match(text(view), /Showing the newest 50 of 39,000 events\./, "the view says the list is partial");
  assert.match(text(view), /Showing the newest 50 of 51 generations\./);

  const olderEvents = liveButton("Show older events");
  olderEvents.fire("click");
  await flush();
  assert.equal(rows().events.length, 100);
  olderEvents.fire("click");
  await flush();
  assert.equal(rows().events.length, 200, "each click doubles what is shown");
  assert.match(text(rows().events[199]), /app\/38801/, "older rows follow the newer ones");
  assert.match(text(view), /Showing the newest 200 of 39,000 events\./);

  // A failed page keeps the rows and the cursor, so the click can be repeated.
  setResponder(() => ({ ok: false, diagnostics: [{ severity: "error", message: "corrupt generation" }] }));
  const olderGenerations = liveButton("Show older generations");
  olderGenerations.fire("click");
  await flush();
  assert.equal(rows().generations.length, 50);
  assert.equal(olderGenerations.hidden, false);

  setResponder((call) => ({ ok: true, diagnostics: [], result: pages[call.path] || {} }));
  olderGenerations.fire("click");
  await flush();
  assert.equal(olderGenerations.hidden, true, "nothing older is left to ask for");
  assert.match(text(view), /Showing all 51 generations\./);
  const mark = baseline();
  rows().generations[50].querySelector("button").fire("click");
  await flush();
  assert.deepEqual(callSince(mark, "rollback").body, { generation: 1, confirm: true }, "the oldest generation can be restored");
  setResponder();
}

async function testSecretApprovalsRequireConfirmationAndRefresh() {
  setResponder((call) => ({ ok: true, diagnostics: [], result:
    call.path === "secret/requests" ? [{ id: "request-1", reference: "native://app/key", agent: "claude", requested_at: 100 }] :
    call.path === "secret/leases" ? [{ id: "lease-1", reference: "native://app/key", agent: "claude", expires_at: 200 }] : [] }));
  await sandbox.show("secrets");
  assert.ok(liveButton("Approve"));
  assert.ok(liveButton("Deny"));
  assert.ok(liveButton("Revoke"));
  const previousConfirm = sandbox.confirm;
  sandbox.confirm = () => false;
  const canceled = baseline();
  liveButton("Approve").fire("click");
  await flush();
  assert.equal(callSince(canceled, "secret/approve"), undefined);
  sandbox.confirm = previousConfirm;
  for (const [label, action, id] of [["Approve", "approve", "request-1"], ["Deny", "deny", "request-1"], ["Revoke", "revoke", "lease-1"]]) {
    const mark = baseline();
    liveButton(label).fire("click");
    await flush();
    const posted = callSince(mark, "secret/" + action);
    assert.ok(posted);
    assert.deepEqual(posted.body, { id, confirm: true });
    assert.ok(callSince(mark, "secret/requests"));
    assert.ok(callSince(mark, "secret/leases"));
  }
  setResponder();
}

async function testEffectiveViewShowsStatesAndEscapesNames() {
  // The real `effective` schema: `instructions` is a list of sources (user
  // scope plus the project scope) and per-adapter states live in `adapters`.
  setResponder(() => ({ ok: true, diagnostics: [], result: {
    layers: [{ kind: "team", name: "team" }, { kind: "project", name: "/srv/demo" }],
    instructions: [
      { source: "AGENTS.md", layer: "team", approx_tokens: 2, adapters: { claude: { state: "in_sync" } } },
      { source: "demo/AGENTS.md", layer: "project", approx_tokens: 4, adapters: { claude: { state: "missing" } } },
    ],
    skills: [{ name: "<script>alert(1)</script>", origin: "local", layer: "team", verification: "unreviewed",
      description_tokens: 3, body_tokens: 13, adapters: { claude: { state: "drifted" } } }],
    mcp: [{ name: "context", layer: "team", transport: "stdio", overridden_layers: [], adapters: { claude: { state: "missing" } } }],
    subagents: [{ name: "reviewer", layer: "team", adapters: { claude: { state: "installed" } } }],
    totals: { claude: 42 }, extra_on_disk: { claude: ["personal"] },
  } }));
  await sandbox.show("effective");
  const nodes = [];
  const walk = (node) => { if (node instanceof FakeElement) { nodes.push(node); node.children.forEach(walk); } };
  walk(view); walk(actions);
  const text = nodes.flatMap((node) => [node.textContent, ...node.children.filter((c) => typeof c === "string")]).join(" ");
  // Both instruction sources render with their supplying layer.
  for (const expected of ["AGENTS.md", "team", "demo/AGENTS.md", "project",
    "<script>alert(1)</script>", "context", "reviewer", "42", "personal"]) {
    assert.ok(text.includes(expected), `effective view includes ${expected}`);
  }
  assert.ok(nodes.some((node) => node.children.includes("drifted") && node.getAttribute("class").includes("danger")));
  assert.ok(nodes.some((node) => node.children.includes("missing") && node.getAttribute("class").includes("danger")));
  assert.ok(nodes.some((node) => node.children.includes("in_sync")));
  assert.ok(nodes.some((node) => node.children.includes("installed")));
  assert.ok(!nodes.some((node) => node.tagName === "SCRIPT"));
  setResponder();
}

async function testSkillToggleControls() {
  setResponder((call) => ({ ok: true, diagnostics: [], result: call.path === "skills" ? { skills: [{ name: "pdf", origin: "local", status: "local", enabled: true }] } : {} }));
  await sandbox.show("skills");
  const mark = baseline();
  liveButton("Disable").fire("click");
  await flush();
  assert.deepEqual(callSince(mark, "disable").body, { item: "skill:pdf", confirm: true });

  // Disabled skill renders Enable button, not Disable button
  setResponder((call) => ({ ok: true, diagnostics: [], result: call.path === "skills" ? { skills: [{ name: "pdf", origin: "local", status: "local", enabled: false }] } : {} }));
  await sandbox.show("skills");
  const mark2 = baseline();
  liveButton("Enable").fire("click");
  await flush();
  assert.deepEqual(callSince(mark2, "enable").body, { item: "skill:pdf", confirm: true });
  setResponder();
}

async function testMcpToggleShowsOnlyValidAction() {
  setResponder((call) => ({
    ok: true, diagnostics: [],
    result: call.path === "mcp-servers" ? { servers: [{ name: "github", enabled: false, server: {} }] } : {},
  }));
  await sandbox.show("profiles");
  const mark = baseline();
  liveButton("Enable").fire("click");
  await flush();
  assert.deepEqual(callSince(mark, "enable").body, { item: "mcp:github", confirm: true });
  setResponder();
}

async function testCliFooterNotOverwrittenByBackgroundFetch() {
  setResponder((call) => ({
    ok: true, diagnostics: [], cli: call.path === "skills" ? "muster skill list" : "muster usage",
    result: call.path === "skills" ? { skills: [] } : {},
  }));
  await sandbox.show("skills");
  await flush();
  assert.equal(need("cli").textContent, "muster skill list");
  setResponder();
}

async function testLeavingAViewGivesUpItsRequestsOnly() {
  const original = sandbox.fetch;
  const open = {};
  let announced = [];
  sandbox.fetch = (path, options) => {
    const name = path.replace(/^\/api\//, "");
    if (name === "onboarding") announced.push(options.headers["X-Muster-Load"]);
    if (name !== "doctor" && name !== "skills/files?name=mine") return original(path, options);
    return new Promise((resolve, reject) => {
      open[name] = { signal: options.signal, headers: options.headers, resolve };
      if (options.signal) options.signal.addEventListener("abort", () => reject(new Error("aborted")));
    });
  };
  try {
    setResponder((call) => ({ ok: true, diagnostics: [], result: call.path === "machines" ? { machines: [], pending: [] } : {} }));
    await sandbox.show("machines");
    // Asked for by a dialog, not by a view that loads: it stays.
    const editing = vm.runInContext('api("skills/files?name=mine")', sandbox);
    announced = [];
    const left = sandbox.show("doctor");
    await flush();
    assert.equal(open.doctor.signal.aborted, false);
    const [page, number] = open.doctor.headers["X-Muster-Load"].split("/");
    await sandbox.show("machines");
    await left;
    assert.equal(open.doctor.signal.aborted, true, "the view left behind gives up its request");
    assert.equal(vm.runInContext("reconnecting", sandbox), false, "giving up a request is not a lost connection");
    assert.equal(view.getAttribute("aria-busy"), "false");
    assert.deepEqual(announced, [`${page}/${number}`, `${page}/${Number(number) + 1}`], "the next load outnumbers it");
    assert.equal(open["skills/files?name=mine"].signal, undefined);
    assert.equal(open["skills/files?name=mine"].headers, undefined);
    open["skills/files?name=mine"].resolve({ status: 200, json: async () => ({ ok: true, result: { files: [] } }) });
    assert.equal((await editing).ok, true);
  } finally {
    sandbox.fetch = original;
    setResponder();
  }
}

async function testUsageShowsUnusedItemsAsText() {
  setResponder((call) => ({ ok: true, diagnostics: [], result: call.path === "usage" ? { unused: [{ kind: "skill", name: "<unsafe>", suggestion: "muster disable skill:<unsafe>" }] } : { skills: [] } }));
  await sandbox.show("skills");
  const text = (node) => typeof node === "string" ? node : (node.children || []).map(text).join(" ");
  assert.match(text(view), /Usage/);
  assert.match(text(view), /<unsafe>/);
  assert.match(text(view), /muster disable skill:<unsafe>/);
  setResponder();
}

const USAGE_FIXTURE = {
  items: [
    { kind: "skill", name: "review", uses: 3, sessions: 2, last_used: "2099-01-02T00:00:00Z", agents: { claude: { uses: 3, sessions: 2 } } },
    { kind: "mcp", name: "docs", uses: 0, sessions: 0, last_used: null, agents: {} },
  ],
  unused: [{ kind: "mcp", name: "docs", suggestion: "muster disable mcp:docs" }],
  coverage: "partial",
  sessions_scanned: { claude: 2, codex: 0, opencode: 0 },
  sources: [
    { agent: "claude", status: "supported", directory: "~/.claude/projects", malformed_lines: 0, skipped: {} },
    { agent: "codex", status: "partial", directory: "~/.codex/sessions" },
    { agent: "opencode", status: "unsupported", directory: "~/.local/share/opencode" },
  ],
};

async function testUsageShowsCoverageActiveAndUnusedItems() {
  setResponder((call) => ({ ok: true, diagnostics: [], result: call.path === "usage" ? USAGE_FIXTURE : { skills: [] } }));
  await sandbox.show("skills");
  const text = (node) => typeof node === "string" ? node : (node.children || []).map(text).join(" ");
  const rendered = text(view);
  assert.match(rendered, /claude: 2/);
  assert.match(rendered, /unsupported: opencode/);
  assert.doesNotMatch(rendered, /unsupported: 2/);
  assert.match(rendered, /Active items/);
  assert.match(rendered, /review/);
  assert.match(rendered, /2099/);
  assert.doesNotMatch(rendered, /mcp docs 0/);
  assert.match(rendered, /Unused items/);
  assert.match(rendered, /muster disable mcp:docs/);
  setResponder();
}

async function testUsageWithoutSessionsExplainsNoCoverage() {
  const empty = { items: [], unused: [], coverage: "none", sessions_scanned: { claude: 0 }, sources: [{ agent: "claude", status: "supported" }] };
  setResponder((call) => ({ ok: true, diagnostics: [], result: call.path === "usage" ? empty : { skills: [] } }));
  await sandbox.show("skills");
  const text = (node) => typeof node === "string" ? node : (node.children || []).map(text).join(" ");
  assert.match(text(view), /No transcript sessions scanned/);
  setResponder();
}


async function testSkillsViewRendersUnmanagedSectionAndEscapesNames() {
  setResponder((call) => ({
    ok: true,
    diagnostics: [],
    result: call.path === "skills" ? {
      skills: [],
      auto_update: false,
      unmanaged: [
        {
          name: "<script>alert('xss')</script>",
          adapters: ["claude", "codex"],
          adapter: "claude",
          valid: true,
          description: "A dangerous skill",
          source: null,
        },
        {
          name: "ask-matt",
          adapters: ["codex"],
          adapter: "codex",
          valid: true,
          description: "From upstream",
          source: { name: "mattpocock/skills", url: "https://github.com/mattpocock/skills.git", path: "skills/engineering" },
        },
        {
          name: "broken",
          adapters: ["opencode"],
          adapter: "opencode",
          valid: false,
          problem: "missing SKILL.md frontmatter",
        },
      ],
    } : {},
  }));
  await sandbox.show("skills");
  const nodes = [];
  const walk = (node) => { if (node instanceof FakeElement) { nodes.push(node); node.children.forEach(walk); } };
  walk(view); walk(actions);
  const text = nodes.flatMap((node) => [node.textContent, ...node.children.filter((c) => typeof c === "string")]).join(" ");
  assert.ok(text.includes("On disk, not managed by Muster"), "renders unmanaged section");
  assert.ok(text.includes("<script>alert('xss')</script>"), "escapes name safely");
  assert.ok(text.includes("claude, codex"), "lists adapters");
  assert.ok(text.includes("A dangerous skill"), "shows valid description");
  assert.ok(text.includes("broken"), "lists invalid skill name");
  assert.ok(text.includes("missing SKILL.md frontmatter"), "shows invalid problem");
  assert.ok(!nodes.some((node) => node.tagName === "SCRIPT"), "no script tags injected");
  assert.ok(text.includes("mattpocock/skills"), "shows the upstream source");
  assert.ok(text.includes("own"), "shows own for skills without a source");
  const buttons = nodes.filter((node) => node.tagName === "BUTTON" && node.children.includes("Import as own"));
  assert.equal(buttons.length, 2, "renders import-as-own buttons");
  assert.equal(buttons[0].disabled, false, "valid skill has enabled button");
  assert.equal(buttons[1].disabled, true, "invalid skill has disabled button");
  const subscribe = nodes.filter((node) => node.tagName === "BUTTON" && node.children.includes("Subscribe"));
  assert.ok(subscribe.some((b) => !b.disabled), "a skill with a source gets a Subscribe button");
  assert.ok(nodes.some((node) => node.tagName === "BUTTON" && node.children.includes("Import all")), "renders Import all");
  assert.ok(nodes.some((node) => node.tagName === "BUTTON" && node.children.includes("Auto-update: off")), "renders the auto-update toggle");
  setResponder();
}

async function testApiDistinguishes401From403AndPreservesSession() {
  setResponder((call) => {
    if (call.path.startsWith("status")) {
      return {
        __status: 403,
        ok: false,
        error: "fleet state governance digest does not match muster.toml",
        diagnostics: [
          {
            severity: "error",
            code: "fleet_state_invalid",
            message: "fleet state governance digest does not match muster.toml",
            suggestion: "run `muster trust resign`",
          },
        ],
      };
    }
    return { ok: true, diagnostics: [], result: {} };
  });
  await sandbox.show("dashboard");
  await flush();
  const text = (node) => (typeof node === "string" ? node : [node.textContent || "", ...(node.children || []).map(text)].join(" "));
  const rendered403 = text(view);
  assert.doesNotMatch(rendered403, /Session expired/i, "403 must not claim session expired");
  assert.match(rendered403, /fleet_state_invalid/, "403 must surface security diagnostic code");
  assert.match(rendered403, /fleet state governance digest does not match muster\.toml/, "403 must show diagnostic message");
  assert.match(rendered403, /muster trust resign/, "403 must include suggestion");

  setResponder((call) => {
    if (call.path.startsWith("status")) {
      return { __status: 401, ok: false, error: "unauthorized" };
    }
    return { ok: true, diagnostics: [], result: {} };
  });
  await sandbox.show("dashboard");
  await flush();
  const rendered401 = text(view);
  assert.match(rendered401, /Session expired\. Reopen the panel with `muster ui`\./, "401 must report session expired");
  setResponder();
}

async function testDashboardShowsOnboardingAndPendingMachines() {
  setResponder((call) => {
    if (call.path.startsWith("status")) {
      return { ok: true, diagnostics: [], result: { machines: [], sync: null } };
    }
    return { ok: true, diagnostics: [], result: {} };
  });
  await sandbox.show("dashboard");
  await flush();
  const text = (node) => (typeof node === "string" ? node : [node.textContent || "", ...(node.children || []).map(text)].join(" "));
  const emptyDash = text(view);
  assert.match(emptyDash, /muster init --only-detected --import/, "Empty dashboard explains the guided init command");
  assert.match(emptyDash, /muster join <url>/, "Empty dashboard explains joining an existing fleet");
  assert.doesNotMatch(emptyDash, /muster enroll/, "Empty dashboard does not split joining into a second command");

  setResponder((call) => {
    if (call.path.startsWith("status")) {
      return {
        ok: true,
        diagnostics: [],
        result: {
          machines: [
            { name: "alpha", platform: "linux-x86_64", version: "0.1.0", status: "current", is_current: true },
          ],
          pending: {
            machines: [
              { name: "beta-laptop", member: "bob", role: "member", approvals: ["alice"], approvals_required: 2 },
            ],
            members: [],
          },
          sync: { ts: "2026-11-07T00:00:00Z", result: "ok" },
        },
      };
    }
    return { ok: true, diagnostics: [], result: {} };
  });
  await sandbox.show("dashboard");
  await flush();
  const pendingDash = text(view);
  assert.match(pendingDash, /Pending approvals/, "Dashboard renders pending approvals card");
  assert.match(pendingDash, /beta-laptop/, "Dashboard lists pending machine enrollment request");
  assert.match(pendingDash, /1\/2 approvals/, "Dashboard shows approval progress for pending machine");
  assert.ok(liveButton("Review machines"), "Dashboard includes Review machines action button");
  setResponder();
}

async function testDoctorDistinguishesWarningsFromErrorsAndShowsFixConsequences() {
  setResponder((call) => {
    if (call.path === "doctor") {
      if (call.body && call.body.fix) {
        return {
          ok: true,
          diagnostics: [
            {
              severity: "info",
              code: "fixes_applied",
              message: "applied 1 automatic repair(s): chmod 0600 on /tmp/identity.txt (restricts file access to the current OS user (mode 0600))",
            },
          ],
          result: {
            healthy: true,
            status: "ok",
            checks: [{ name: "permissions", status: "ok" }],
            fixes: [
              {
                code: "loose_permissions",
                action: "chmod 0600 /tmp/identity.txt",
                consequence: "restricts file access to the current OS user (mode 0600)",
                applied: true,
              },
            ],
          },
        };
      }
      return {
        ok: true,
        diagnostics: [
          {
            severity: "warning",
            code: "skill_modified",
            message: "subscribed skill 'demo' has local edits",
            suggestion: "run `muster skill rm demo --detach` to keep local edits",
          },
        ],
        result: {
          healthy: true,
          status: "warning",
          checks: [
            { name: "permissions", status: "ok" },
            { name: "skills", status: "warning" },
          ],
          fixes: [
            {
              code: "loose_permissions",
              action: "chmod 0600 /tmp/identity.txt",
              consequence: "restricts file access to the current OS user (mode 0600)",
              applied: false,
            },
          ],
        },
      };
    }
    return { ok: true, diagnostics: [], result: {} };
  });
  await sandbox.show("doctor");
  await flush();
  const text = (node) => (typeof node === "string" ? node : [node.textContent || "", ...(node.children || []).map(text)].join(" "));
  const rendered = text(view);
  assert.match(rendered, /Healthy with 1 warning\./, "Doctor distinguishes warning status from clean pass");
  assert.doesNotMatch(rendered, /^Healthy\.$/, "Doctor with warnings must not say bare Healthy.");
  assert.match(rendered, /run `muster skill rm demo --detach`/, "Doctor renders diagnostic suggestion");
  assert.match(rendered, /restricts file access to the current OS user/, "Doctor renders repair consequence");
  assert.ok(liveButton("Apply safe fixes"), "Doctor renders Apply safe fixes button");
  setResponder();
}

async function testModifiedSkillShowsResolutionAndHistoryLabelsUnverifiedGitCommits() {
  setResponder((call) => {
    if (call.path === "skills") {
      return {
        ok: true,
        diagnostics: [],
        result: {
          skills: [
            { name: "demo", origin: "upstream", status: "modified", modified: true, enabled: true },
          ],
          unmanaged: [],
        },
      };
    }
    return { ok: true, diagnostics: [], result: {} };
  });
  await sandbox.show("skills");
  await flush();
  const text = (node) => (typeof node === "string" ? node : [node.textContent || "", ...(node.children || []).map(text)].join(" "));
  const skillsRendered = text(view);
  assert.match(skillsRendered, /muster skill rm <name> --detach/, "Modified skill explains --detach to keep local edits");
  assert.match(skillsRendered, /muster sync/, "Modified skill explains running muster sync after customize");
  assert.ok(liveButton("Keep as own"), "Modified skill provides Keep as own button");

  setResponder((call) => {
    if (call.path === "history?limit=50") {
      return {
        ok: true,
        diagnostics: [],
        result: {
          generations: [],
          commits: [
            {
              commit: "1234567890abcdef1234567890abcdef12345678",
              short_commit: "1234567",
              committed_at: "2026-11-07T00:00:00Z",
              git_author_name: "Alice",
              git_author_email: "alice@example.com",
              subject: "feat(team): invite bob",
              muster_actor: "alice (machine alpha)",
              verified: false,
            },
          ],
        },
      };
    }
    return { ok: true, diagnostics: [], result: {} };
  });
  await sandbox.show("history");
  await flush();
  const historyRendered = text(view);
  assert.match(historyRendered, /Config repository commits \(unverified Git metadata\)/, "History renders Git commit audit card");
  assert.match(historyRendered, /unverified Git metadata/, "History explicitly marks Git commits as unverified");
  assert.match(historyRendered, /muster trust show/, "History points to muster trust show for verified state");
  assert.match(historyRendered, /alice \(machine alpha\)/, "History displays Muster-Actor trailer");
  setResponder();
}

async function testSkillSaveKeepsLaterEditsAndIgnoresOldSessions() {
  const original = "Original skill\n";
  const submitted = "Saved skill\n";
  const laterEdit = submitted + "Unsaved line\n";
  let stored = original;
  let finishSave;
  let finishFileLoad;
  let discard = false;
  const discardPrompts = [];
  const confirm = sandbox.confirm;
  sandbox.confirm = (message) => {
    if (!message.startsWith("Discard ")) return true;
    discardPrompts.push(message);
    return discard;
  };
  const reply = (result) => ({ ok: true, diagnostics: [], result });
  setResponder(async ({ path, method, body }) => {
    if (path === "skills") return reply({ skills: [{ name: "demo", origin: "local", status: "local" }] });
    if (path === "skills/files?name=demo") return reply({ files: [{ path: "SKILL.md" }, { path: "notes.md" }] });
    if (path === "skills/file?name=demo&path=SKILL.md") return reply({ content: stored });
    if (path === "skills/file?name=demo&path=notes.md") {
      await new Promise((resolve) => { finishFileLoad = resolve; });
      return reply({ content: "Notes\n" });
    }
    if (path === "skills/file" && method === "POST") {
      const saved = await new Promise((resolve) => { finishSave = resolve; });
      if (!saved) return { ok: false, error: "Previous save failed", diagnostics: [] };
      stored = body.content;
      return reply({ saved: true });
    }
    return reply({});
  });
  try {
    await sandbox.show("skills");
    liveButton("Edit").fire("click");
    await flush();
    assert.equal(skillText.value, original);

    skillText.value = submitted;
    skillForm.fire("submit", { preventDefault() {} });
    await flush();
    assert.equal(skillSave.disabled, true);
    assert.deepEqual(lastCall().body, { name: "demo", path: "SKILL.md", content: submitted, confirm: true });
    skillText.value = laterEdit;
    finishSave(true);
    await flush();
    assert.equal(skillText.value, laterEdit);
    assert.equal(stored, submitted);

    skillClose.fire("click");
    await flush();
    assert.equal(skillDialog.open, true, "declining to discard keeps the editor open");
    let canceled = false;
    skillDialog.fire("cancel", { preventDefault() { canceled = true; } });
    await flush();
    assert.equal(canceled, true, "Escape also asks before discarding the later edit");
    assert.deepEqual(discardPrompts, Array(2).fill("Discard unsaved changes to SKILL.md?"));

    skillText.value = submitted;
    skillClose.fire("click");
    assert.equal(skillDialog.open, false, "the submitted text is the new clean baseline");
    assert.equal(discardPrompts.length, 2);
    await flush();
    liveButton("Edit").fire("click");
    await flush();

    skillText.value = laterEdit;
    skillForm.fire("submit", { preventDefault() {} });
    await flush();
    discard = true;
    skillFile.value = "notes.md";
    skillFile.fire("change");
    await flush();
    finishSave(false);
    await flush();
    assert.equal(skillError.textContent, "", "the old save cannot update an editor loading another file");
    finishFileLoad();
    await flush();
    assert.equal(skillText.value, "Notes\n");

    skillFile.value = "SKILL.md";
    skillFile.fire("change");
    await flush();
    skillText.value = laterEdit;
    skillForm.fire("submit", { preventDefault() {} });
    await flush();
    skillClose.fire("click");
    await flush();
    assert.equal(skillDialog.open, false);
    await flush();
    liveButton("Edit").fire("click");
    await flush();
    assert.equal(skillText.value, submitted);
    finishSave(false);
    await flush();
    assert.equal(skillError.textContent, "", "reopening the same document starts a new session");
    assert.equal(skillText.value, submitted);
  } finally {
    sandbox.confirm = confirm;
    setResponder();
  }
}

function renderText(node) {
  if (typeof node === "string") return node;
  if (!node) return "";
  return [node.textContent || "", ...(node.children || []).map(renderText)].join(" ");
}

async function testUninitializedDashboardShowsWelcomeAndCheckAgain() {
  let initialized = false;
  setResponder((call) => {
    if (call.path === "onboarding") {
      return {
        ok: true,
        diagnostics: [],
        result: initialized
          ? {
              initialized: true,
              config_path: "/tmp/fresh/.config/muster",
              has_remote: false,
              remote_url: null,
              signer_fingerprint: "SHA256:0000",
              machine_count: 1,
              team_mode: false,
              has_synced: false,
              schedule_enabled: false,
              unmanaged_skills_count: 0,
              has_agent_config: false,
            }
          : {
              initialized: false,
              config_path: "/tmp/fresh/.config/muster",
              has_remote: false,
              remote_url: null,
              signer_fingerprint: null,
              machine_count: 0,
              team_mode: false,
              has_synced: false,
              schedule_enabled: false,
              unmanaged_skills_count: 0,
              has_agent_config: false,
            },
      };
    }
    if (call.path.startsWith("status")) {
      return {
        ok: true,
        diagnostics: [],
        result: {
          machines: [{ name: "laptop", platform: "linux-x86_64", version: "0.1.0", status: "current", is_current: true }],
          sync: null,
        },
      };
    }
    if (call.path === "schedule") {
      return { ok: true, diagnostics: [], result: { enabled: false } };
    }
    if (call.path === "agents") {
      return { ok: true, diagnostics: [], result: { agents: [] } };
    }
    return { ok: true, diagnostics: [], result: {} };
  });

  const mark = baseline();
  await sandbox.show("dashboard");
  await flush();

  // Must not hit fleet endpoints that return HTTP 500 when uninitialized.
  assert.equal(callSince(mark, "status?quick=true"), undefined, "uninitialized dashboard must not call /api/status");
  assert.equal(callSince(mark, "machines"), undefined, "uninitialized dashboard must not call /api/machines");
  assert.equal(callSince(mark, "skills"), undefined, "uninitialized dashboard must not call /api/skills");
  assert.equal(callSince(mark, "effective"), undefined, "uninitialized dashboard must not call /api/effective");

  const welcomeText = renderText(view);
  assert.match(welcomeText, /Welcome to Muster/, "renders Welcome to Muster heading");
  assert.match(welcomeText, /muster init --only-detected --import/, "includes the guided init command");
  assert.match(welcomeText, /muster join <git-url>/, "includes the one-command fleet join flow");
  assert.doesNotMatch(welcomeText, /muster sync --remote <git-url> --pull/, "does not lead with the older two-command join flow");
  assert.doesNotMatch(welcomeText, /muster enroll/, "does not lead with a separate enrollment command");
  assert.doesNotMatch(welcomeText, /Diagnostics/, "must not show a failed Diagnostics table");
  assert.ok(liveButton("Check again"), "includes Check again button");
  assert.equal(need("cli").textContent, "muster init --only-detected --import", "footer CLI shows the guided init command");

  // Navigating to a fleet-requiring tab while uninitialized shows a friendly setup notice.
  const tabMark = baseline();
  await sandbox.show("machines");
  await flush();
  assert.equal(callSince(tabMark, "machines"), undefined, "uninitialized Machines tab must not call /api/machines");
  const setupText = renderText(view);
  assert.match(setupText, /Initialize Muster before opening/, "uninitialized tab shows friendly setup notice");
  assert.match(setupText, /muster init --only-detected --import/, "uninitialized tab keeps the guided init command");
  assert.match(setupText, /muster join <git-url>/, "uninitialized tab names the one-command join flow");

  // Once initialized, clicking Check again on Dashboard transitions to the live Dashboard.
  await sandbox.show("dashboard");
  await flush();
  initialized = true;
  const retryMark = baseline();
  liveButton("Check again").fire("click");
  await flush();
  assert.ok(callSince(retryMark, "status?quick=true"), "Check again reloads live status after init");
  assert.match(renderText(view), /laptop/, "transitions to live Dashboard with enrolled machine");
  assert.match(renderText(view), /Get started/, "shows setup checklist right after init");
  setResponder();
}

async function testSoloDashboardChecklistUpdatesDismissesAndHidesWhenComplete() {
  sandbox.localStorage.removeItem("muster-onboarding-dismissed");
  let obState = {
    initialized: true,
    config_path: "/tmp/solo/.config/muster",
    has_remote: false,
    remote_url: null,
    signer_fingerprint: "SHA256:abcdef123456",
    machine_count: 1,
    team_mode: false,
    has_synced: false,
    schedule_enabled: false,
    unmanaged_skills_count: 2,
    has_agent_config: false,
  };
  setResponder((call) => {
    if (call.path === "onboarding") return { ok: true, diagnostics: [], result: obState };
    if (call.path.startsWith("status")) {
      return {
        ok: true,
        diagnostics: [],
        result: {
          machines: [{ name: "solo-box", platform: "linux-x86_64", version: "0.1.0", status: "current", is_current: true }],
          sync: null,
        },
      };
    }
    if (call.path === "schedule") return { ok: true, diagnostics: [], result: { enabled: obState.schedule_enabled } };
    if (call.path === "agents") return { ok: true, diagnostics: [], result: { agents: [] } };
    return { ok: true, diagnostics: [], result: {} };
  });

  await sandbox.show("dashboard");
  await flush();
  const initial = renderText(view);
  assert.match(initial, /Get started/, "renders Get started checklist");
  assert.match(initial, /0 of 4 complete/, "shows 0 of 4 complete initially");
  assert.match(initial, /2 unmanaged skills found on disk/, "shows unmanaged skill count");
  assert.match(initial, /muster sync --remote <your-git-repo-url>/, "shows remote setup command");

  // Remote configured without a successful sync must NOT check off step 2.
  obState = {
    ...obState,
    has_agent_config: true,
    unmanaged_skills_count: 0,
    has_remote: true,
    has_synced: false,
    remote_url: "git@github.com:solo/fleet.git",
  };
  await sandbox.show("dashboard");
  await flush();
  const unsyncedRemote = renderText(view);
  assert.match(unsyncedRemote, /1 of 4 complete/, "unsynced remote does not check off Git remote step");
  assert.match(unsyncedRemote, /no successful sync has completed yet/, "unsynced remote keeps first-sync guidance");

  // Once synced, step 2 checks off and real join command includes admin-side pull hint.
  obState = { ...obState, has_synced: true };
  await sandbox.show("dashboard");
  await flush();
  const partial = renderText(view);
  assert.match(partial, /2 of 4 complete/, "checks off completed steps after successful sync");
  assert.match(partial, /muster join git@github\.com:solo\/fleet\.git --expect-signer SHA256:abcdef123456/, "shows real join command with signer fingerprint");
  assert.match(partial, /muster sync --pull/, "mentions admin-side pull before approving");

  // Team mode hides the solo checklist even with 1 machine.
  obState = { ...obState, team_mode: true };
  await sandbox.show("dashboard");
  await flush();
  assert.doesNotMatch(renderText(view), /Get started/, "solo checklist must not appear in team mode");
  obState = { ...obState, team_mode: false };
  await sandbox.show("dashboard");
  await flush();

  // Dismiss persists in localStorage and hides checklist.
  liveButton("Dismiss").fire("click");
  await flush();
  assert.equal(sandbox.localStorage.getItem("muster-onboarding-dismissed"), "1");
  await sandbox.show("dashboard");
  await flush();
  assert.doesNotMatch(renderText(view), /Get started/, "dismissed checklist stays hidden");

  // When all 4 core steps are complete, checklist auto-hides even without dismiss.
  sandbox.localStorage.removeItem("muster-onboarding-dismissed");
  obState = {
    ...obState,
    machine_count: 2,
    schedule_enabled: true,
    has_synced: true,
  };
  await sandbox.show("dashboard");
  await flush();
  assert.doesNotMatch(renderText(view), /Get started/, "auto-hides checklist when all core steps are complete");
  setResponder();
}

async function testMachinesAddDialogShowsRemoteGuidanceAndPrefillsJoinCommands() {
  let obState = {
    initialized: true,
    has_remote: false,
    remote_url: null,
    signer_fingerprint: "SHA256:deadbeef",
    machine_count: 1,
    team_mode: false,
  };
  setResponder((call) => {
    if (call.path === "onboarding") return { ok: true, diagnostics: [], result: obState };
    if (call.path === "machines") {
      return {
        ok: true,
        diagnostics: [],
        result: {
          machines: [{ name: "box-1", platform: "linux-x86_64", version: "0.1.0", status: "current", is_current: true }],
          pending: [],
        },
      };
    }
    return { ok: true, diagnostics: [], result: {} };
  });

  await sandbox.show("machines");
  await flush();
  assert.match(renderText(view), /muster join <url>/, "machines view keeps the one-command join flow in its empty state");
  assert.ok(liveButton("Add a machine"), "Machines view has Add a machine button");
  liveButton("Add a machine").fire("click");
  await flush();
  assert.equal(machineAddDialog.open, true, "Add a machine opens modal dialog");
  const noRemoteText = renderText(machineAddBody);
  assert.match(noRemoteText, /Connect a Git remote first/, "explains remote is required first");
  assert.match(noRemoteText, /muster sync --remote <your-git-repo-url>/, "gives copyable remote command");
  machineAddClose.fire("click");
  assert.equal(machineAddDialog.open, false, "Close button closes dialog");

  // Reopening Add a machine WITHOUT reloading the Machines tab refreshes onboarding state.
  obState = {
    initialized: true,
    has_remote: true,
    remote_url: "https://github.com/org/muster-fleet.git",
    signer_fingerprint: "SHA256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    machine_count: 1,
    team_mode: false,
  };
  liveButton("Add a machine").fire("click");
  await flush();
  assert.equal(machineAddDialog.open, true);
  const withRemoteText = renderText(machineAddBody);
  assert.match(
    withRemoteText,
    /muster join https:\/\/github\.com\/org\/muster-fleet\.git --expect-signer SHA256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/,
    "reopening dialog prefills a single join command with the fresh remote URL and signer fingerprint"
  );
  assert.doesNotMatch(withRemoteText, /muster enroll/, "single join command publishes the enrollment request");
  assert.match(withRemoteText, /muster sync --pull/, "explains the admin-side fetch before approval");
  assert.match(withRemoteText, /muster machine add <ssh-host>/, "includes SSH one-liner option");
  machineAddClose.fire("click");
  setResponder();
}

async function testTeamSoloModeCalloutAndActionableEmptyStates() {
  setResponder((call) => {
    if (call.path === "onboarding") return { ok: true, diagnostics: [], result: { initialized: true, team_mode: false } };
    if (call.path === "members") return { ok: true, diagnostics: [], result: { members: [] } };
    if (call.path === "groups") return { ok: true, diagnostics: [], result: { groups: [] } };
    if (call.path === "secrets" || call.path === "secret/requests" || call.path === "secret/leases" || call.path === "proposals") {
      return { ok: true, diagnostics: [], result: [] };
    }
    if (call.path === "profiles") return { ok: true, diagnostics: [], result: { profiles: [] } };
    if (call.path === "mcp-servers") return { ok: true, diagnostics: [], result: { servers: [] } };
    if (call.path === "plan?unchanged=0") return { ok: true, diagnostics: [], result: { agents: [] } };
    if (call.path === "effective") return { ok: true, diagnostics: [], result: { layers: [], totals: {}, extra_on_disk: {} } };
    if (call.path === "providers") return { ok: true, diagnostics: [], result: { providers: [], subscriptions: [] } };
    return { ok: true, diagnostics: [], result: {} };
  });

  await sandbox.show("team");
  await flush();
  const teamText = renderText(view);
  assert.match(teamText, /You are currently in solo mode \(implicit owner\)\. Inviting your first member activates team mode\./);
  assert.ok(liveButton("Invite first member"));
  assert.ok(liveButton("Create first group"));

  await sandbox.show("secrets");
  await flush();
  assert.match(renderText(view), /Store API keys and tokens encrypted with age/);

  await sandbox.show("profiles");
  await flush();
  const profilesText = renderText(view);
  assert.match(profilesText, /Profiles override agent models/);
  assert.match(profilesText, /Declare shared stdio or remote MCP servers/);

  await sandbox.show("effective");
  await flush();
  assert.match(renderText(view), /No agent configuration yet/);

  await sandbox.show("providers");
  await flush();
  assert.match(renderText(view), /No custom providers configured/);

  await sandbox.show("proposals");
  await flush();
  assert.match(renderText(view), /Proposals stage file changes for review/);
  setResponder();
}

async function testAllFiveFormerlyNativeConfirmAndPromptFlowsUseAccessibleDialogs() {
  // Attach a fake document.body so askConfirm and askPrompt mount real <dialog> modals,
  // and poison window.confirm / window.prompt so any native call fails the test immediately.
  const body = new FakeElement("body");
  sandbox.document.body = body;
  const origConfirm = sandbox.confirm;
  const origPrompt = sandbox.prompt;
  sandbox.confirm = () => { throw new Error("native window.confirm must not be called"); };
  sandbox.prompt = () => { throw new Error("native window.prompt must not be called"); };

  const activeDialog = () => body.children.filter((n) => n.tagName === "DIALOG").at(-1);
  const findIn = (node, id) => {
    if (!(node instanceof FakeElement)) return null;
    if (node.id === id) return node;
    for (const k of node.children) {
      const f = findIn(k, id);
      if (f) return f;
    }
    return null;
  };
  const findTag = (node, tag) => {
    if (!(node instanceof FakeElement)) return null;
    if (node.tagName === tag) return node;
    for (const k of node.children) {
      const f = findTag(k, tag);
      if (f) return f;
    }
    return null;
  };

  setResponder((call) => {
    if (call.path === "onboarding") return { ok: true, diagnostics: [], result: { initialized: true, team_mode: true } };
    if (call.path === "members") {
      return { ok: true, diagnostics: [], result: { members: [{ name: "alice", role: "member", status: "active", groups: [], profile: "dev" }] } };
    }
    if (call.path === "groups") return { ok: true, diagnostics: [], result: { groups: [] } };
    if (call.path === "skills") return { ok: true, diagnostics: [], result: { skills: [{ name: "review", origin: "local", status: "local", enabled: true, customized: false }] } };
    if (call.path === "skills/files?name=review") return { ok: true, diagnostics: [], result: { files: [{ path: "SKILL.md" }] } };
    if (call.path === "skills/file?name=review&path=SKILL.md") return { ok: true, diagnostics: [], result: { content: "base\n" } };
    return { ok: true, diagnostics: [], result: {} };
  });

  try {
    // Flow 1: Team -> Set profile (formerly window.prompt + act confirm)
    await sandbox.show("team");
    await flush();
    const mark1 = baseline();
    liveButton("Set profile").fire("click");
    await flush();
    let dlg = activeDialog();
    assert.ok(dlg && dlg.open, "Set profile opens accessible prompt <dialog>");
    const profileInput = findIn(dlg, "prompt-input");
    assert.equal(profileInput.value, "dev", "prefills existing profile");
    profileInput.value = "ops";
    findTag(dlg, "FORM").fire("submit", { preventDefault() {} });
    await flush();
    dlg = activeDialog();
    assert.ok(dlg && dlg.open, "Set profile opens accessible confirm <dialog>");
    findIn(dlg, "confirm-ok").fire("click");
    await flush();
    assert.deepEqual(callSince(mark1, "member/profile").body, { confirm: true, name: "alice", profile: "ops" });
    assert.equal(body.children.length, 0, "dialogs clean up from document.body");

    // Flow 2: Team -> Invite member (formerly window.confirm)
    // Simulate realistic browser focus: disabled buttons cannot receive focus,
    // and removing a dialog containing activeElement resets focus to body.
    const origFocus = FakeElement.prototype.focus;
    const origRemove = FakeElement.prototype.remove;
    const containsNode = (root, target) => root === target || (root.children || []).some((c) => c instanceof FakeElement && containsNode(c, target));
    FakeElement.prototype.focus = function focus() {
      if (!this.disabled) sandbox.document.activeElement = this;
    };
    FakeElement.prototype.remove = function remove() {
      if (sandbox.document.activeElement && containsNode(this, sandbox.document.activeElement)) {
        sandbox.document.activeElement = body;
      }
      origRemove.call(this);
    };
    try {
      const inputs = [];
      const selects = [];
      const collectControls = (n) => {
        if (!(n instanceof FakeElement)) return;
        if (n.tagName === "INPUT") inputs.push(n);
        if (n.tagName === "SELECT") selects.push(n);
        for (const k of n.children) collectControls(k);
      };
      collectControls(view);
      inputs[0].value = "bob";
      selects[0].value = "member";
      const inviteBtn = liveButton("Invite member");
      inviteBtn.focus();
      assert.equal(sandbox.document.activeElement, inviteBtn);

      // Canceling Invite member must restore keyboard focus to the button, not body.
      const cancelMark = baseline();
      inviteBtn.fire("click");
      await flush();
      dlg = activeDialog();
      assert.ok(dlg && dlg.open, "Invite member opens accessible confirm <dialog>");
      findIn(dlg, "confirm-cancel").fire("click");
      await flush();
      assert.equal(callSince(cancelMark, "member/add"), undefined, "canceled invite does not post");
      assert.equal(sandbox.document.activeElement, inviteBtn, "canceling Invite member restores focus to opener");

      // Confirming Invite member posts member/add.
      const mark2 = baseline();
      inviteBtn.fire("click");
      await flush();
      dlg = activeDialog();
      assert.ok(dlg && dlg.open, "Invite member opens accessible confirm <dialog>");
      findIn(dlg, "confirm-ok").fire("click");
      await flush();
      assert.deepEqual(callSince(mark2, "member/add").body, { confirm: true, name: "bob", role: "member" });
      assert.equal(body.children.length, 0);
    } finally {
      FakeElement.prototype.focus = origFocus;
      FakeElement.prototype.remove = origRemove;
    }

    // Flow 3: Skills -> Customize (formerly window.prompt + act confirm)
    await sandbox.show("skills");
    await flush();
    const mark3 = baseline();
    liveButton("Customize").fire("click");
    await flush();
    dlg = activeDialog();
    assert.ok(dlg && dlg.open, "Customize opens accessible prompt <dialog>");
    const mdInput = findIn(dlg, "prompt-input");
    assert.equal(mdInput.tagName, "TEXTAREA", "Customize prompt uses a multiline textarea");
    mdInput.value = "## Extra rule\nKeep diffs small.";
    findTag(dlg, "FORM").fire("submit", { preventDefault() {} });
    await flush();
    dlg = activeDialog();
    assert.ok(dlg && dlg.open, "Customize opens accessible confirm <dialog>");
    findIn(dlg, "confirm-ok").fire("click");
    await flush();
    assert.deepEqual(callSince(mark3, "skills/customize").body, { confirm: true, name: "review", append: "## Extra rule\nKeep diffs small." });
    assert.equal(body.children.length, 0);

    // Flow 4: Skill editor -> Save file (formerly window.confirm)
    liveButton("Edit").fire("click");
    await flush();
    skillText.value = "updated\n";
    const mark4 = baseline();
    skillForm.fire("submit", { preventDefault() {} });
    await flush();
    dlg = activeDialog();
    assert.ok(dlg && dlg.open, "Skill save opens accessible confirm <dialog>");
    findIn(dlg, "confirm-ok").fire("click");
    await flush();
    assert.deepEqual(callSince(mark4, "skills/file").body, { name: "review", path: "SKILL.md", content: "updated\n", confirm: true });
    assert.equal(body.children.length, 0);

    // Flow 5: Skill editor -> Discard unsaved changes (formerly window.confirm)
    skillText.value = "unsaved\n";
    skillClose.fire("click");
    await flush();
    dlg = activeDialog();
    assert.ok(dlg && dlg.open, "Discard prompt opens accessible confirm <dialog>");
    findIn(dlg, "confirm-cancel").fire("click");
    await flush();
    assert.equal(skillDialog.open, true, "canceling discard keeps skill editor open");
    skillClose.fire("click");
    await flush();
    dlg = activeDialog();
    findIn(dlg, "confirm-ok").fire("click");
    await flush();
    assert.equal(skillDialog.open, false, "confirming discard closes skill editor");
    assert.equal(body.children.length, 0);
  } finally {
    delete sandbox.document.body;
    sandbox.confirm = origConfirm;
    sandbox.prompt = origPrompt;
    setResponder();
  }
}

const tests = {
  testSkillsViewRendersUnmanagedSectionAndEscapesNames,
  testEffectiveViewShowsStatesAndEscapesNames,
  testDashboardSyncOperationsRedesign,
  testFleetTableColumnWidthsDeclaredOnce,
  testSkillToggleControls,
  testMcpToggleShowsOnlyValidAction,
  testCliFooterNotOverwrittenByBackgroundFetch,
  testLeavingAViewGivesUpItsRequestsOnly,
  testUsageShowsUnusedItemsAsText,
  testUsageShowsCoverageActiveAndUnusedItems,
  testUsageWithoutSessionsExplainsNoCoverage,
  testSecretApprovalsRequireConfirmationAndRefresh,
  testProvidersViewListsReferencesAndAddsAndRemoves,
  testSecretPolicyDialogThreeStatesAndExactChange,
  testDashboardAgentsSummaryIsHonest,
  testDashboardIsDrawnBeforeTheFullStatus,
  testHistoryShowsEventActor,
  testHistoryDrawsOnePageAndShowsOlderOnRequest,
  testProfileSaveIsGatedOnPreview,
  testPlanPreviewDrawsChangesAndCountsTheRest,
  testPlanPreviewShowsAndAppliesOnePlan,
  testMcpFormUsesJsonArrayValues,
  testFindContextDrawsTheFirstMatchesAndShowsMoreOnRequest,
  testFindContextIgnoresAnswersThatComeTooLate,
  testMcpPreviewIgnoresStaleResponse,
  testMcpEditClearsPreviewAndGuardsSave,
  testApiDistinguishes401From403AndPreservesSession,
  testDashboardShowsOnboardingAndPendingMachines,
  testDoctorDistinguishesWarningsFromErrorsAndShowsFixConsequences,
  testModifiedSkillShowsResolutionAndHistoryLabelsUnverifiedGitCommits,
  testSkillSaveKeepsLaterEditsAndIgnoresOldSessions,
  testUninitializedDashboardShowsWelcomeAndCheckAgain,
  testSoloDashboardChecklistUpdatesDismissesAndHidesWhenComplete,
  testMachinesAddDialogShowsRemoteGuidanceAndPrefillsJoinCommands,
  testTeamSoloModeCalloutAndActionableEmptyStates,
  testAllFiveFormerlyNativeConfirmAndPromptFlowsUseAccessibleDialogs,
};

let failed = 0;
for (const [name, run] of Object.entries(tests)) {
  try {
    await run();
    console.log(`ok ${name}`);
  } catch (err) {
    failed += 1;
    console.error(`FAIL ${name}: ${err.message}`);
  }
}
if (failed) {
  console.error(`${failed} test(s) failed`);
  process.exitCode = 1;
}
