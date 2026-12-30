/* Token usage ledger view: per-agent summary, judgment breakdown, coverage, and recent records. */
window.AgtUsage = (() => {
  const filters = { range: 'all', agent: '', purpose: '', missingOnly: false, limit: 50 };
  const collator = new Intl.Collator(undefined, { numeric: true, sensitivity: 'base' });
  const sortState = { key: null, dir: 'descending' };

  let initialized = false, loaded = false, generation = 0, lastSummary = null, lastList = null;

  function sortRowsByState(table, statusEl, button) {
    const th = button.closest('th');
    const tbody = table.tBodies[0];
    if (!th || !tbody) return;
    const key = th.dataset.sortKey;
    const type = th.dataset.sortType || 'text';
    const nextDir = th.getAttribute('aria-sort') === 'ascending' ? 'descending' : 'ascending';
    sortState.key = key;
    sortState.dir = nextDir;
    for (const header of table.tHead.rows[0].cells) header.removeAttribute('aria-sort');
    th.setAttribute('aria-sort', nextDir);
    const factor = nextDir === 'ascending' ? 1 : -1;
    const index = th.cellIndex;
    const rows = [...tbody.rows];
    rows.sort((a, b) => {
      if (type === 'number') {
        const av = a.cells[index].dataset.value;
        const bv = b.cells[index].dataset.value;
        const aMissing = av === '' || av === undefined;
        const bMissing = bv === '' || bv === undefined;
        if (aMissing && bMissing) return 0;
        if (aMissing) return 1;
        if (bMissing) return -1;
        return factor * (Number(av) - Number(bv));
      }
      const at = a.cells[index].dataset.value ?? a.cells[index].textContent.trim();
      const bt = b.cells[index].dataset.value ?? b.cells[index].textContent.trim();
      return factor * collator.compare(at, bt);
    });
    if (typeof tbody.moveBefore === 'function') {
      for (const row of rows) tbody.moveBefore(row, null);
    } else {
      tbody.append(...rows);
    }
    if (statusEl) {
      const dirLabel = nextDir === 'ascending' ? $t('升序') : $t('降序');
      statusEl.textContent = $t('已按 {0} {1}排序，共 {2} 行', [button.textContent.trim(), dirLabel, rows.length]);
    }
  }

  function applySortFromState(table) {
    if (!sortState.key || !table?.tHead) return;
    const th = table.tHead.querySelector(`th[data-sort-key="${sortState.key}"]`);
    const button = th?.querySelector('button');
    if (!th || !button) return;
    // Set opposite so sortRowsByState lands on saved direction.
    th.setAttribute('aria-sort', sortState.dir === 'ascending' ? 'descending' : 'ascending');
    sortRowsByState(table, null, button);
  }

  const PURPOSE_LABELS = () => ({
    execution: $t('业务执行'),
    participation: $t('参与判断'),
    triage: $t('队列分诊'),
    model_review: $t('模型审核'),
    compaction: $t('上下文压缩'),
    mixed: $t('混合 / Harness'),
  });
  const OUTCOME_LABELS = () => ({
    ok: $t('成功'),
    completed: $t('已完成'),
    error: $t('失败'),
    failed: $t('失败'),
    canceled: $t('已取消'),
    incomplete: $t('不完整'),
    timeout: $t('超时'),
  });
  const QUALITY_LABELS = () => ({
    exact: $t('精确'),
    derived: $t('推算'),
    missing: $t('缺失'),
  });
  const UNIT_LABELS = () => ({
    request: $t('请求'),
    turn: 'Turn',
  });

  const fmtNum = value => {
    if (value === null || value === undefined) return '—';
    return Number(value).toLocaleString(AgtI18n.locale);
  };
  const fmtTotal = value => value === null || value === undefined ? $t('未知') : fmtNum(value);
  const fmtTime = ms => {
    if (!ms) return '—';
    const d = new Date(ms);
    return d.toLocaleString(AgtI18n.locale, {
      month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit', second: '2-digit',
    });
  };
  const fmtPct = (part, total) => {
    if (!total || total <= 0 || !part) return '';
    const pct = (part / total) * 100;
    return pct < 0.1 ? '<0.1%' : `${pct.toFixed(pct >= 10 ? 0 : 1)}%`;
  };
  const agentDisplayName = agentRef => {
    const match = items('agent').find(a => ref(a) === agentRef);
    return match?.name || agentRef;
  };
  const sinceMsForRange = range => {
    const now = Date.now();
    if (range === '24h') return now - 864e5;
    if (range === '7d') return now - 7 * 864e5;
    if (range === '30d') return now - 30 * 864e5;
    return null;
  };
  const hasMissing = row => (row?.missing_requests || 0) > 0 || (row?.missing_turns || 0) > 0;
  const hasActiveFilter = () => filters.range !== 'all' || !!filters.agent || !!filters.purpose || filters.missingOnly;

  function buildQuery(includeLimit = false) {
    const params = new URLSearchParams();
    const since = sinceMsForRange(filters.range);
    if (since !== null) params.set('since_ms', String(since));
    if (filters.agent) params.set('agent', filters.agent);
    if (filters.purpose) params.set('purpose', filters.purpose);
    if (filters.missingOnly) params.set('missing_only', 'true');
    if (includeLimit) params.set('limit', String(filters.limit));
    const qs = params.toString();
    return qs ? `?${qs}` : '';
  }

  const coverageHtml = (row, align = 'end') => {
    const parts = [];
    if (row.request_count > 0) {
      const warn = row.missing_requests > 0 ? ' is-missing' : '';
      parts.push(`<span class="usage-cov${warn}">${$t('请求 {0}/{1}', [fmtNum(row.reported_requests), fmtNum(row.request_count)])}</span>`);
    }
    if (row.turn_count > 0) {
      const warn = row.missing_turns > 0 ? ' is-missing' : '';
      parts.push(`<span class="usage-cov${warn}">${$t('Turn {0}/{1}', [fmtNum(row.reported_turns), fmtNum(row.turn_count)])}</span>`);
    }
    return parts.length ? `<div class="usage-cov-stack${align === 'start' ? ' is-start' : ''}">${parts.join('')}</div>` : '<span class="muted">—</span>';
  };

  function barChartSvg(total) {
    const segments = [
      { key: 'exec', label: $t('业务执行'), value: total.execution_tokens || 0 },
      { key: 'judge', label: $t('自动判断'), value: total.judgment_tokens || 0 },
      { key: 'compact', label: $t('上下文压缩'), value: total.compaction_tokens || 0 },
      { key: 'mixed', label: $t('混合 / Harness'), value: total.mixed_tokens || 0 },
    ];
    const sum = segments.reduce((acc, s) => acc + s.value, 0);
    if (sum <= 0) return '';
    let x = 0;
    const width = 1000;
    const rects = segments.filter(s => s.value > 0).map(s => {
      const w = Math.max(4, (s.value / sum) * width);
      const actualW = Math.min(w, width - x);
      const rect = `<rect class="usage-seg-${s.key}" x="${x.toFixed(1)}" y="0" width="${actualW.toFixed(1)}" height="8"><title>${esc(s.label)}: ${esc(fmtNum(s.value))} (${esc(fmtPct(s.value, sum))})</title></rect>`;
      x += actualW;
      return rect;
    }).join('');
    const legend = segments.map(s => `<span class="usage-legend-item"><i class="usage-dot usage-seg-${s.key}" aria-hidden="true"></i>${esc(s.label)} <strong>${esc(fmtPct(s.value, sum) || '0%')}</strong></span>`).join('');
    return `<div class="usage-mix"><svg class="usage-mix-bar" viewBox="0 0 ${width} 8" preserveAspectRatio="none" role="img" aria-label="${$t('Token 用途占比')}">${rects}</svg><div class="usage-legend">${legend}</div></div>`;
  }

  function syncAgentOptions(summaryAgents) {
    const select = $('#usage-agent');
    if (!select) return;
    const refs = new Set();
    for (const a of items('agent')) refs.add(ref(a));
    for (const r of summaryAgents || []) if (r.agent_ref) refs.add(r.agent_ref);
    if (filters.agent) refs.add(filters.agent);
    const sorted = [...refs].sort((a, b) => a.localeCompare(b));
    select.innerHTML = `<option value="">${$t('全部 Agent')}</option>` + sorted.map(r => {
      const name = agentDisplayName(r);
      const label = name && name !== r ? `${name} (${r})` : r;
      return `<option value="${esc(r)}" ${r === filters.agent ? 'selected' : ''}>${esc(label)}</option>`;
    }).join('');
  }

  function renderSummary(summary) {
    const t = summary?.total || {
      request_count: 0, reported_requests: 0, missing_requests: 0,
      turn_count: 0, reported_turns: 0, missing_turns: 0,
      has_known_usage: false, input: 0, output: 0, cached: 0, cache_write: 0, reasoning: 0,
      execution_tokens: 0, participation_tokens: 0, triage_tokens: 0, model_review_tokens: 0,
      compaction_tokens: 0, mixed_tokens: 0, judgment_tokens: 0, auxiliary_tokens: 0, total_tokens: null,
    };
    const agents = summary?.agents || [];
    const incomplete = hasMissing(t);
    const totalLabel = incomplete ? $t('已知总 Token') : $t('总 Token');
    const knownParts = [];
    if (t.input || t.output) knownParts.push($t('输入 {0} · 输出 {1}', [fmtNum(t.input), fmtNum(t.output)]));
    if (t.cached) knownParts.push($t('缓存 {0}', [fmtNum(t.cached)]));
    if (t.cache_write) knownParts.push($t('写入缓存 {0}', [fmtNum(t.cache_write)]));
    if (t.reasoning) knownParts.push($t('推理 {0}', [fmtNum(t.reasoning)]));
    const shareBase = (t.execution_tokens || 0) + (t.judgment_tokens || 0) + (t.compaction_tokens || 0) + (t.mixed_tokens || 0);
    const judgeBreakdown = $t('参与 {0} · 分诊 {1} · 审核 {2}', [fmtNum(t.participation_tokens), fmtNum(t.triage_tokens), fmtNum(t.model_review_tokens)]);
    const covNote = incomplete
      ? $t('缺失：{0} 请求 / {1} Turn', [fmtNum(t.missing_requests), fmtNum(t.missing_turns)])
      : (t.request_count || t.turn_count) ? $t('全部已上报') : $t('暂无调用');

    const kpis = `
      <div class="usage-kpis" role="group" aria-label="${$t('Token 汇总指标')}">
        <article class="usage-kpi is-primary">
          <span class="usage-kpi-label">${esc(totalLabel)}</span>
          <strong class="usage-kpi-value${t.total_tokens === null ? ' is-unknown' : ''}">${esc(fmtTotal(t.total_tokens))}</strong>
          <small class="usage-kpi-sub usage-kpi-parts">${knownParts.length ? knownParts.map(p => `<span class="usage-kpi-part">${esc(p)}</span>`).join('') : esc($t('暂无已上报明细'))}</small>
        </article>
        <article class="usage-kpi">
          <span class="usage-kpi-label">${$t('业务执行')}</span>
          <strong class="usage-kpi-value">${esc(fmtNum(t.execution_tokens))}</strong>
          <small class="usage-kpi-sub">${esc(fmtPct(t.execution_tokens, shareBase) || $t('主对话与工具步'))}</small>
        </article>
        <article class="usage-kpi">
          <span class="usage-kpi-label">${$t('自动判断')}</span>
          <strong class="usage-kpi-value">${esc(fmtNum(t.judgment_tokens))}</strong>
          <small class="usage-kpi-sub">${esc(judgeBreakdown)}</small>
        </article>
        <article class="usage-kpi">
          <span class="usage-kpi-label">${$t('上下文压缩')}</span>
          <strong class="usage-kpi-value">${esc(fmtNum(t.compaction_tokens))}</strong>
          <small class="usage-kpi-sub">${esc(fmtPct(t.compaction_tokens, shareBase) || $t('会话摘要与压缩'))}</small>
        </article>
        <article class="usage-kpi">
          <span class="usage-kpi-label">${$t('混合 / Harness')}</span>
          <strong class="usage-kpi-value">${esc(fmtNum(t.mixed_tokens))}</strong>
          <small class="usage-kpi-sub">${esc(fmtPct(t.mixed_tokens, shareBase) || $t('外部引擎整轮统计'))}</small>
        </article>
        <article class="usage-kpi${incomplete ? ' is-warn' : ''}">
          <span class="usage-kpi-label">${$t('数据覆盖')}</span>
          <div class="usage-kpi-cov">${coverageHtml(t, 'start')}</div>
          <small class="usage-kpi-sub">${esc(covNote)}</small>
        </article>
      </div>
      ${barChartSvg(t)}
    `;

    const agentRows = agents.map(row => {
      const name = agentDisplayName(row.agent_ref);
      const selected = filters.agent === row.agent_ref;
      const missingTag = hasMissing(row) ? `<span class="usage-known-tag" title="${$t('存在未上报用量的记录')}">${$t('已知')}</span>` : '';
      const noKnown = !row.has_known_usage && row.total_tokens === null;
      const fmtMetric = v => noKnown ? '<span class="usage-unknown">—</span>' : esc(fmtNum(v));
      return `<tr class="${selected ? 'is-selected' : ''}" data-usage-agent-row="${esc(row.agent_ref)}">
        <th scope="row" class="usage-sticky-col" data-value="${esc(name)}">
          <button type="button" class="usage-agent-btn" data-usage-filter-agent="${esc(row.agent_ref)}" aria-pressed="${selected}" title="${$t('点击筛选该 Agent 的明细')}">
            <strong>${esc(name)}</strong>
            ${name !== row.agent_ref ? `<small>${esc(row.agent_ref)}</small>` : ''}
          </button>
        </th>
        <td class="num" data-value="${noKnown ? '' : esc(row.execution_tokens)}">${fmtMetric(row.execution_tokens)}</td>
        <td class="num" data-value="${noKnown ? '' : esc(row.judgment_tokens)}" title="${$t('参与 {0} · 分诊 {1} · 审核 {2}', [fmtNum(row.participation_tokens), fmtNum(row.triage_tokens), fmtNum(row.model_review_tokens)])}">
          <span class="usage-cell-main">${fmtMetric(row.judgment_tokens)}</span>
          ${!noKnown && row.judgment_tokens > 0 ? `<small class="usage-cell-sub">${esc(`${fmtNum(row.participation_tokens)} / ${fmtNum(row.triage_tokens)} / ${fmtNum(row.model_review_tokens)}`)}</small>` : ''}
        </td>
        <td class="num" data-value="${noKnown ? '' : esc(row.compaction_tokens)}">${fmtMetric(row.compaction_tokens)}</td>
        <td class="num" data-value="${noKnown ? '' : esc(row.mixed_tokens)}">${fmtMetric(row.mixed_tokens)}</td>
        <td class="num">
          <span class="usage-cell-main">${noKnown ? '<span class="usage-unknown">—</span>' : esc(`${fmtNum(row.input)} / ${fmtNum(row.output)}`)}</span>
        </td>
        <td class="num">
          <span class="usage-cell-main">${noKnown ? '<span class="usage-unknown">—</span>' : esc(`${fmtNum(row.cached)} / ${fmtNum(row.reasoning)}`)}</span>
        </td>
        <td class="num">${coverageHtml(row)}</td>
        <td class="num usage-total-cell" data-value="${row.total_tokens === null ? '' : esc(row.total_tokens)}">
          <span class="${row.total_tokens === null ? 'usage-unknown' : ''}">${esc(fmtTotal(row.total_tokens))}</span>${missingTag}
        </td>
      </tr>`;
    }).join('');

    const sortBtn = (label) => `<button type="button" class="usage-sort-btn" commandfor="usage-agents-table" command="--sort" aria-description="${$t('可排序')}">${label}<span class="usage-sort-icon" aria-hidden="true"></span></button>`;
    const agentsSection = `
      <section class="panel usage-panel">
        <header class="usage-panel-head">
          <div>
            <h2 id="usage-agents-title">${$t('按 Agent 汇总')}</h2>
            <p>${$t('自动判断列显示「参与 / 分诊 / 审核」三项明细；缺失用量不会计为 0。')}</p>
          </div>
          <span class="usage-panel-count">${$t('{0} 个 Agent', [agents.length])}</span>
        </header>
        <p id="usage-sort-status" class="sr-only" role="status"></p>
        ${agents.length ? `
        <div class="usage-table-wrap" role="region" aria-labelledby="usage-agents-caption" tabindex="0">
          <table id="usage-agents-table" class="usage-table">
            <caption id="usage-agents-caption" class="sr-only">${$t('按 Agent 汇总的 Token 消耗与覆盖率')}</caption>
            <thead>
              <tr>
                <th scope="col" class="usage-sticky-col" data-sort-key="agent" data-sort-type="text">${sortBtn($t('Agent'))}</th>
                <th scope="col" class="num" data-sort-key="execution" data-sort-type="number">${sortBtn($t('业务执行'))}</th>
                <th scope="col" class="num" data-sort-key="judgment" data-sort-type="number">${sortBtn($t('自动判断'))}</th>
                <th scope="col" class="num" data-sort-key="compaction" data-sort-type="number">${sortBtn($t('上下文压缩'))}</th>
                <th scope="col" class="num" data-sort-key="mixed" data-sort-type="number">${sortBtn($t('混合'))}</th>
                <th scope="col" class="num">${$t('输入 / 输出')}</th>
                <th scope="col" class="num">${$t('缓存 / 推理')}</th>
                <th scope="col" class="num">${$t('覆盖率')}</th>
                <th scope="col" class="num" data-sort-key="total" data-sort-type="number">${sortBtn(incomplete ? $t('已知总计') : $t('总计'))}</th>
              </tr>
            </thead>
            <tbody>${agentRows}</tbody>
          </table>
        </div>` : empty($t('暂无 Token 用量记录'), hasActiveFilter() ? $t('尝试放宽时间范围或清除筛选条件。') : $t('运行 Agent 对话、自动判断或任务后，用量会自动汇总到这里。'))}
      </section>
    `;
    return kpis + agentsSection;
  }

  function renderRecords(rows) {
    const purposeMap = PURPOSE_LABELS();
    const outcomeMap = OUTCOME_LABELS();
    const qualityMap = QUALITY_LABELS();
    const unitMap = UNIT_LABELS();
    const body = (rows || []).map(row => {
      const purpose = purposeMap[row.purpose] || row.purpose || '—';
      const outcome = outcomeMap[row.outcome] || row.outcome || '—';
      const quality = qualityMap[row.quality] || row.quality || '—';
      const unit = unitMap[row.unit_kind] || row.unit_kind || '—';
      const model = row.model_ref || row.requested_model || '—';
      const engine = row.owner_engine && row.engine && row.owner_engine !== row.engine
        ? `${row.owner_engine} → ${row.engine}`
        : (row.engine || row.owner_engine || '—');
      const outcomeClass = row.outcome === 'ok' || row.outcome === 'completed' ? 'is-ok' : (row.outcome === 'error' || row.outcome === 'failed' || row.outcome === 'timeout' ? 'is-err' : 'is-muted');
      const missingClass = row.quality === 'missing' ? ' is-missing' : '';
      const name = agentDisplayName(row.agent_ref);
      return `<tr>
        <td class="usage-sticky-col usage-time-cell"><time>${esc(fmtTime(row.started_ms))}</time></td>
        <td><strong>${esc(name)}</strong>${name !== row.agent_ref ? `<small class="usage-cell-sub">${esc(row.agent_ref)}</small>` : ''}</td>
        <td><span class="usage-pill">${esc(unit)}</span><small class="usage-cell-sub">${esc(engine)}</small></td>
        <td><span class="usage-pill usage-purpose-${esc(row.purpose || 'unknown')}">${esc(purpose)}</span></td>
        <td class="usage-model-cell" title="${esc(model)}">${esc(model)}</td>
        <td><span class="usage-status ${outcomeClass}">${esc(outcome)}</span><small class="usage-cell-sub${missingClass}">${esc(quality)}${row.error_code ? ` · ${esc(row.error_code)}` : ''}</small></td>
        <td class="num">${esc(fmtNum(row.input))}</td>
        <td class="num">${esc(fmtNum(row.output))}</td>
        <td class="num">${esc(fmtNum(row.cached))}</td>
        <td class="num">${esc(fmtNum(row.reasoning))}</td>
        <td class="num usage-total-cell">${row.total === null || row.total === undefined ? '<span class="usage-unknown">—</span>' : esc(fmtNum(row.total))}</td>
      </tr>`;
    }).join('');
    const drawerOpen = $('#usage-records-drawer')?.open ?? true;
    return `
      <section class="panel usage-panel usage-records-panel">
        <header class="usage-panel-head">
          <div>
            <h2 id="usage-records-title">${$t('最近记录明细')}</h2>
            <p>${$t('展示符合筛选条件的单次模型请求与 Harness Turn。')}</p>
          </div>
          <div class="usage-drawer-meta">
            <span class="usage-panel-count">${$t('{0} 条', [rows?.length || 0])}</span>
            <select id="usage-limit" class="usage-limit-select" aria-label="${$t('明细条数')}">
              <option value="50" ${filters.limit === 50 ? 'selected' : ''}>${$t('最近 50 条')}</option>
              <option value="200" ${filters.limit === 200 ? 'selected' : ''}>${$t('最近 200 条')}</option>
            </select>
          </div>
        </header>
        <details id="usage-records-drawer" class="usage-records-drawer" ${drawerOpen ? 'open' : ''}>
          <summary class="usage-drawer-toggle">${$t('展开 / 收起明细列表')}</summary>
          ${rows?.length ? `
          <div class="usage-table-wrap" role="region" aria-labelledby="usage-records-caption" tabindex="0">
            <table class="usage-table usage-records-table">
              <caption id="usage-records-caption" class="sr-only">${$t('最近的 Token 用量记录明细')}</caption>
              <thead>
                <tr>
                  <th scope="col" class="usage-sticky-col">${$t('时间')}</th>
                  <th scope="col">${$t('Agent')}</th>
                  <th scope="col">${$t('单位 / 引擎')}</th>
                  <th scope="col">${$t('用途')}</th>
                  <th scope="col">${$t('模型')}</th>
                  <th scope="col">${$t('状态 / 质量')}</th>
                  <th scope="col" class="num">${$t('输入')}</th>
                  <th scope="col" class="num">${$t('输出')}</th>
                  <th scope="col" class="num">${$t('缓存')}</th>
                  <th scope="col" class="num">${$t('推理')}</th>
                  <th scope="col" class="num">${$t('总计')}</th>
                </tr>
              </thead>
              <tbody>${body}</tbody>
            </table>
          </div>` : empty($t('暂无匹配的明细记录'), $t('调整筛选条件或稍后刷新重试。'))}
        </details>
      </section>
    `;
  }

  function renderAll() {
    const container = $('#usage-content');
    if (!container) return;
    $('#usage-clear')?.classList.toggle('hidden', !hasActiveFilter());
    container.innerHTML = renderSummary(lastSummary) + renderRecords(lastList);
    container.querySelectorAll('[data-usage-filter-agent]').forEach(btn => {
      btn.onclick = () => {
        const refValue = btn.dataset.usageFilterAgent;
        filters.agent = filters.agent === refValue ? '' : refValue;
        const select = $('#usage-agent');
        if (select) select.value = filters.agent;
        refresh();
      };
    });
    const table = $('#usage-agents-table');
    const statusEl = $('#usage-sort-status');
    if (table) {
      table.addEventListener('command', event => {
        if (event.command === '--sort' && event.source) sortRowsByState(table, statusEl, event.source);
      });
      if (!('commandForElement' in HTMLButtonElement.prototype)) {
        table.querySelectorAll('thead button[command="--sort"]').forEach(btn => {
          btn.addEventListener('click', () => sortRowsByState(table, statusEl, btn));
        });
      }
      applySortFromState(table);
    }
    const limitSelect = $('#usage-limit');
    if (limitSelect) {
      limitSelect.onchange = () => {
        filters.limit = Number(limitSelect.value) || 50;
        refresh();
      };
    }
  }

  function bindControls() {
    if (initialized) return;
    initialized = true;
    $('#usage-range')?.addEventListener('change', event => { filters.range = event.target.value; refresh(); });
    $('#usage-agent')?.addEventListener('change', event => { filters.agent = event.target.value; refresh(); });
    $('#usage-purpose')?.addEventListener('change', event => { filters.purpose = event.target.value; refresh(); });
    $('#usage-missing')?.addEventListener('change', event => { filters.missingOnly = event.target.checked; refresh(); });
    $('#usage-clear')?.addEventListener('click', () => {
      filters.range = 'all'; filters.agent = ''; filters.purpose = ''; filters.missingOnly = false;
      if ($('#usage-range')) $('#usage-range').value = 'all';
      if ($('#usage-agent')) $('#usage-agent').value = '';
      if ($('#usage-purpose')) $('#usage-purpose').value = '';
      if ($('#usage-missing')) $('#usage-missing').checked = false;
      refresh();
    });
    $('#usage-refresh')?.addEventListener('click', () => refresh());
  }

  async function refresh() {
    bindControls();
    const request = ++generation;
    const container = $('#usage-content');
    if (!loaded && container) {
      container.innerHTML = `<p class="form-note">${$t('正在读取 Token 用量…')}</p>`;
    }
    try {
      const [summary, list] = await Promise.all([
        api(`usage/summary${buildQuery(false)}`),
        api(`usage/list${buildQuery(true)}`),
      ]);
      if (request !== generation) return;
      loaded = true;
      lastSummary = summary;
      lastList = Array.isArray(list) ? list : [];
      syncAgentOptions(summary?.agents);
      renderAll();
    } catch (error) {
      if (request !== generation) return;
      if (container) container.innerHTML = `<p class="error-text">${esc(errorText(error))}</p>`;
    }
  }

  function open() {
    bindControls();
    refresh();
  }

  return { open, refresh };
})();
