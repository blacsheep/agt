/* SVG network renderer. Data and permissions remain owned by the observation page. */
window.createInteractionGraph = (onSelect) => {
  const svg = $("#ix-graph"), tip = $("#ix-graph-tip");
  let nodes = new Map(), edges = [], positions = new Map(), hulls = [], pinned = new Set(), focus = null, chosen = null;
  let camera = { x: 0, y: 0, k: 1 }, drag = null, moved = false, expiry;
  const point = event => new DOMPoint(event.clientX, event.clientY).matrixTransform(svg.getScreenCTM().inverse());
  const world = p => ({ x: (p.x - camera.x) / camera.k, y: (p.y - camera.y) / camera.k });
  const short = (value, n = 18) => value.length > n ? value.slice(0, n) + "…" : value;
  const transform = () => {
    svg.querySelector(".ix-world")?.setAttribute("transform", `translate(${camera.x} ${camera.y}) scale(${camera.k})`);
    $("#ix-zoom-level").textContent = Math.round(camera.k * 100) + "%";
  };
  function fit() {
    if (!nodes.size) return;
    const coords = [...nodes.keys()].map(id => positions.get(id));
    const minX = Math.min(...coords.map(p => p.x)) - 115, maxX = Math.max(...coords.map(p => p.x)) + 115;
    const minY = Math.min(...coords.map(p => p.y)) - 90, maxY = Math.max(...coords.map(p => p.y)) + 115;
    const width = Math.max(200, maxX - minX), height = Math.max(160, maxY - minY);
    const k = Math.min(1.25, 890 / width, 540 / height);
    camera = { k, x: 480 - (minX + width / 2) * k, y: 300 - (minY + height / 2) * k }; transform();
  }
  function resolveOverlaps(locked = new Set(), iterations = 70) {
    const ids = [...nodes.keys()].filter(id => positions.has(id));
    const minRx = 144, minRy = 134;
    for (let step = 0; step < iterations; step++) {
      let movedAny = false;
      for (let i = 0; i < ids.length; i++) {
        const aId = ids[i], a = positions.get(aId);
        for (let j = i + 1; j < ids.length; j++) {
          const bId = ids[j], b = positions.get(bId);
          let dx = b.x - a.x, dy = b.y - a.y;
          if (Math.abs(dx) < 0.01 && Math.abs(dy) < 0.01) {
            const ang = (i * 1.618 + j * 2.3999) % (Math.PI * 2);
            dx = Math.cos(ang); dy = Math.sin(ang);
          }
          const nx = dx / minRx, ny = dy / minRy, dist = Math.hypot(nx, ny);
          if (dist < 1) {
            const push = (1 - dist) * 0.52;
            const ux = (nx / (dist || 1)) * minRx * push;
            const uy = (ny / (dist || 1)) * minRy * push;
            const aLock = locked.has(aId), bLock = locked.has(bId);
            if (!aLock && !bLock) { a.x -= ux; a.y -= uy; b.x += ux; b.y += uy; }
            else if (!aLock) { a.x -= ux * 2; a.y -= uy * 2; }
            else if (!bLock) { b.x += ux * 2; b.y += uy * 2; }
            movedAny = true;
          }
        }
      }
      if (!movedAny) break;
    }
  }
  function layout() {
    positions.clear(); pinned.clear(); hulls = [];
    const groups = [...nodes.values()].filter(n => n.group).sort((a,b) => b.degree - a.degree || a.id.localeCompare(b.id));
    const agents = [...nodes.values()].filter(n => !n.group).sort((a,b) => b.degree - a.degree || a.id.localeCompare(b.id));
    const groupSet = new Map();
    for (const a of agents) groupSet.set(a.id, new Set());
    for (const e of edges) {
      if (groupSet.has(e.from) && nodes.get(e.to)?.group) groupSet.get(e.from).add(e.to);
      if (groupSet.has(e.to) && nodes.get(e.from)?.group) groupSet.get(e.to).add(e.from);
    }

    if (groups.length === 2 && agents.length > 0) {
      // Three-column symmetric island layout: Left exclusive | Center shared bridge | Right exclusive.
      const gA = groups[0], gB = groups[1];
      const onlyA = [], onlyB = [], bridge = [], other = [];
      for (const a of agents) {
        const gs = groupSet.get(a.id);
        const inA = gs.has(gA.id), inB = gs.has(gB.id);
        if (inA && inB) bridge.push(a);
        else if (inA) onlyA.push(a);
        else if (inB) onlyB.push(a);
        else other.push(a);
      }
      const centerX = 480, bridgeStep = Math.max(122, Math.min(148, 720 / Math.max(1, bridge.length)));
      const bridgeH = Math.max(0, (bridge.length - 1) * bridgeStep);
      const centerY = 300;
      bridge.forEach((a, i) => positions.set(a.id, { x: centerX, y: centerY - bridgeH / 2 + i * bridgeStep }));
      const spreadX = Math.max(380, Math.min(470, 320 + Math.max(onlyA.length, onlyB.length) * 18));
      positions.set(gA.id, { x: centerX - spreadX, y: centerY });
      positions.set(gB.id, { x: centerX + spreadX, y: centerY });
      const placeArc = (list, gx, side) => {
        const rX = Math.max(200, 155 + list.length * 14);
        const rY = Math.max(240, bridgeH * 0.45 + 115, list.length * 36);
        const span = Math.min(Math.PI * 1.18, Math.max(0.7, (list.length - 1) * 0.42));
        list.forEach((a, i) => {
          const t = list.length === 1 ? 0 : (i / (list.length - 1)) - 0.5;
          const base = side < 0 ? Math.PI : 0;
          const ang = base + t * span * (side < 0 ? -1 : 1);
          positions.set(a.id, { x: gx + Math.cos(ang) * rX, y: centerY + Math.sin(ang) * rY });
        });
      };
      placeArc(onlyA, centerX - spreadX, -1);
      placeArc(onlyB, centerX + spreadX, 1);
      other.forEach((a, i) => positions.set(a.id, { x: centerX + (i - (other.length - 1) / 2) * 155, y: centerY + Math.max(bridgeH / 2, 220) + 150 }));
      resolveOverlaps(new Set([gA.id, gB.id, ...bridge.map(n => n.id)]), 50);
      // Soft island hulls enclosing each group and its exclusive members.
      const makeHull = (g, members, tone) => {
        const pts = [g, ...members].map(n => positions.get(n.id));
        const x0 = Math.min(...pts.map(p => p.x)) - 78, x1 = Math.max(...pts.map(p => p.x)) + 78;
        const y0 = Math.min(...pts.map(p => p.y)) - 70, y1 = Math.max(...pts.map(p => p.y)) + 88;
        return { x: x0, y: y0, w: x1 - x0, h: y1 - y0, label: g.label, tone };
      };
      hulls = [makeHull(gA, onlyA, "primary"), makeHull(gB, onlyB, "secondary")];
    } else if (groups.length >= 1 && agents.length >= 3) {
      // Three-tier concentric ordered layout: Hub center -> Groups inner ring -> Agents outer ring (barycenter sorted).
      const hub = agents[0];
      positions.set(hub.id, { x: 480, y: 300 });
      const innerR = groups.length <= 2 ? 185 : Math.max(195, groups.length * 36);
      groups.forEach((g, i) => {
        const ang = (i / groups.length) * Math.PI * 2 - Math.PI / 2;
        positions.set(g.id, { x: 480 + Math.cos(ang) * innerR * 1.15, y: 300 + Math.sin(ang) * innerR * 0.92 });
      });
      const rest = agents.slice(1);
      const angleOf = (a) => {
        const gs = [...groupSet.get(a.id)];
        if (!gs.length) return 999;
        let sx = 0, sy = 0;
        for (const gid of gs) { const p = positions.get(gid); sx += p.x - 480; sy += p.y - 300; }
        return Math.atan2(sy, sx);
      };
      rest.sort((a,b) => angleOf(a) - angleOf(b) || a.id.localeCompare(b.id));
      const outerR = Math.max(innerR + 210, rest.length * 46);
      rest.forEach((a, i) => {
        const ang = (i / rest.length) * Math.PI * 2 - Math.PI / 2;
        positions.set(a.id, { x: 480 + Math.cos(ang) * outerR * 1.16, y: 300 + Math.sin(ang) * outerR * 0.88 });
      });
      resolveOverlaps(new Set([hub.id]), 60);
    } else {
      const ordered = [...nodes.values()].sort((a,b) => b.degree - a.degree || a.id.localeCompare(b.id));
      ordered.forEach((n, i) => {
        if (!i) positions.set(n.id, { x: 480, y: 300 });
        else {
          const ring = Math.floor((i - 1) / 8) + 1;
          const count = Math.min(8, ordered.length - 1 - (ring - 1) * 8);
          const ang = ((i - 1) % 8) / count * Math.PI * 2 - Math.PI / 2;
          positions.set(n.id, { x: 480 + Math.cos(ang) * (240 + (ring - 1) * 185), y: 300 + Math.sin(ang) * (195 + (ring - 1) * 160) });
        }
      });
      resolveOverlaps(new Set(), 60);
    }
  }
  function draw() {
    const activeElement = document.activeElement;
    const focusedKey = activeElement?.getAttribute("data-node");
    const focusedEdge = activeElement?.getAttribute("data-edge");
    const neighborhood = new Set([focus]);
    edges.forEach(e => { if (e.from === focus || e.to === focus) { neighborhood.add(e.from); neighborhood.add(e.to); } });
    // Skip redundant dashed membership edge if a real message edge connects the same pair (unless focused).
    const activePairs = new Set(edges.filter(e => !e.membership).map(e => `${e.from}|${e.to}`));
    const now = Date.now();
    svg.innerHTML = `<defs><linearGradient id="ix-ring-gradient" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#18181b"/><stop offset=".5" stop-color="#71717a"/><stop offset="1" stop-color="#d4d4d8"/></linearGradient><marker id="ix-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="5" markerHeight="5" orient="auto-start-reverse"><path d="M0 0 10 5 0 10z" fill="#71717a"/></marker></defs><g class="ix-world">
      ${hulls.map(h => `<g class="ix-hull ${h.tone}"><rect x="${h.x}" y="${h.y}" width="${h.w}" height="${h.h}" rx="28"/><text x="${h.x + 22}" y="${h.y + 28}">${esc(short(h.label, 22))}</text></g>`).join("")}
      ${edges.map((e,i) => {
        const redundant = e.membership && (activePairs.has(`${e.from}|${e.to}`) || activePairs.has(`${e.to}|${e.from}`));
        if (redundant && (!focus || (e.from !== focus && e.to !== focus))) return "";
        const a = positions.get(e.from), b = positions.get(e.to), dx = b.x-a.x, dy = b.y-a.y, length = Math.hypot(dx,dy) || 1;
        const x1=a.x+dx/length*36, y1=a.y+dy/length*36, x2=b.x-dx/length*40, y2=b.y-dy/length*40;
        const curve = e.membership ? 0.04 : 0.09;
        const cx=(x1+x2)/2-dy*curve, cy=(y1+y2)/2+dx*curve, d=`M${x1} ${y1} Q${cx} ${cy} ${x2} ${y2}`;
        const lit = e.until > now, selected = chosen?.kind==="task" ? e.workTasks?.some(t=>t.id===chosen.id) : e.messages.some(m => m.id === chosen);
        const relFocus = focus && (e.from === focus || e.to === focus);
        return `<g class="ix-edge ${e.membership?"membership":""} ${e.workTasks?"delegation":""} ${lit?"fresh":""} ${selected?"chosen":""} ${relFocus?"focused-edge":""} ${focus && !relFocus?"dim":""}" data-edge="${i}" tabindex="0" role="button" aria-label="${esc($t('{0} → {1}，{2}', [nodes.get(e.from).label, nodes.get(e.to).label, e.membership?$t('成员关系'):e.workTasks?$t('{0} 项任务委派', [e.workTasks.length]):$t('{0} 条消息', [e.messages.length])]))}">
          <path class="ix-edge-hit" d="${d}"/><path class="ix-edge-line" d="${d}" ${e.membership || (!lit && !selected && !relFocus)?"":"marker-end=\"url(#ix-arrow)\""}/>
          ${lit ? `<circle class="ix-packet" r="4"><animateMotion dur="1.3s" repeatCount="indefinite" path="${d}"/></circle>` : ""}
          ${!e.membership ? `<text x="${cx}" y="${cy-6}" class="ix-edge-count">${e.workTasks?$t('委派 {0}', [e.workTasks.length]):e.messages.length}</text>` : ""}</g>`;
      }).join("")}
      ${[...nodes.values()].map(n => {
        const p=positions.get(n.id), lit=edges.some(e => e.until>now && (e.from===n.id || e.to===n.id));
        return `<g data-tone="${n.group?"":toneOf(n.id)}" class="ix-node ${n.group?"group":""} ${focus===n.id?"focused":""} ${focus&&!neighborhood.has(n.id)?"dim":""} ${n.running?"running":""} ${n.tone||""} ${lit?"fresh":""}" data-node="${esc(n.id)}" transform="translate(${p.x} ${p.y})" tabindex="0" role="button" aria-label="${esc($t('{0}，{1}', [n.label, n.status]))}">
          <circle class="ix-node-halo" r="43" pathLength="300"/>${n.group?"<rect class=\"ix-node-face\" x=\"-27\" y=\"-27\" width=\"54\" height=\"54\" rx=\"12\" transform=\"rotate(45)\"/>":"<circle class=\"ix-node-face\" r=\"31\"/>"}
          <text class="ix-node-initial" text-anchor="middle" y="6">${esc(n.group?"#":n.label.slice(0,2))}</text>
          <circle class="ix-node-state" cx="25" cy="22" r="6"/>
          <text class="ix-node-label" text-anchor="middle" y="57">${esc(short(n.label))}</text><text class="ix-node-caption" text-anchor="middle" y="74">${esc((n.engine?n.engine+" · ":"")+n.status)}</text></g>`;
      }).join("")}</g>`;
    transform();
    svg.querySelectorAll(".ix-node.running .ix-node-halo").forEach(halo => { halo.style.animationDelay = `-${now % 2400}ms`; });
    if (focusedKey) [...svg.querySelectorAll("[data-node]")].find(n=>n.dataset.node===focusedKey)?.focus({preventScroll:true});
    else if (focusedEdge != null) svg.querySelector(`[data-edge="${focusedEdge}"]`)?.focus({preventScroll:true});
    $("#ix-graph-count").textContent = $t('{0} 个节点 · {1} 条通信路径', [nodes.size, edges.filter(e=>!e.membership).length]);
    $("#ix-graph-empty").classList.toggle("hidden", nodes.size > 0);
    $("#ix-graph-empty").textContent = $t('当前范围暂无交互 · 展开筛选切换身份或载入更多会话');
    $("#ix-unfocus").disabled = !focus;
  }
  function showTip(element) {
    if (!element) { tip.classList.add("hidden"); return; }
    const node = nodes.get(element.dataset.node), edge = edges[Number(element.dataset.edge)];
    const relevant = node ? edges.filter(e=>e.from===node.id || e.to===node.id).flatMap(e=>e.messages) : edge?.messages || [];
    const latest = relevant.sort((a,b)=>b.created_at-a.created_at)[0];
    tip.textContent = [node ? node.label+" · "+node.status : nodes.get(edge.from).label+" → "+nodes.get(edge.to).label,
      node?.reason, edge?.workTasks ? $t('{0} 项任务委派，点击查看任务', [edge.workTasks.length]) : latest ? (latest.deleted_at?$t('消息已删除'):latest.body).slice(0,220) : $t('当前范围暂无聊天消息'), $t('点击聚焦 · 拖动节点调整位置')].filter(Boolean).join("\n");
    tip.classList.remove("hidden");
  }
  function choose(element) {
    const node = nodes.get(element?.dataset.node), edge = edges[Number(element?.dataset.edge)];
    if (node) {
      focus = focus===node.id ? null : node.id;
      const latest = edges.filter(e=>e.from===node.id || e.to===node.id).flatMap(e=>e.messages).sort((a,b)=>b.created_at-a.created_at)[0];
      chosen=latest?.id || null; onSelect(chosen, node);
      draw();
    } else if (edge) {
      focus = edge.from;
      if(edge.workTasks){onSelect({kind:"task",id:edge.workTasks[0].id}, {taskIds:edge.workTasks.map(t=>t.id)});draw();return;}
      chosen=edge.messages[0]?.id || null; onSelect(chosen, {label:nodes.get(edge.from).label+" → "+nodes.get(edge.to).label,status:$t('成员关系'),reason:$t('这条虚线表示群聊成员关系，不表示已发送或已读消息。')});
      draw();
    }
  }
  const hit = event => event.target.closest("[data-node], [data-edge]");
  svg.onpointerover = e => { if(!drag) showTip(hit(e)); };
  svg.onpointerleave = () => tip.classList.add("hidden");
  svg.onfocusin = e => { if(!drag) showTip(hit(e)); };
  svg.onfocusout = () => tip.classList.add("hidden");
  svg.onpointerdown = e => {
    if(e.button!==0 || drag) return;
    const element=hit(e), p=point(e), id=element?.dataset.node;
    drag={pointer:e.pointerId, id, element, start:p, position:id?{...positions.get(id)}:{...camera}};
    moved=false; svg.setPointerCapture(e.pointerId); tip.classList.add("hidden");
  };
  svg.onpointermove = e => {
    if(!drag || e.pointerId!==drag.pointer) return;
    const p=point(e), dx=p.x-drag.start.x, dy=p.y-drag.start.y;
    moved ||= Math.hypot(dx,dy)>4;
    if(!moved) return;
    if(drag.id) { positions.set(drag.id,{x:drag.position.x+dx/camera.k,y:drag.position.y+dy/camera.k}); pinned.add(drag.id); draw(); }
    else { camera.x=drag.position.x+dx; camera.y=drag.position.y+dy; transform(); }
  };
  svg.onpointerup = e => {
    if(!drag || e.pointerId!==drag.pointer) return;
    const element=drag.element; drag=null; svg.releasePointerCapture(e.pointerId);
    if(!moved) { if(element) choose(element); else { focus=null; draw(); } }
  };
  svg.onpointercancel = () => { drag=null; };
  svg.onkeydown = e => {
    if(e.key==="Enter" || e.key===" ") { if(hit(e)) {e.preventDefault(); choose(hit(e));} }
    if(e.key==="Escape") { focus=null; draw(); tip.classList.add("hidden"); }
    if(["ArrowLeft","ArrowRight","ArrowUp","ArrowDown"].includes(e.key)) {
      e.preventDefault(); const id=hit(e)?.dataset.node, dx=({ArrowLeft:-20,ArrowRight:20})[e.key]||0, dy=({ArrowUp:-20,ArrowDown:20})[e.key]||0;
      if(id) { const p=positions.get(id); p.x+=dx; p.y+=dy; pinned.add(id); draw(); } else {camera.x+=dx;camera.y+=dy;transform();}
    }
  };
  function zoom(factor, anchor={x:480,y:310}) {
    const p=world(anchor), k=Math.max(.2,Math.min(3,camera.k*factor));
    camera={k,x:anchor.x-p.x*k,y:anchor.y-p.y*k}; transform(); tip.classList.add("hidden");
  }
  svg.addEventListener("wheel",e=>{e.preventDefault();zoom(Math.exp(-e.deltaY*.001),point(e));},{passive:false});
  $("#ix-zoom-in").onclick=()=>zoom(1.2); $("#ix-zoom-out").onclick=()=>zoom(1/1.2);
  $("#ix-fit").onclick=fit; $("#ix-layout").onclick=()=>{layout();draw();fit();};
  $("#ix-unfocus").onclick=()=>{focus=null;draw();};
  return {
    update(rows, tasks, online, recent, selected, workTasks = [], approvals = []) {
      chosen=selected;
      const next=new Map(), paths=new Map();
      const add=(id,label,group=false)=>{if(!next.has(id))next.set(id,{id,label,group,degree:0,status:group?$t('群聊'):$t('暂无执行'),running:false});return id;};
      for(const {item,message:m} of rows) {
        const from=add("p:"+m.sender_id,nameOf(m.sender_id));
        let to;
        if(item.conversation.kind==="direct") {
          const peers=item.members.filter(x=>x.principal_id!==m.sender_id);
          to=peers.length===1?add("p:"+peers[0].principal_id,nameOf(peers[0].principal_id)):add("c:"+item.conversation.id,$t('私聊 · 对象未确认'),true);
        } else {
          to=add("c:"+item.conversation.id,item.conversation.title||$t('群聊'),true);
          for(const member of item.members.filter(x=>x.left_message_seq==null)) {
            const memberId=add("p:"+member.principal_id,nameOf(member.principal_id)), key=JSON.stringify([to,memberId]);
            if(!paths.has(key))paths.set(key,{from:to,to:memberId,messages:[],membership:true,until:0});
          }
        }
        const key=JSON.stringify([from,to,item.conversation.id]);
        if(!paths.has(key))paths.set(key,{from,to,messages:[],until:0});
        const edge=paths.get(key);edge.messages.push(m);edge.until=Math.max(edge.until,recent.get(m.id)||0);
      }
      for(const task of workTasks) {
        const from=add("p:"+task.request.requester,nameOf(task.request.requester));
        const to=add("p:"+task.request.assignee,nameOf(task.request.assignee));
        const key=JSON.stringify(["work",from,to]);
        if(!paths.has(key))paths.set(key,{from,to,messages:[],workTasks:[],until:0});
        paths.get(key).workTasks.push(task);
      }
      for(const a of approvals) if(a.principal) add("p:"+a.principal,nameOf(a.principal));
      nodes=next;edges=[...paths.values()];
      edges.forEach(e=>{nodes.get(e.from).degree++;nodes.get(e.to).degree++;});
      const allowed=new Set([...rows.map(r=>r.item.conversation.id),...workTasks.map(t=>t.request.report_to),...approvals.map(a=>a.conversation)]);
      const activeStates=new Set(["running","responding","evaluating"]);
      const ordered=tasks.filter(t=>allowed.has(t.conversation)).sort((a,b)=>Number(activeStates.has(b.state))-Number(activeStates.has(a.state)) || b.due_at-a.due_at);
      const seen=new Set();
      for(const t of ordered) {
        const n=nodes.get("p:"+t.principal);
        if(!n || seen.has(n.id))continue;seen.add(n.id);
        n.running=online && activeStates.has(t.state);
        n.tone=online ? ({waiting:"waiting",queued:"waiting",failed:"failed"})[t.state] || "" : "";
        n.status=!online?$t('状态待确认'):({running:$t('执行中'),input:$t('已接入当前执行'),responding:$t('回复中'),evaluating:$t('判断中'),waiting:$t('等待中'),queued:$t('排队中'),ready_to_reply:$t('等待回复'),blocked:$t('受阻'),limited:$t('已达限制'),failed:$t('执行失败'),canceled:$t('已取消'),completed:$t('已完成'),silent:$t('暂不发言')})[t.state]||t.state;
        n.reason=t.last_decision?.public_reason ? $t('公开理由：{0}', [t.last_decision.public_reason]) : "";
      }
      for(const n of nodes.values()) {
        if(n.group)continue;
        const principal=n.id.slice(2), binding=state.boot?.bindings?.find(b=>b.principal===principal);
        const agent=binding && items("agent").find(a=>ref(a)===binding.agent);
        const harness=agent?.harness && items("harness").find(h=>ref(h)===ref(agent.harness));
        n.engine=harness?.engine || (agent?.harness?"Harness":"");
        const work=workTasks.filter(t=>t.request.assignee===principal && !["succeeded","failed","canceled","interrupted","outcome_unknown"].includes(t.state));
        if(work.length){n.status=$t('{0} 项活动任务', [work.length]);n.running=online&&work.some(t=>t.state==="running");}
        n.approvalIds=approvals.filter(a=>a.principal===principal && ["reviewing","awaiting_human"].includes(a.state)&&a.delivery==="not_sent").map(a=>a.id);
        if(n.approvalIds.length){n.status=$t('{0} 项权限审核', [n.approvalIds.length]);n.tone="waiting";}
      }
      const initial=positions.size===0;
      const newcomers=[...nodes.keys()].filter(id=>!positions.has(id));
      let refit=initial;
      if(initial)layout();
      else if(newcomers.length) {
        if(!pinned.size) { layout(); refit=true; }
        else {
          newcomers.forEach((id,i)=>{
            const nb=edges.find(e=>(e.from===id&&positions.has(e.to))||(e.to===id&&positions.has(e.from)));
            const anchor=nb?positions.get(nb.from===id?nb.to:nb.from):{x:480,y:300};
            const ang=(i*2.3999)%(Math.PI*2);
            positions.set(id,{x:anchor.x+Math.cos(ang)*190,y:anchor.y+Math.sin(ang)*155});
          });
          resolveOverlaps(pinned, 70);
          refit=true;
        }
      }
      if(focus&&!nodes.has(focus))focus=null;
      draw();if(refit)fit();
      clearTimeout(expiry);
      const remaining=edges.map(e=>e.until-Date.now()).filter(x=>x>0);
      if(remaining.length)expiry=setTimeout(draw,Math.max(...remaining)+30);
    },
    reset() {clearTimeout(expiry);nodes.clear();edges=[];positions.clear();hulls=[];pinned.clear();focus=null;chosen=null;drag=null;camera={x:0,y:0,k:1};tip.classList.add("hidden");draw();}
  };
};
