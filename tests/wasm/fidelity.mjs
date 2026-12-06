// Proves the WebAssembly build behaves like the native CLI:
//   a. the same config repo renders byte-identical files for every adapter
//      (native `muster agents apply` vs the wasm build), and matches the
//      insta snapshots in tests/snapshots where they cover it;
//   b. a secret the wasm build encrypts decrypts with the native CLI, and a
//      secret the native CLI encrypts decrypts in the wasm build;
//   c. the revocation states the demo scenario goes through are a trace of
//      formal/team_revocation.tla, checked by TLC.
// Usage: node tests/wasm/fidelity.mjs --pkg <wasm-pack out dir> --muster <native binary>
//          [--tla-jar <tla2tools.jar> --java <java>]   (omit both to skip c)
// Run everything with tests/wasm/run.sh.
import { execFileSync } from 'node:child_process';
import { cpSync, existsSync, mkdtempSync, symlinkSync, mkdirSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, relative } from 'node:path';
import { fileURLToPath } from 'node:url';
import { runScenario, SECRET, SECRET_VALUE } from './scenario.mjs';

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..', '..');
const args = Object.fromEntries(process.argv.slice(2).reduce((acc, a, i, all) => (a.startsWith('--') ? [...acc, [a.slice(2), all[i + 1]]] : acc), []));
if (!args.pkg || !args.muster) {
  console.error('usage: fidelity.mjs --pkg <dir> --muster <binary> [--tla-jar <jar> --java <java>]');
  process.exit(2);
}
const wasm = await import(join(args.pkg, 'muster_wasm.js'));
wasm.initSync({ module: readFileSync(join(args.pkg, 'muster_wasm_bg.wasm')) });

const scratch = mkdtempSync(join(tmpdir(), 'muster-wasm-fidelity-'));
let failures = 0;
const check = (ok, label, detail = '') => {
  console.log(`${ok ? 'ok  ' : 'FAIL'} ${label}${detail ? ` (${detail})` : ''}`);
  if (!ok) failures++;
};

function filesUnder(dir, skip = () => false) {
  const out = {};
  const walk = (d) => {
    for (const name of readdirSync(d)) {
      const path = join(d, name);
      const rel = relative(dir, path);
      if (skip(rel)) continue;
      if (statSync(path).isDirectory()) walk(path);
      else out[rel] = readFileSync(path, 'utf8');
    }
  };
  walk(dir);
  return out;
}

function writeTree(dir, files) {
  for (const [rel, content] of Object.entries(files)) {
    mkdirSync(dirname(join(dir, rel)), { recursive: true });
    writeFileSync(join(dir, rel), content);
  }
}

// A native machine: fresh HOME, XDG dirs inside it, and nothing on PATH but
// git (so no agent CLI is detected and the output does not depend on the host).
// Pick the git binary itself: a wrapper script on PATH would need a shell.
const gitPath = (process.env.PATH ?? '')
  .split(':')
  .map((dir) => join(dir, 'git'))
  .find((p) => existsSync(p) && readFileSync(p).subarray(0, 2).toString() !== '#!');
if (!gitPath) throw new Error('fidelity.mjs needs a git binary on PATH');
function nativeMachine(name) {
  const home = join(scratch, name);
  const empty = join(scratch, 'git-only-path');
  mkdirSync(join(home, '.config'), { recursive: true });
  if (!existsSync(empty)) {
    mkdirSync(empty, { recursive: true });
    symlinkSync(gitPath, join(empty, 'git'));
  }
  const env = {
    HOME: home,
    XDG_CONFIG_HOME: join(home, '.config'),
    XDG_STATE_HOME: join(home, '.local/state'),
    XDG_DATA_HOME: join(home, '.local/share'),
    XDG_CACHE_HOME: join(home, '.cache'),
    PATH: empty,
    MUSTER_ADAPTER_DEFINITIONS_UPDATE: 'off',
  };
  const run = (argv, input) => {
    let stdout;
    try {
      stdout = execFileSync(args.muster, [...argv, '--yes', '--format', 'json'], { env, input, stdio: ['pipe', 'pipe', 'pipe'] });
    } catch (e) {
      stdout = e.stdout;
    }
    return JSON.parse(stdout.toString());
  };
  return { home, run };
}

