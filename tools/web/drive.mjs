// Drives headless Firefox over WebDriver BiDi (built into Firefox; no driver to install):
// opens a URL, prints the page's console, waits until `--until <js expression>` is truthy,
// then prints `EVAL <value>` of `--eval <js>` (a string as it is, anything else as JSON).
// Exits 1 when `--until` is not truthy within `--timeout` ms (default 30000), or on an error.
// Firefox runs headless with a throwaway profile that stops it from contacting anything.
//   --xvfb                  a normal Firefox on the private X display `xvfb-run` made (where
//                           Mesa's software GL and Vulkan give WebGL2 and WebGPU), not headless
//   --script js             run once after `--until` held, before the clicks
//   --click x,y[,after_ms]  a left click there after `--until` held (and after_ms more, default 0);
//                           x,y in the screenshot's pixels (the page's CSS pixels times
//                           devicePixelRatio); repeated, the clicks run in order, each after_ms
//                           after the one before
//   --type text             after the clicks, type that text (one key press a character)
//   --key combo             then press that key or chord (`ctrl+Enter`, `Escape`; repeatable)
//   --then-file path        after the keys, put that file into the page's first <input type=file>
//   --then-until js         then wait until that is truthy (within `--timeout` ms more)
//   --settle ms             wait that long after all the above before `--shot`
//   --shot out.png          a screenshot of the page after `--until` held, or after the timeout
//   --pref name=value       a Firefox preference (repeatable; true/false/numbers as such)
//   --ff-log                print Firefox's own lines about GL, Vulkan and WebGPU at the end
// usage: node drive.mjs <url> [--timeout ms] [--until js] [--eval js] [--set-file path]
//        [--xvfb] [--script js] [--click x,y[,after_ms]]... [--type text] [--key combo]...
//        [--then-file path] [--then-until js] [--settle ms] [--shot out.png]
//        [--pref name=value]... [--ff-log]
import { spawn } from 'node:child_process';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

const usage = 'usage: node drive.mjs <url> [--timeout ms] [--until js] [--eval js] [--set-file path] '
  + '[--xvfb] [--script js] [--click x,y[,after_ms]]... [--type text] [--key combo]... '
  + '[--then-file path] [--then-until js] [--settle ms] [--shot out.png] '
  + '[--pref name=value]... [--ff-log]';
const argv = process.argv.slice(2);
const url = argv[0];
if (!url || url.startsWith('--')) {
  console.error(usage);
  process.exit(2);
}
const opt = (name, dflt) => (argv.includes(name) ? argv[argv.indexOf(name) + 1] : dflt);
const timeout = Number(opt('--timeout', '30000'));
const until = opt('--until', null);
const evalJs = opt('--eval', null);
// --set-file <path>: put that file into the page's first <input type=file> (as if picked), as soon
// as the page has one.
const setFile = opt('--set-file', null);
const xvfb = argv.includes('--xvfb');
const script = opt('--script', null);
const thenFile = opt('--then-file', null);
const thenUntil = opt('--then-until', null);
const clicks = argv.flatMap((a, i) => (a === '--click' && i + 1 < argv.length ? [argv[i + 1]] : []));
const typed = opt('--type', null);
const chords = argv.flatMap((a, i) => (a === '--key' && i + 1 < argv.length ? [argv[i + 1]] : []));
// WebDriver's code points for the keys a chord may name.
const KEYS = { ctrl: '\uE009', shift: '\uE008', alt: '\uE00A', enter: '\uE007', escape: '\uE00C', tab: '\uE004' };
const settle = Number(opt('--settle', '0'));
const shot = opt('--shot', null) && resolve(opt('--shot', null));
const ffLog = argv.includes('--ff-log');
const prefs = [];
argv.forEach((a, i) => a === '--pref' && prefs.push(argv[i + 1]));
for (const p of prefs) {
  if (!p || !p.includes('=')) { console.error(usage); process.exit(2); }
}
// A normal Firefox goes only on the display `xvfb-run` made, never on the user's desktop.
if (xvfb && (!process.env.DISPLAY || !process.env.XAUTHORITY)) {
  console.error('--xvfb needs DISPLAY and XAUTHORITY from xvfb-run');
  process.exit(2);
}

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
  ...prefs.map((p) => {
    const k = p.slice(0, p.indexOf('='));
    const v = p.slice(p.indexOf('=') + 1);
    return [k, v === 'true' ? true : v === 'false' ? false : v !== '' && !isNaN(Number(v)) ? Number(v) : v];
  }),
].map(([k, v]) => `user_pref(${JSON.stringify(k)}, ${JSON.stringify(v)});`).join('\n');
writeFileSync(join(profile, 'user.js'), userJs + '\n');

