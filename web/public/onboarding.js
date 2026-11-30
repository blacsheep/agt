/* First-run guide on the chat home: from an empty workspace to a first conversation with
   a lead, in four steps that reuse the console's own forms. It shows while a step is
   left and the viewer has not skipped it; Help reopens it. Progress is read from the
   workspace itself, so it is the same on every browser; only "skipped" is per browser. */
window.AgtOnboarding = (() => {
  const SKIPPED = 'agt-onboarding-skipped';
  let reopened = false;
  const skipped = () => { try { return localStorage.getItem(SKIPPED) === 'true'; } catch { return false; } };
  const setSkipped = value => { try { value ? localStorage.setItem(SKIPPED, 'true') : localStorage.removeItem(SKIPPED); } catch { /* storage unavailable: the guide simply shows again */ } };

  const enabledAgents = () => state.boot.bindings.filter(b => b.enabled !== false && items('agent').some(a => ref(a) === b.agent));
  const examples = () => [
    $t('为这个仓库组建一个两人代码审查小组：一人关注正确性，一人关注可读性。把他们和我拉进一个群，审查最近的改动。'),
    $t('帮我组建一个调研小组，调研本地优先的多 Agent 框架有哪些，整理成一份对比表。'),
    $t('先介绍一下你能做什么，以及我应该怎样给你布置任务。'),
  ];

  function steps() {
    const agents = enabledAgents();
    return [
      { key: 'provider', done: items('provider').length > 0, title: $t('连接模型服务'),
        body: $t('添加一个 Provider：接口地址和 API Key。支持 OpenAI 兼容接口、Anthropic 和 Gemini；密钥只保存在本机。'), action: $t('添加 Provider') },
      { key: 'model', done: items('model').length > 0, title: $t('选择一个模型'),
        body: $t('在 Provider 上登记要用的模型。点击「获取模型列表」可以直接选择，同时也验证了连接是否可用。'), action: $t('添加模型') },
      { key: 'lead', done: agents.length > 0, title: $t('创建团队负责人 lead'),
        body: $t('lead 使用内置的 lead Prompt，熟悉 agt 的完整流程：它会按你的目标编写角色、创建队友、建群并分派任务。'), action: $t('创建 lead') },
      { key: 'chat', done: state.conversations.length > 0, title: $t('和 lead 开始第一次对话'),
        body: $t('描述你想要的结果。发送即授权 Agent 运行，会调用模型并产生费用。lead 调用工具时默认要你审批，请求会出现在输入框上方；可以在运行设置中改为模型审核。'), action: $t('打开私聊') },
    ];
  }

  function visible() {
    if (!state.boot || isObserver()) return false;
    if (reopened) return true;
    return !skipped() && !steps().every(step => step.done);
  }

  function markup() {
    if (!visible()) return '';
    const list = steps();
    const current = list.findIndex(step => !step.done);
    const done = list.filter(step => step.done).length;
    const row = (step, index) => {
      const status = step.done ? 'done' : index === current ? 'current' : 'later';
      const button = step.done ? `<span class="onboarding-check">${$t('已完成')}</span>`
        : `<button type="button" class="${index === current ? 'primary' : 'secondary'}" data-onboarding-step="${step.key}" ${index === current ? '' : 'disabled'}>${esc(step.action)}</button>`;
      const extra = step.key === 'chat' && index === current
        ? `<div class="onboarding-examples"><span>${$t('可以这样开头：')}</span>${examples().map((text, i) => `<button type="button" class="onboarding-example" data-onboarding-example="${i}">${esc(text)}</button>`).join('')}</div>` : '';
      return `<li class="onboarding-step ${status}"><span class="onboarding-index" aria-hidden="true">${step.done ? '✓' : index + 1}</span><div class="onboarding-copy"><strong>${esc(step.title)}</strong><p>${esc(step.body)}</p>${extra}</div><div class="onboarding-action">${button}</div></li>`;
    };
    return `<section class="onboarding" aria-labelledby="onboarding-title">
      <header><div><span class="eyebrow">${$t('开始使用')}</span><h3 id="onboarding-title">${done === list.length ? $t('一切就绪') : $t('四步开始你的第一个 Agent 团队')}</h3></div>
      <div class="onboarding-meta"><span class="onboarding-progress" aria-label="${esc($t('已完成 {0}/{1} 步', [done, list.length]))}">${done}/${list.length}</span><button type="button" class="quiet" data-onboarding-skip>${done === list.length ? $t('收起') : $t('暂时跳过')}</button></div></header>
      <ol>${list.map(row).join('')}</ol>
      <p class="onboarding-foot">${$t('随时可以从左下角的「?」重新打开这份指引。')}</p>
    </section>`;
  }

  /** Select the only option of a form select, so a one-provider or one-model workspace needs no choice. */
  function pickOnly(selector, values) {
    const select = $(selector);
    if (!select || values.length !== 1) return;
    select.value = values[0];
    select.dispatchEvent(new Event('change'));
  }

  function openStep(key) {
    if (key === 'provider') {
      state.resourceKind = 'provider'; showResource();
      $('#modal-form [name=name]').value = 'main';
      $('#modal-form [name=url]')?.focus();
    } else if (key === 'model') {
      state.resourceKind = 'model'; showResource();
      pickOnly('#modal-form [name=provider]', items('provider').map(ref));
      $('#modal-form [name=name]').focus();
    } else if (key === 'lead') {
      showAgent();
      const form = $('#modal-form');
      if (!state.boot.principals.some(p => p.id === 'lead')) form.querySelector('[name=name]').value = 'lead';
      form.querySelector('[name=description]').value = $t('团队负责人：理解目标，组建团队并分派任务');
      pickOnly('#modal-form [name=model]', items('model').map(ref));
      if (items('prompt').some(p => ref(p) === 'default/lead')) {
        const source = form.querySelector('[name=prompt_source]');
        source.value = 'existing'; source.dispatchEvent(new Event('change'));
        const prompt = form.querySelector('[name=prompt_ref]');
        prompt.value = 'default/lead'; prompt.dispatchEvent(new Event('change'));
      }
      form.querySelectorAll('[name=builtin_tools]').forEach(box => {
        if (['resource_management', 'task_collaboration'].includes(box.value)) box.checked = true;
      });
    } else if (key === 'chat') {
      const lead = enabledAgents().find(b => b.principal === 'lead') || enabledAgents()[0];
      if (lead) startDirect(lead.principal);
    }
  }

  async function startWithExample(index) {
    const lead = enabledAgents().find(b => b.principal === 'lead') || enabledAgents()[0];
    if (!lead) return;
    await startDirect(lead.principal);
    const body = $('#message-body');
    if (!body) return;
    // Fill the draft only: sending authorizes model calls, so the person sends it.
    body.value = examples()[index];
    body.dispatchEvent(new Event('input'));
    body.focus();
  }

  function bind(rerender) {
    $$('[data-onboarding-step]').forEach(button => button.onclick = () => openStep(button.dataset.onboardingStep));
    $$('[data-onboarding-example]').forEach(button => button.onclick = () => startWithExample(Number(button.dataset.onboardingExample)));
    const skip = $('[data-onboarding-skip]');
    if (skip) skip.onclick = () => { setSkipped(true); reopened = false; rerender(); };
  }

  /** Show the guide again, from Help. */
  function reopen() { setSkipped(false); reopened = true; }

  return { markup, bind, reopen, visible };
})();
