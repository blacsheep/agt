import { cliRunner, startConsole } from './support/console.mjs';
import { fileURLToPath } from 'node:url';
import { mkdtemp, rm } from 'node:fs/promises';
import { spawn } from 'node:child_process';
import assert from 'node:assert/strict';
const home = await mkdtemp('/tmp/agt-onboarding-browser-');
const profile = await mkdtemp('/tmp/agt-onboarding-chrome-');
const run = cliRunner(fileURLToPath(new URL('../../target/debug/agt', import.meta.url)), home);
let server, chrome, socket;
try {
  // `agt init` gives the home its built-in prompts, as the default home gets them on first use.
  await run(['init', home]);
  await run(['im', 'principal', 'create', 'operator']);
  server = await startConsole({ run, principal: 'operator', token: 'onboarding-token' });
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
  const evaluate = async expression => { const value = await cdp('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true }); if (value.exceptionDetails) throw new Error(JSON.stringify(value.exceptionDetails)); return value.result.value; };
  const wait = async expression => { for (let i = 0; i < 150; i++) { if (await evaluate(expression)) return; await new Promise(ok => setTimeout(ok, 100)); } throw new Error(`Timed out: ${expression}`); };
  const progress = () => evaluate('document.querySelector(".onboarding-progress")?.textContent || ""');
  const field = (name, value) => evaluate(`(() => { const input = document.querySelector('#modal-form [name=${name}]'); input.value = ${JSON.stringify(value)}; return true; })()`);
  const submit = () => evaluate('document.querySelector("#modal-form").requestSubmit(), true');

  await cdp('Page.navigate', { url: `${server.url}/#onboarding-token` });
  await wait('!!document.querySelector(".onboarding")');
  assert.equal(await progress(), '0/4');
  // Only the current step can be started; later steps wait for the ones before them.
  assert.deepEqual(await evaluate('[...document.querySelectorAll("[data-onboarding-step]")].map(b => [b.dataset.onboardingStep, b.disabled])'),
    [['provider', false], ['model', true], ['lead', true], ['chat', true]]);
  // The guide replaces the welcome's own "no Agent yet" hints instead of repeating them.
  assert.equal(await evaluate('document.querySelector(".welcome-actions").classList.contains("hidden")'), true);

  // Skipping hides it; Help brings it back.
  await evaluate('document.querySelector("[data-onboarding-skip]").click(), true');
  await wait('!document.querySelector(".onboarding")');
  await evaluate('document.querySelector("#help").click(), true');
  await wait('!!document.querySelector("#reopen-onboarding")');
  await evaluate('document.querySelector("#reopen-onboarding").click(), true');
  await wait('!!document.querySelector(".onboarding")');

  // 1. Provider: the form opens on the provider kind with a name filled in.
  await evaluate('document.querySelector("[data-onboarding-step=provider]").click(), true');
  await wait('document.querySelector("#resource-kind")?.value === "provider"');
  assert.equal(await evaluate('document.querySelector("#modal-form [name=name]").value'), 'main');
  await field('url', 'http://127.0.0.1:9/v1'); await field('key', 'sk-test');
  await submit();
  await wait('document.querySelector(".onboarding-progress")?.textContent === "1/4"');

  // 2. Model: the only provider is already chosen.
  await evaluate('document.querySelector("[data-onboarding-step=model]").click(), true');
  await wait('document.querySelector("#resource-kind")?.value === "model"');
  assert.equal(await evaluate('document.querySelector("#modal-form [name=provider]").value'), 'default/main');
  await field('name', 'fast'); await field('model', 'test-model');
  await submit();
  await wait('document.querySelector(".onboarding-progress")?.textContent === "2/4"');

  // 3. Lead: name, model, the built-in lead prompt and its two tools are preset.
  await evaluate('document.querySelector("[data-onboarding-step=lead]").click(), true');
  await wait('!!document.querySelector("#modal-form [name=prompt_ref]")');
  assert.deepEqual(await evaluate(`(() => { const f = document.querySelector('#modal-form'); return {
    name: f.querySelector('[name=name]').value, model: f.querySelector('[name=model]').value,
    source: f.querySelector('[name=prompt_source]').value, prompt: f.querySelector('[name=prompt_ref]').value,
    tools: [...f.querySelectorAll('[name=builtin_tools]:checked')].map(b => b.value) }; })()`),
    { name: 'lead', model: 'default/fast', source: 'existing', prompt: 'default/lead', tools: ['resource_management', 'task_collaboration'] });
  await submit();
  await wait('document.querySelector(".onboarding-progress")?.textContent === "3/4"');
  const agent = await run(['agent', 'info', 'lead']);
  assert.deepEqual((agent.config || agent).prompt, { category: 'default', name: 'lead' });

  // 4. An example opens the chat with the lead and only drafts it: sending runs models.
  await evaluate('document.querySelector("[data-onboarding-example=\\"0\\"]").click(), true');
  await wait('state.conversation && document.querySelector("#message-body").value.length > 0');
  assert.match(await evaluate('document.querySelector("#message-body").value'), /代码审查/);
  assert.equal(await evaluate('state.messages.length'), 0, 'the example was sent instead of drafted');

  // Done. The guide was reopened from Help, so it says so once and collapses on request;
  // a guide nobody reopened leaves the home by itself once every step is done.
  await evaluate('clearConversation(), true');
  await wait('!!document.querySelector(".welcome")');
  assert.equal(await progress(), '4/4');
  await evaluate('document.querySelector("[data-onboarding-skip]").click(), true');
  await wait('!document.querySelector(".onboarding")');
  await evaluate('localStorage.removeItem("agt-onboarding-skipped"); renderMessages(), true');
  assert.equal(await evaluate('!!document.querySelector(".onboarding")'), false, 'a finished guide came back by itself');
  for (const width of [1280, 390]) {
    await cdp('Emulation.setDeviceMetricsOverride', { width, height: 900, deviceScaleFactor: 1, mobile: width < 761 });
    await evaluate('AgtOnboarding.reopen(); renderMessages(), true');
    assert.equal(await evaluate('document.documentElement.scrollWidth <= innerWidth'), true, 'guide overflows at ' + width);
  }
  assert.deepEqual(errors, []);
  console.log('Onboarding browser passed: four steps with prefilled forms, live progress, drafted example, skip and reopen.');
} finally {
  socket?.close(); chrome?.kill('SIGTERM'); run.close(); await server?.close();
  await new Promise(ok => setTimeout(ok, 500));
  await rm(home, { recursive: true, force: true }); await rm(profile, { recursive: true, force: true });
}