// Headless, or on the Xvfb display: never a window on the desktop.
const env = { ...process.env };
if (ffLog && !env.RUST_LOG) env.RUST_LOG = 'wgpu_core::instance=info,wgpu_hal=warn';
delete env.WAYLAND_DISPLAY;
if (!xvfb) {
  env.MOZ_HEADLESS = '1';
  delete env.DISPLAY;
}
const port = 9300 + Math.floor(Math.random() * 500);
const ff = spawn('firefox', [...(xvfb ? [] : ['--headless']), '--no-remote', '--profile', profile,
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
    // Without a window manager (Xvfb) a viewport change never completes; --window-size sets it.
    if (!xvfb) await send('browsingContext.setViewport', { context, viewport: { width: 1280, height: 800 } });
    await send('browsingContext.navigate', { context, url, wait: 'complete' });
    const evaluate = async (expr) => {
      const r = await send('script.evaluate', { expression: expr, target: { context }, awaitPromise: true });
      return r.result;
    };
    // Puts `path` into the page's first <input type=file> (as if picked), waiting for the input
    // until `deadline`.
    const putFile = async (path, deadline) => {
      let el;
      for (;;) {
        el = await send('script.evaluate', { expression: "document.querySelector('input[type=file]')", target: { context }, awaitPromise: false });
        if (el.result && el.result.sharedId) break;
        if (Date.now() >= deadline) throw new Error('no <input type=file> to set the file in');
        await new Promise((r) => setTimeout(r, 100));
      }
      await send('input.setFiles', { context, element: { sharedId: el.result.sharedId }, files: [resolve(path)] });
    };
    // Waits until `expr` is truthy; false (and code 1) at `deadline`.
    const waitFor = async (expr, deadline) => {
      for (;;) {
        const r = await evaluate(expr);
        if (r && r.value) return true;
        if (Date.now() >= deadline) {
          console.log(`TIMEOUT after ${timeout} ms waiting for ${expr}`);
          code = 1;
          return false;
        }
        await new Promise((r) => setTimeout(r, 100));
      }
    };
    const deadline = Date.now() + timeout;
    // The page may add its input after it loaded: it is waited for.
    if (setFile) await putFile(setFile, deadline);
    if (!until) {
      await new Promise((r) => setTimeout(r, timeout));
    } else {
      await waitFor(until, deadline);
    }
    if (script) await evaluate(script);
    // The screenshot has devicePixelRatio pixels per CSS pixel; the pointer moves in CSS pixels.
    const dpr = clicks.length ? Number((await evaluate('window.devicePixelRatio')).value) || 1 : 1;
    for (const click of clicks) {
      const [x, y, after = 0] = click.split(',').map(Number);
      await new Promise((r) => setTimeout(r, after));
      await send('input.performActions', { context, actions: [{ type: 'pointer', id: 'mouse',
        parameters: { pointerType: 'mouse' }, actions: [{ type: 'pointerMove', x: Math.round(x / dpr), y: Math.round(y / dpr) },
          { type: 'pointerDown', button: 0 }, { type: 'pointerUp', button: 0 }] }] });
    }
    const press = (actions) => send('input.performActions', { context, actions: [{ type: 'key', id: 'keys', actions }] });
    if (typed) await press([...typed].flatMap((c) => [{ type: 'keyDown', value: c }, { type: 'keyUp', value: c }]));
    for (const chord of chords) {
      const keys = chord.split('+').map((k) => KEYS[k.toLowerCase()] ?? k);
      await press([...keys.map((value) => ({ type: 'keyDown', value })),
        ...keys.toReversed().map((value) => ({ type: 'keyUp', value }))]);
    }
    if (thenFile) await putFile(thenFile, Date.now() + timeout);
    if (thenUntil) await waitFor(thenUntil, Date.now() + timeout);
    if (settle > 0) await new Promise((r) => setTimeout(r, settle));
    if (evalJs) {
      const v = await evaluate(evalJs);
      console.log('EVAL', v && v.type === 'string' ? v.value : JSON.stringify(v));
    }
    if (shot) {
      const img = await send('browsingContext.captureScreenshot', { context });
      writeFileSync(shot, Buffer.from(img.data, 'base64'));
      console.log(`SHOT ${shot} after ${((Date.now() - t0) / 1000).toFixed(1)} s`);
    }
  } finally {
    try { await send('session.end', {}); } catch {}
  }
} catch (e) {
  console.log('ERROR', e.message);
  code = 1;
} finally {
  if (ffLog) {
    const re = /GL|EGL|[Vv]ulkan|WebGPU|wgpu|adapter/;
    console.log(ffOut.split('\n').filter((l) => re.test(l)).slice(0, 60).join('\n'));
  }
  cleanup();
}
process.exit(code);