// ---------------------------------------------------------------- a. adapters
console.log('a. adapter output: native CLI vs WebAssembly');
const snapshotsUsed = {
  snapshots: {
    claude_settings_json: '.claude/settings.json',
    claude_user_json: '.claude.json',
    claude_claude_md: '.claude/CLAUDE.md',
    claude_agents_md: '.claude/AGENTS.md',
    codex_config_toml: '.codex/config.toml',
    codex_agents_md: '.codex/AGENTS.md',
    opencode_opencode_json: '.config/opencode/opencode.json',
    opencode_agents_md: '.config/opencode/AGENTS.md',
    antigravity_mcp_config_json: '.gemini/config/mcp_config.json',
    antigravity_agents_md: '.gemini/AGENTS.md',
  },
  overlay: { claude_overlay: '.claude/AGENTS.md', codex_without_claude_overlay: '.codex/AGENTS.md' },
};
const fixturesDir = join(ROOT, 'tests/wasm/fixtures');
for (const fixture of readdirSync(fixturesDir).sort()) {
  const config = filesUnder(join(fixturesDir, fixture));
  const native = nativeMachine(`adapters-${fixture}`);
  writeTree(join(native.home, '.config/muster'), config);
  const nativeEnvelope = native.run(['agents', 'apply']);
  const nativeFiles = filesUnder(native.home, (rel) => rel === '.config/muster' || rel === '.local/state');
  const rendered = wasm.renderConfig(config);
  check(nativeEnvelope.ok && rendered.envelope.ok, `${fixture}: both builds apply`, `native ok=${nativeEnvelope.ok}, wasm ok=${rendered.envelope.ok}`);
  const paths = [...new Set([...Object.keys(nativeFiles), ...Object.keys(rendered.files)])].sort();
  const differing = paths.filter((p) => nativeFiles[p] !== rendered.files[p]);
  const bytes = paths.reduce((n, p) => n + Buffer.byteLength(nativeFiles[p] ?? ''), 0);
  check(differing.length === 0, `${fixture}: ${paths.length} files byte-identical`, differing.length ? `differ: ${differing.join(', ')}` : `${bytes} bytes`);
  const diag = (e) => e.diagnostics.map((d) => `${d.severity}:${d.code}`).sort().join(',');
  check(diag(nativeEnvelope) === diag(rendered.envelope), `${fixture}: same diagnostics`, diag(rendered.envelope) || 'none');
  for (const [name, rel] of Object.entries(snapshotsUsed[fixture] ?? {})) {
    const snap = readFileSync(join(ROOT, 'tests/snapshots', `integration__test_adapters__${name}.snap`), 'utf8');
    const body = snap.replace(/^---\n[\s\S]*?\n---\n/, '');
    // insta stores the value without its trailing newline.
    check(body.trimEnd() === (rendered.files[rel] ?? '').trimEnd(), `${fixture}: wasm ${rel} matches snapshot ${name}`);
  }
}

// ----------------------------------------------------------------- b. secrets
console.log('b. secrets: WebAssembly <-> native age');
{
  // wasm encrypts -> native decrypts
  const fleet = new wasm.Fleet('laptop');
  const added = fleet.setSecret('laptop', 'default/API_KEY', SECRET_VALUE);
  check(added.add?.ok, 'wasm: secret add');
  const native = nativeMachine('from-wasm');
  writeTree(native.home, fleet.exportHome('laptop'));
  const got = native.run(['secret', 'get', SECRET, '--reveal']);
  check(got.ok && JSON.stringify(got.result).includes(SECRET_VALUE), 'native CLI decrypts the wasm-encrypted vault with the wasm machine identity', got.ok ? 'value matches' : got.diagnostics?.map((d) => d.message).join('; '));

  // native encrypts -> wasm decrypts
  const nat = nativeMachine('native-origin');
  const init = nat.run(['init', '--machine', 'native']);
  check(init.ok, 'native: init');
  const token = 'native-token-9876543210';
  const add = nat.run(['secret', 'add', 'default/TOKEN', '--value-stdin'], token);
  check(add.ok, 'native: secret add');
  const exported = filesUnder(nat.home, (rel) => rel.endsWith('.git') || rel.startsWith('.config/muster/.git'));
  fleet.importHome('native', exported);
  const wasmGot = fleet.getSecret('native', 'native://default/TOKEN');
  check(wasmGot.ok && JSON.stringify(wasmGot.result).includes(token), 'wasm decrypts the natively encrypted vault with the native machine identity', wasmGot.ok ? 'value matches' : wasmGot.diagnostics?.map((d) => d.message).join('; '));
}

