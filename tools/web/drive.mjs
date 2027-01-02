// Drives headless Firefox over WebDriver BiDi (built into Firefox; no driver to install):
// opens a URL, prints the page's console, waits until `--until <js expression>` is truthy,
// then prints `EVAL <value>` of `--eval <js>` (a string as it is, anything else as JSON).
// Exits 1 when `--until` is not truthy within `--timeout` ms (default 30000), or on an error.
// Firefox runs headless with a throwaway profile that stops it from contacting anything.
// usage: node drive.mjs <url> [--timeout ms] [--until js] [--eval js] [--set-file path]
import { spawn } from 'node:child_process';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

const argv = process.argv.slice(2);
const url = argv[0];
if (!url || url.startsWith('--')) {
  console.error('usage: node drive.mjs <url> [--timeout ms] [--until js] [--eval js] [--set-file path]');
  process.exit(2);
}
const opt = (name, dflt) => (argv.includes(name) ? argv[argv.indexOf(name) + 1] : dflt);
const timeout = Number(opt('--timeout', '30000'));
const until = opt('--until', null);
const evalJs = opt('--eval', null);
// --set-file <path>: put that file into the page's first <input type=file> (as if picked).
const setFile = opt('--set-file', null);

const profile = mkdtempSync(join(tmpdir(), 'verne-ff-'));
const userJs = [
  // Nothing leaves the machine: no updates, telemetry, safe browsing, captive portal checks.
  ['app.update.enabled', false], ['toolkit.telemetry.enabled', false],
  ['datareporting.policy.dataSubmissionEnabled', false], ['browser.safebrowsing.malware.enabled', false],
  ['browser.safebrowsing.phishing.enabled', false], ['network.captive-portal-service.enabled', false],
  ['network.connectivity-service.enabled', false], ['browser.shell.checkDefaultBrowser', false],
  ['extensions.update.enabled', false], ['browser.region.update.enabled', false],
  ['browser.newtabpage.enabled', false], ['browser.startup.homepage', 'about:blank'],
  ['network.dns.disablePrefetch', true], ['network.prefetch-next', false],
].map(([k, v]) => `user_pref(${JSON.stringify(k)}, ${JSON.stringify(v)});`).join('\n');
writeFileSync(join(profile, 'user.js'), userJs + '\n');

// Headless only: never a window on the desktop.
const env = { ...process.env, MOZ_HEADLESS: '1' };
delete env.WAYLAND_DISPLAY;
delete env.DISPLAY;
const port = 9300 + Math.floor(Math.random() * 500);
const ff = spawn('firefox', ['--headless', '--no-remote', '--profile', profile,
  '--remote-debugging-port', String(port), '--window-size', '1280,800', 'about:blank'],
  { env, stdio: ['ignore', 'pipe', 'pipe'] });
let ffOut = '';
ff.stderr.on('data', (d) => (ffOut += d));
ff.stdout.on('data', (d) => (ffOut += d));
const cleanup = () => {
  ff.kill('SIGTERM');
  rmSync(profile, { recursive: true, force: true });
};

let code = 0;
try {
  await new Promise((ok, fail) => {
    const t = setTimeout(() => fail(new Error('firefox did not start:\n' + ffOut)), 30000);
    const check = () => {
      if (/WebDriver BiDi listening/.test(ffOut)) { clearTimeout(t); ok(); } else setTimeout(check, 100);
    };
    check();
  });

  const ws = new WebSocket(`ws://127.0.0.1:${port}/session`);
  await new Promise((ok, fail) => { ws.onopen = ok; ws.onerror = fail; });
  let nextId = 1;
  const pending = new Map();
  const t0 = Date.now();
  ws.onmessage = (m) => {
    const msg = JSON.parse(m.data);
    if (msg.id && pending.has(msg.id)) {
      const { ok, fail } = pending.get(msg.id);
      pending.delete(msg.id);
      msg.type === 'error' ? fail(new Error(JSON.stringify(msg))) : ok(msg.result);
    } else if (msg.method === 'log.entryAdded') {
      const p = msg.params;
      console.log(`[${((Date.now() - t0) / 1000).toFixed(1)}s ${p.level}] ${p.text}`.slice(0, 2000));
    }
  };
  const send = (method, params = {}) => new Promise((ok, fail) => {
    const id = nextId++;
    pending.set(id, { ok, fail });
    ws.send(JSON.stringify({ id, method, params }));
  });

  try {
    await send('session.new', { capabilities: {} });
    await send('session.subscribe', { events: ['log.entryAdded'] });
    const tree = await send('browsingContext.getTree', {});
    const context = tree.contexts[0].context;
    await send('browsingContext.setViewport', { context, viewport: { width: 1280, height: 800 } });
    await send('browsingContext.navigate', { context, url, wait: 'complete' });
    const evaluate = async (expr) => {
      const r = await send('script.evaluate', { expression: expr, target: { context }, awaitPromise: true });
      return r.result;
    };
    const deadline = Date.now() + timeout;
    if (setFile) {
      // The page may add its input after it loaded: wait for it.
      let el;
      for (;;) {
        el = await send('script.evaluate', { expression: "document.querySelector('input[type=file]')", target: { context }, awaitPromise: false });
        if (el.result && el.result.sharedId) break;
        if (Date.now() >= deadline) throw new Error('no <input type=file> to set the file in');
        await new Promise((r) => setTimeout(r, 100));
      }
      await send('input.setFiles', { context, element: { sharedId: el.result.sharedId }, files: [resolve(setFile)] });
    }
    if (!until) {
      await new Promise((r) => setTimeout(r, timeout));
    } else {
      for (;;) {
        const r = await evaluate(until);
        if (r && r.value) break;
        if (Date.now() >= deadline) {
          console.log(`TIMEOUT after ${timeout} ms waiting for ${until}`);
          code = 1;
          break;
        }
        await new Promise((r) => setTimeout(r, 100));
      }
    }
    if (evalJs) {
      const v = await evaluate(evalJs);
      console.log('EVAL', v && v.type === 'string' ? v.value : JSON.stringify(v));
    }
  } finally {
    try { await send('session.end', {}); } catch {}
  }
} catch (e) {
  console.log('ERROR', e.message);
  code = 1;
} finally {
  cleanup();
}
process.exit(code);
