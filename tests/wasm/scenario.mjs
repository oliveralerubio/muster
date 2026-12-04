// The demo scenario: three machines share one fleet repository; an
// instruction edited on one machine reaches another; a secret is shared,
// then one machine is revoked and loses access. Every step is a real Muster
// command run by the WebAssembly build. Returns what each step produced and
// how long it took.
export const SECRET = 'native://default/API_KEY';
export const SECRET_VALUE = 'demo-value-0123456789';
export const INSTRUCTIONS = '# Team rules\n\nRun the tests before every commit.\n';

export function runScenario(wasm) {
  const timings = [];
  const step = (label, f) => {
    const start = performance.now();
    const result = f();
    timings.push({ label, ms: performance.now() - start });
    return result;
  };
  const fleet = step('new Fleet(laptop)', () => new wasm.Fleet('laptop'));
  step('addMachine(desktop)', () => fleet.addMachine('desktop'));
  step('addMachine(ci)', () => fleet.addMachine('ci'));
  step('writeFile(laptop, AGENTS.md)', () => fleet.writeFile('laptop', 'AGENTS.md', INSTRUCTIONS));
  const desktopSync = step('sync(desktop)', () => fleet.sync('desktop'));
  step('setSecret(laptop)', () => fleet.setSecret('laptop', 'default/API_KEY', SECRET_VALUE));
  step('sync(ci)', () => fleet.sync('ci'));
  const ciBefore = step('getSecret(ci)', () => fleet.getSecret('ci', SECRET));
  const revoked = step('revoke(ci)', () => fleet.revoke('ci'));
  step('sync(ci) after revoke', () => fleet.sync('ci'));
  const ciAfter = step('getSecret(ci) after revoke', () => fleet.getSecret('ci', SECRET));
  step('sync(desktop) after revoke', () => fleet.sync('desktop'));
  const desktopAfter = step('getSecret(desktop) after revoke', () => fleet.getSecret('desktop', SECRET));
  return { fleet, timings, desktopSync, ciBefore, revoked, ciAfter, desktopAfter };
}