// --------------------------------------------------------- c. revocation trace
console.log('c. revocation trace vs formal/team_revocation.tla');
const scenario = runScenario(wasm);
check(scenario.ciBefore.ok, 'scenario: ci reads the secret before revocation');
check(scenario.revoked.ok, 'scenario: revoke ci');
check(!scenario.ciAfter.ok, 'scenario: ci cannot read it after revocation and sync', scenario.ciAfter.diagnostics?.[0]?.code);
check(scenario.desktopAfter.ok, 'scenario: desktop still reads it');
const agentsMd = scenario.desktopSync.adapters.find((a) => a.id === 'claude')?.files.find((f) => f.path === '~/.claude/AGENTS.md');
check(agentsMd?.content.includes('Run the tests before every commit.'), 'scenario: the instruction edited on laptop reaches desktop');
const slowest = scenario.timings.reduce((a, b) => (b.ms > a.ms ? b : a));
console.log(`     timings: ${scenario.timings.map((t) => `${t.label}=${t.ms.toFixed(1)}ms`).join(', ')}`);
check(slowest.ms < 50, 'scenario: every call under 50 ms', `slowest ${slowest.label} ${slowest.ms.toFixed(1)} ms`);

const trace = scenario.fleet.trace();
const machines = [...new Set(trace.flatMap((s) => Object.keys(s.state.approvals).concat(s.state.enrolled, s.state.revoked, s.state.requests, s.machine ? [s.machine] : [])))].sort();
const set = (xs) => `{${xs.map((x) => JSON.stringify(x)).join(', ')}}`;
const fn = (map) => `(${machines.map((m) => `${JSON.stringify(m)} :> ${set(map[m] ?? [])}`).join(' @@ ')})`;
const record = (s) => `[action |-> ${JSON.stringify(s.action)}, machine |-> ${JSON.stringify(s.machine ?? '')}, admin |-> ${JSON.stringify(s.admin ?? '')},
     enrolled |-> ${set(s.state.enrolled)}, revoked |-> ${set(s.state.revoked)}, requests |-> ${set(s.state.requests)},
     approvals |-> ${fn(s.state.approvals)}, activeAdmins |-> ${set(s.state.activeAdmins)}, vaultReaders |-> ${set(s.state.vaultReaders)}]`;
const data = `---- MODULE team_revocation_trace_data ----
\\* Generated by tests/wasm/fidelity.mjs from the WebAssembly demo scenario.
EXTENDS TLC
TraceMachines == ${set(machines)}
TraceAdmins == ${set([...new Set(trace.flatMap((s) => s.state.activeAdmins))])}
Trace == <<
  ${trace.map(record).join(',\n  ')}
>>
====
`;
const tlaDir = join(scratch, 'tla');
mkdirSync(tlaDir);
for (const f of ['team_revocation.tla', 'team_revocation_trace.tla', 'team_revocation_trace.cfg']) cpSync(join(ROOT, 'formal', f), join(tlaDir, f));
writeFileSync(join(tlaDir, 'team_revocation_trace_data.tla'), data);
writeFileSync(join(scratch, 'trace.json'), JSON.stringify(trace, null, 2));
console.log(`     ${trace.length} states: ${trace.map((s) => s.action + (s.machine ? `(${s.machine})` : '')).join(' ')}`);
if (args['tla-jar']) {
  let out;
  let ok = true;
  try {
    out = execFileSync(args.java ?? 'java', ['-XX:+UseParallelGC', '-cp', args['tla-jar'], 'tlc2.TLC', '-workers', '1', '-config', 'team_revocation_trace.cfg', 'team_revocation_trace.tla'], { cwd: tlaDir, stdio: ['ignore', 'pipe', 'pipe'] }).toString();
  } catch (e) {
    ok = false;
    out = `${e.stdout ?? ''}${e.stderr ?? ''}`;
  }
  const summary = out.split('\n').filter((l) => /Model checking completed|No error has been found|Error|violated|states generated|distinct states|Checking temporal|Finished in|Implied-temporal/.test(l) && !l.includes('fingerprint'));
  console.log(summary.map((l) => `     tlc: ${l}`).join('\n'));
  check(ok && out.includes('Model checking completed. No error has been found.'), 'TLC accepts the recorded trace (invariants hold, every step is the named action, trace consumed)');
  writeFileSync(join(scratch, 'tlc.out'), out);
} else {
  console.log('     (TLC skipped: pass --tla-jar and --java)');
}

console.log(`\nartifacts in ${scratch}`);
if (failures) {
  console.log(`${failures} check(s) failed`);
  process.exit(1);
}
console.log('all checks passed');
if (!process.env.KEEP_SCRATCH) rmSync(scratch, { recursive: true, force: true });
