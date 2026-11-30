import { cliRunner, startConsole } from './support/console.mjs';
import { fileURLToPath } from 'node:url';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { spawn } from 'node:child_process';
import assert from 'node:assert/strict';
const home = await mkdtemp('/tmp/agt-resource-browser-');
const profile = await mkdtemp('/tmp/agt-resource-chrome-');
const run = cliRunner(fileURLToPath(new URL('../../target/debug/agt', import.meta.url)), home);
let server, chrome, socket;
try {
  await run(['init', home]);
  await run(['im', 'principal', 'create', 'operator']);
  await run(['provider','create','fixture','--base-url','http://127.0.0.1:1/v1','--api-key','mock']);
  await run(['model','create','reviewer','--provider','fixture','--model','mock']);
  server = await startConsole({ run, principal: 'operator', token: 'browser-test-token' });
  const url = server.url;
  chrome = spawn(process.env.CHROME_BINARY || '/opt/google/chrome/chrome', ['--headless=new', '--accept-lang=zh-CN', '--no-sandbox', '--disable-dev-shm-usage', '--remote-debugging-port=0', `--user-data-dir=${profile}`, 'about:blank'], { stdio: ['ignore', 'ignore', 'pipe'] });
  const endpoint = await new Promise((ok, fail) => { let log = ''; chrome.stderr.on('data', chunk => { log += chunk; const match = log.match(/DevTools listening on (ws:\/\/\S+)/); if (match) ok(match[1]); }); chrome.on('error', fail); });
  socket = new WebSocket(endpoint);
  await new Promise(ok => socket.addEventListener('open', ok, { once: true }));
  let sequence = 0; const pending = new Map(); const errors = [];
  socket.addEventListener('message', event => { const value = JSON.parse(event.data); if (value.id) { const p = pending.get(value.id); pending.delete(value.id); value.error ? p.reject(value.error) : p.resolve(value.result); } else if (value.method === 'Runtime.exceptionThrown') errors.push(value.params.exceptionDetails.text); });
  const command = (method, params = {}, sessionId) => new Promise((resolve, reject) => { const id = ++sequence; pending.set(id, { resolve, reject }); socket.send(JSON.stringify({ id, method, params, sessionId })); });
  const { targetId } = await command('Target.createTarget', { url: 'about:blank' });
  const { sessionId } = await command('Target.attachToTarget', { targetId, flatten: true });
  const cdp = (method, params) => command(method, params, sessionId);
  await cdp('Runtime.enable');
  await cdp('Page.enable');
  await cdp('Emulation.setDeviceMetricsOverride', { width: 1280, height: 900, deviceScaleFactor: 1, mobile: false });
  await cdp('Page.navigate', { url: `${url}/#browser-test-token` });
  const evaluate = async expression => { const value = await cdp('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true }); if (value.exceptionDetails) throw new Error(JSON.stringify(value.exceptionDetails)); return value.result.value; };
  const wait = async expression => { for (let i = 0; i < 150; i++) { if (await evaluate(expression)) return; await new Promise(ok => setTimeout(ok, 100)); } throw new Error(`Timed out: ${expression}`); };
  const click = selector => evaluate(`document.querySelector(${JSON.stringify(selector)}).click()`);
  await wait('document.querySelector("#connection")?.textContent === "本地已连接"');

  await click('[data-page="settings"]');
  await wait('!!document.querySelector("#runtime-config-form")');
  assert.match(await evaluate('document.querySelector("#runtime-settings").textContent'), /工作目录不是沙箱/);
  assert.equal(await evaluate('document.querySelectorAll("[data-setting]").length'),18);
  // Model review with no reviewer would send every call to a person: the only model is
  // proposed as an unsaved change, and nothing is written until the person saves.
  assert.match(await evaluate('document.querySelector("#permission-review-status").textContent'),/已自动选择 default\/reviewer/);
  assert.equal(await evaluate(`document.querySelector('[data-setting="permissions.reviewer_model"]').value`),'default/reviewer');
  assert.equal(await evaluate('document.querySelector("#settings-feedback").textContent'),'1 项未保存');
  assert.equal((await run(['config','show'])).permissions.reviewer_model,null);
  // A short basic list in plain words; everything else is under a collapsed Advanced block.
  assert.deepEqual(await evaluate('Array.from(document.querySelectorAll("#settings-basic [data-setting]"),i=>i.dataset.setting)'),
    ['permissions.mode','permissions.reviewer_model','execution.enabled','scheduler.concurrency']);
  assert.equal(await evaluate('document.querySelector("#settings-advanced").open'),false);
  assert.match(await evaluate('document.querySelector("#settings-advanced summary").textContent'),/14 项/);
  await click('[data-settings-jump="memory"]');
  assert.equal(await evaluate('document.querySelector("#settings-advanced").open'),true);
  assert.equal(await evaluate(`document.querySelector('[data-setting="permissions.reviewer_model"]').tagName`),'SELECT');
  assert.deepEqual(await evaluate(`Array.from(document.querySelector('[data-setting="permissions.reviewer_model"]').options,o=>o.value)`),['','default/reviewer']);
  if(process.env.AGT_DESIGN_CAPTURE) {
    const shot=await cdp('Page.captureScreenshot',{format:'png'});
    await writeFile(process.env.AGT_DESIGN_CAPTURE,Buffer.from(shot.data,'base64'));
  }
  for(const width of [1280,768,390,360]) {
    await cdp('Emulation.setDeviceMetricsOverride',{width,height:900,deviceScaleFactor:1,mobile:width<761});
    assert.equal(await evaluate('document.documentElement.scrollWidth<=innerWidth'),true,`settings overflow at ${width}`);
  }
  await evaluate(`document.querySelector('[data-unlimited="scheduler.replies_per_agent"]').click();document.querySelector('#runtime-config-form').requestSubmit();`);
  await wait('document.querySelector("#settings-feedback").textContent.startsWith("已保存")');
  assert.equal((await run(['config','show'])).scheduler.replies_per_agent,null);
  assert.equal((await run(['config','show'])).permissions.mode,'model_review');
  await evaluate(`document.querySelector('[data-setting="permissions.mode"]').value='manual';document.querySelector('[data-setting="permissions.reviewer_model"]').value='default/reviewer';document.querySelector('#runtime-config-form').requestSubmit();`);
  await wait('document.querySelector("#settings-feedback").textContent.startsWith("已保存") && !document.querySelector("#runtime-config-form button[type=submit]").disabled');
  const savedPolicy=(await run(['config','show'])).permissions;
  assert.equal(savedPolicy.mode,'manual');assert.equal(savedPolicy.reviewer_model,'default/reviewer');

  await evaluate(`document.querySelector('[data-setting="scheduler.concurrency"]').value='7';document.querySelector('[data-setting="scheduler.concurrency"]').dispatchEvent(new Event('input',{bubbles:true}));`);
  await click('#reload-settings');
  assert.equal(await evaluate('document.querySelector("#modal").open'),true);
  await click('#confirm-settings-reload');
  await wait(`document.querySelector('[data-setting="scheduler.concurrency"]')?.value === "3"`);
  assert.equal(await evaluate(`document.querySelector('[data-setting="permissions.reviewer_model"]').value`),'default/reviewer');
  await evaluate(`window.savedModels=state.boot.resources.model;state.boot.resources.model=[];AgtSettings.open();`);
  assert.equal(await evaluate(`document.querySelector('[data-setting="permissions.reviewer_model"]').value`),'default/reviewer');
  assert.match(await evaluate(`document.querySelector('[data-setting="permissions.reviewer_model"]').selectedOptions[0].textContent`),/模型不可用/);
  await evaluate(`state.boot.resources.model=window.savedModels;AgtSettings.open();`);
  await evaluate(`document.querySelector('[data-setting="permissions.reviewer_model"]').value='';document.querySelector('#runtime-config-form').requestSubmit();`);
  await wait('document.querySelector("#settings-feedback").textContent.startsWith("已保存") && !document.querySelector("#runtime-config-form button[type=submit]").disabled');
  assert.equal((await run(['config','show'])).permissions.reviewer_model,null);
  await evaluate(`document.querySelector('#runtime-config-form').insertAdjacentHTML('beforeend', '<div id="builtin-preview">'+builtinFields(['task_collaboration','local_execution'])+'</div>')`);
  assert.equal(await evaluate('document.querySelectorAll("#builtin-preview input:checked").length'),2);
  assert.deepEqual(errors, []);
  console.log('Settings browser passed: backend descriptions, unlimited save, reload confirmation, capability controls, responsive widths.');
} finally {
  socket?.close(); chrome?.kill('SIGTERM'); await run.close(); await server?.close();
  await new Promise(ok => setTimeout(ok, 500));
  await rm(home, { recursive: true, force: true }); await rm(profile, { recursive: true, force: true });
}
