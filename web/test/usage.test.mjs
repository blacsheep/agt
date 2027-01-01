import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';

const web = join(dirname(fileURLToPath(import.meta.url)), '..');
const read = file => readFileSync(join(web, file), 'utf8');

function createHarness(apiHandler, lang = 'zh-CN') {
  const elements = new Map();
  const makeEl = (id, extra = {}) => {
    const el = {
      id,
      value: '',
      checked: false,
      open: true,
      innerHTML: '',
      textContent: '',
      dataset: {},
      classList: {
        classes: new Set(),
        toggle(name, force) {
          if (force === undefined) {
            if (this.classes.has(name)) { this.classes.delete(name); return false; }
            this.classes.add(name); return true;
          }
          if (force) this.classes.add(name); else this.classes.delete(name);
          return force;
        },
        add(name) { this.classes.add(name); },
        remove(name) { this.classes.delete(name); },
        contains(name) { return this.classes.has(name); },
      },
      listeners: new Map(),
      addEventListener(type, fn) { this.listeners.set(type, fn); },
      querySelectorAll() { return []; },
      ...extra,
    };
    elements.set(`#${id}`, el);
    return el;
  };
  makeEl('usage-range', { value: 'all' });
  makeEl('usage-agent', { value: '' });
  makeEl('usage-purpose', { value: '' });
  makeEl('usage-missing', { checked: false });
  makeEl('usage-clear');
  makeEl('usage-refresh');
  makeEl('usage-content');

  const context = {
    URLSearchParams,
    Date,
    Number,
    Set,
    Promise,
    Array,
    navigator: { language: lang },
    localStorage: { getItem: () => null, setItem() {} },
    document: {
      readyState: 'complete',
      documentElement: {},
      getElementById: () => null,
      querySelectorAll: () => [],
    },
    location: { reload() {} },
    $: selector => elements.get(selector) || null,
    esc: value => String(value ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c])),
    empty: (title, description) => `<div class="empty">${title}:${description}</div>`,
    errorText: error => error.message,
    items: kind => kind === 'agent' ? [{ category: 'default', name: 'lead', display: 'Lead' }] : [],
    ref: item => `${item.category || 'default'}/${item.name || ''}`,
    api: apiHandler,
  };
  context.window = context;
  vm.createContext(context);
  vm.runInContext(read('public/i18n.js'), context);
  vm.runInContext(read('public/locales/en.js'), context);
  context.$t = (key, args) => context.AgtI18n.t(key, args);
  vm.runInContext(read('public/usage.js'), context);
  return { context, elements };
}

test('usage view renders null total as unknown, separates request/turn coverage, and escapes dynamic values', async () => {
  const calls = [];
  const { context, elements } = createHarness(async path => {
    calls.push(path);
    if (path.startsWith('usage/summary')) {
      return {
        total: {
          agent_ref: 'total',
          request_count: 3, reported_requests: 2, missing_requests: 1,
          turn_count: 2, reported_turns: 0, missing_turns: 2,
          has_known_usage: false,
          input: 100, output: 20, cached: 5, cache_write: 0, reasoning: 10,
          execution_tokens: 100, participation_tokens: 10, triage_tokens: 5, model_review_tokens: 5,
          compaction_tokens: 0, mixed_tokens: 0, judgment_tokens: 20, auxiliary_tokens: 20,
          total_tokens: null,
        },
        agents: [{
          agent_ref: '<img src=x onerror=1>',
          request_count: 3, reported_requests: 2, missing_requests: 1,
          turn_count: 2, reported_turns: 0, missing_turns: 2,
          has_known_usage: false,
          input: 100, output: 20, cached: 5, cache_write: 0, reasoning: 10,
          execution_tokens: 100, participation_tokens: 10, triage_tokens: 5, model_review_tokens: 5,
          compaction_tokens: 0, mixed_tokens: 0, judgment_tokens: 20, auxiliary_tokens: 20,
          total_tokens: null,
        }],
      };
    }
    return [{
      unit_id: 'u1', unit_kind: 'turn', started_ms: 1700000000000,
      agent_ref: '<script>bad</script>', owner_engine: 'codex', engine: 'codex',
      model_ref: 'default/gpt-test', purpose: 'mixed', quality: 'missing',
      outcome: 'ok', error_code: null, input: null, output: null, cached: null, reasoning: null, total: null,
    }];
  });

  await context.AgtUsage.refresh();
  assert.deepEqual(calls, ['usage/summary', 'usage/list?limit=50']);
  const html = elements.get('#usage-content').innerHTML;
  assert.match(html, /已知总 Token/);
  assert.match(html, /未知/);
  assert.match(html, /请求 2\/3/);
  assert.match(html, /Turn 0\/2/);
  assert.match(html, /参与 10 · 分诊 5 · 审核 5/);
  assert.doesNotMatch(html, /<img src=x/);
  assert.doesNotMatch(html, /<script>bad/);
  assert.match(html, /&lt;img src=x onerror=1&gt;/);
  assert.doesNotMatch(html, /\sstyle="/);
});

test('usage view passes active filters to both summary and list endpoints', async () => {
  const calls = [];
  const { context, elements } = createHarness(async path => {
    calls.push(path);
    return path.startsWith('usage/summary') ? { total: { request_count: 0, turn_count: 0, total_tokens: 0 }, agents: [] } : [];
  }, 'en-US');

  await context.AgtUsage.refresh();
  calls.length = 0;
  elements.get('#usage-agent').value = 'default/lead';
  elements.get('#usage-agent').listeners.get('change')({ target: { value: 'default/lead' } });
  await new Promise(resolve => setTimeout(resolve, 0));

  assert.equal(calls.length, 2);
  assert.equal(calls[0], 'usage/summary?agent=default%2Flead');
  assert.equal(calls[1], 'usage/list?agent=default%2Flead&limit=50');
  assert.equal(elements.get('#usage-clear').classList.contains('hidden'), false);
  assert.match(elements.get('#usage-content').innerHTML, /Total tokens/);
});
