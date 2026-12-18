// Pure view builders & fine-grained DOM patchers for ScrcpyForge Web Console v5.
import {
  able, activityNames, capture, device, excludedTransportsLabel, filteredTemplates,
  formatCaptureSize, fpsChoices, previewChoice, profileName, scriptChoice, scriptSize,
  targetFPS, templateFolders, templatePageSize,
} from './store.js';

export {excludedTransportsLabel};

export const $ = id => document.getElementById(id);
export const esc = value => String(value ?? '').replace(/[&<>"']/g, c => ({
  '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;',
}[c]));
export const icon = (name, cls = '') => `<svg class="ico ${cls}" aria-hidden="true"><use href="#i-${name}"></use></svg>`;
export const disabled = condition => condition ? 'disabled' : '';

export function button(label, action, ico = '', cls = '', attrs = '') {
  return `<button type="button" class="btn ${cls}" data-action="${action}" ${attrs}>${ico ? icon(ico, cls.includes('sm') || cls.includes('xs') ? 'sm' : '') : ''}${esc(label)}</button>`;
}
export function iconButton(action, ico, label, attrs = '', cls = '') {
  return `<button type="button" class="btn icon ${cls}" data-action="${action}" aria-label="${esc(label)}" title="${esc(label)}" ${attrs}>${icon(ico, cls.includes('sm') || cls.includes('xs') ? 'sm' : '')}</button>`;
}

function profiles(s) {
  const available = s.capabilities?.capture_profiles || {};
  return ['eco', 'balanced', 'realtime'].filter(key => available[key]).map(key => [key, available[key]]);
}

function metric(s, d, name, digits = 1) {
  const value = s.metrics[d?.id]?.[name];
  return typeof value === 'number' && Number.isFinite(value) ? value.toFixed(digits) : '—';
}

function browserMetric(s, key, digits = 1) {
  const value = s.previewStats[key];
  return s.previewActive && (key !== 'fps' || s.previewStats.fpsKnown !== false) &&
    Number.isFinite(value) ? value.toFixed(digits) : '—';
}

export function renderTopNav(s) {
  const online = s.devices.filter(d => d.online).length;
  const nav = [
    ['devices', 'phone', '设备', online],
    ['scripts', 'code', '脚本库', s.snapshot.scripts.length],
    ['templates', 'img', '模板库', s.templates.length || null],
    ['diagnostics', 'pulse', '诊断', null],
  ];
  $('primaryNav').innerHTML = nav.map(([id, ico, label, count]) =>
    `<button type="button" class="nav-link ${s.section === id ? 'active' : ''}" data-section="${id}" aria-current="${s.section === id ? 'page' : 'false'}" ${disabled(!s.authorized)}>${icon(ico, 'sm')}<span>${label}</span>${count !== null && s.authorized ? `<span class="nav-cnt mono">${count}</span>` : ''}</button>`
  ).join('');

  const pill = $('serviceStatus');
  if (pill) {
    pill.className = 'status-pill' + (s.connected ? '' : ' offline');
    pill.innerHTML = `<span class="dot ${s.connected ? 'pulse' : 'off'}"></span>${s.connected ? '服务在线' : s.authorized ? '连接中断' : '等待连接'}`;
  }
  if ($('accessBadge')) $('accessBadge').textContent = s.authorized ? (s.tokenAuth ? '令牌授权' : '本机控制') : '';
  if ($('logoutButton')) $('logoutButton').hidden = !s.authorized || !s.tokenAuth;
  document.querySelectorAll('.topbar [data-action="connect"], .topbar [data-action="settings"]').forEach(el => {
    el.disabled = !s.authorized || !s.connected || !!s.busy;
  });
}

export function renderDeviceSubbar(s) {
  const cur = device(s);
  const excluded = s.connected ? excludedTransportsLabel(s.snapshot.excluded_transports) : '';
  const anyRunning = s.devices.some(d => d.running);
  const gDis = disabled(!s.connected || !!s.busy);
  return s.devices.map(d => {
    const landscape = (d.session?.frame_width || 0) > (d.session?.frame_height || 0);
    return `<button type="button" class="dev-chip ${s.deviceMode === 'single' && d.id === cur?.id ? 'active' : ''}" data-device="${esc(d.id)}"><span class="dot ${d.running ? 'pulse' : d.online && d.session?.activity_state !== 'suspended' ? '' : 'off'}"></span><span>${esc(d.name)}</span>${landscape ? '<span class="badge">横屏</span>' : ''}${d.running ? '<span class="badge accent">运行</span>' : ''}</button>`;
  }).join('') +
  (s.devices.length ? '<span class="sep"></span>' : '') +
  `<button type="button" class="dev-chip ${s.deviceMode === 'fleet' ? 'active' : ''}" data-action="device-mode" data-value="fleet">${icon('grid', 'sm')}全部设备 (${s.devices.length})</button>` +
  `<div class="spacer"></div>` +
  (excluded ? `<span class="badge warn" title="未确认显示能力的 ADB 传输已自动过滤">${esc(excluded)}</span>` : '') +
  button('扫描', 'scan', 'refresh', 'xs ghost', gDis) +
  button('全部停止', 'stop-all', 'stop', 'xs danger', disabled(!s.connected || !!s.busy || !anyRunning));
}

export function renderStageTopBar(s, d) {
  if (!d) return '';
  const ok = d.online && !!d.session;
  const preview = previewChoice(s, d);
  const visible = ok && preview.mode !== 'off';
  if (s.templateMode) {
    return `<div class="ttl-pill"><strong>冻结源帧 · 框选保存至全局模板库</strong><div class="ttl-bar"><div class="ttl-fill" id="ttlFill" style="width:100%"></div></div><span class="mono" id="ttlText">01:55</span></div><div class="spacer"></div>${button('退出裁切 (Esc)', 'template-mode', 'close', 'sm', disabled(!!s.busy))}`;
  }
  return `<div class="seg" aria-label="预览模式">${[['off', '关闭'], ['five', '5 秒'], ['live', '实时']].map(([v, label]) =>
    `<button type="button" class="${preview.mode === v ? 'active' : ''}" data-action="preview-mode" data-value="${v}" ${disabled(!ok || !!s.busy)}>${label}</button>`
  ).join('')}</div>` +
  (preview.mode === 'live' ? `<select class="input sm" aria-label="实时预览传输和帧率" data-change="preview-fps" ${disabled(!ok || !!s.busy)}><option value="auto" ${preview.transport === 'auto' ? 'selected' : ''}>H264 直传</option>${fpsChoices.map(f => `<option value="${f}" ${preview.transport === 'jpeg' && preview.fps === f ? 'selected' : ''}>JPEG ${f} FPS</option>`).join('')}</select>` : '') +
  `<span class="mono sub trunc" id="streamStatusText" style="font-size:11.5px"></span><div class="spacer"></div>` +
  `<button id="matchOverlayToggle" type="button" class="btn sm ${s.showMatches && visible && d.running ? 'ok' : ''}" data-action="toggle-matches" aria-pressed="${!!s.showMatches}" ${disabled(!visible || !d.running || !s.connected)}>匹配框</button>` +
  `<button type="button" class="btn sm ${s.showRoi ? 'roi' : ''}" data-action="toggle-roi" ${disabled(!visible || !s.connected)} title="显示本机已学习的 ROI 位置记忆区域">ROI${s.roiEntries.length ? ' · ' + s.roiEntries.length : ''}</button>` +
  iconButton('refresh-frame', 'refresh', '刷新画面', disabled(!visible || !s.connected), 'sm') +
  iconButton('toggle-panel', 'sidebar', s.panelCollapsed ? '展开右侧本机栏' : '收起右侧栏（全宽大屏）', '', 'sm' + (s.panelCollapsed ? ' active' : ''));
}

export function renderStageBottomBar(s, d) {
  if (!d) return '';
  const ok = d.online && !!d.session;
  const locked = d.running && ok;
  const visible = ok && previewChoice(s, d).mode !== 'off';
  const canInput = able(s, d) && ok && !s.templateMode && !s.eyedropper;
  const requested = d.session?.requested_screen_power;
  return iconButton('back', 'back', '返回', disabled(!canInput), 'sm') +
    iconButton('home', 'home', '主页', disabled(!canInput), 'sm') +
    iconButton('recent', 'recent', '最近任务', disabled(!canInput), 'sm') +
    iconButton('rotate', 'rotate', locked ? '脚本运行中锁定旋转' : '旋转设备', disabled(!canInput || locked), 'sm') +
    iconButton('vol-up', 'vol-up', '音量 +', disabled(!canInput), 'sm') +
    iconButton('vol-down', 'vol-down', '音量 -', disabled(!canInput), 'sm') +
    button('文字', 'toggle-text', 'kbd', 'sm' + (s.textOpen ? ' active' : ''), disabled(!canInput)) +
    button(requested === false ? '亮屏' : '息屏', 'screen', 'power', 'sm' + (requested === false ? ' warn' : ''), `data-on="${requested === false}" ${disabled(!able(s, d) || !ok)}`) +
    `<span class="sep" style="background:rgba(255,255,255,0.14)"></span>` +
    button('取色', 'toggle-eyedropper', 'dropper', 'sm' + (s.eyedropper ? ' active' : ''), disabled(!visible || !s.connected || s.templateMode)) +
    button(s.templateMode ? '取消裁切' : '框选模板', 'template-mode', 'crop', 'sm' + (s.templateMode ? ' active' : ''), disabled(!visible || !s.connected || !!s.busy));
}

export function logRowsHtml(s, limit = 40, filter = 'all', deviceId = null) {
  const rows = s.logs
    .filter(l => (filter === 'all' || l.kind === filter) && (!deviceId || !l.deviceId || l.deviceId === deviceId))
    .slice(0, limit);
  if (!rows.length) return `<div class="muted" style="text-align:center;padding:24px;font-size:12px">暂无事件记录</div>`;
  return rows.map(l => {
    const cls = l.kind === '提示' ? 'warn' : l.kind === '脚本' ? 'ok' : l.kind === '系统' ? '' : 'accent';
    return `<div class="log-row"><span class="mono muted">${esc(l.time)}</span><span class="badge ${cls}" style="justify-content:center">${esc(l.kind)}</span><div class="log-msg">${esc(l.msg)}${!deviceId && l.name ? ` <span class="muted" style="font-size:10.5px">${esc(l.name)}</span>` : ''}</div></div>`;
  }).join('');
}

export function renderDevicePanel(s, d) {
  if (!d) return '';
  if (s.templateMode) {
    const r = s.cropRect;
    const w = r ? r.x2 - r.x1 : 0, h = r ? r.y2 - r.y1 : 0;
    const hasRect = !!r && w >= 4 && h >= 4;
    return `<div class="panel-block">
      <div class="block-head"><span class="block-title">裁切并保存至全局模板库</span><span class="badge ok">PNG 无损</span></div>
      <div class="crop-preview">${hasRect ? '<canvas id="cropMini" width="1" height="1"></canvas>' : '<span class="muted" style="font-size:12px">请在左侧冻结画面拖动框选</span>'}</div>
      <div class="mono sub" style="display:flex;justify-content:space-between;font-size:11.5px"><span>选区像素</span><strong id="cropDimText">${hasRect ? `${w} × ${h} px` : '未框选'}</strong></div>
      ${hasRect ? `<div class="crop-grid mono">
        <div><label class="field-label">X1 (左)</label><input class="input sm" type="number" data-crop-coord="x1" value="${r.x1}"></div>
        <div><label class="field-label">Y1 (上)</label><input class="input sm" type="number" data-crop-coord="y1" value="${r.y1}"></div>
        <div><label class="field-label">X2 (右)</label><input class="input sm" type="number" data-crop-coord="x2" value="${r.x2}"></div>
        <div><label class="field-label">Y2 (下)</label><input class="input sm" type="number" data-crop-coord="y2" value="${r.y2}"></div>
      </div>` : ''}
      <div>
        <label class="field-label" for="cropPathInput">模板相对路径（保存至 templates/）</label>
        <input id="cropPathInput" class="input sm mono" maxlength="240" autocomplete="off" value="${esc(s.cropPath || 'new-template.png')}">
      </div>
      ${s.cropError ? `<div style="color:var(--danger);font-size:11.5px">${esc(s.cropError)}</div>` : ''}
      <div style="display:flex;gap:7px">
        ${button('取消', 'template-mode', '', 'sm', disabled(!!s.busy))}
        ${button(s.cropOverwrite ? '覆盖保存' : '保存模板', 'save-crop', 'check', 'sm accent grow', disabled(!hasRect || !!s.busy))}
        ${button('保存并测', 'save-crop-test', 'bolt', 'sm ok', disabled(!hasRect || !!s.busy))}
      </div>
    </div>`;
  }

  const c = capture(s, d);
  const ok = d.online && !!d.session;
  const locked = d.running && ok;
  const name = scriptChoice(s, d);
  const names = [...s.snapshot.scripts];
  if (d.running && name && !names.includes(name)) names.unshift(name);
  const devLogsCount = s.logs.filter(l => !l.deviceId || l.deviceId === d.id).length;

  return `<div class="panel-block">
    <div class="block-head">
      <span class="block-title">本机脚本运行</span>
      <button type="button" class="link-btn" data-action="goto-script-editor" data-script="${esc(name)}" ${disabled(!name)}>去脚本库编辑 ↗</button>
    </div>
    <div style="display:flex;gap:7px">
      <select class="input sm mono grow" aria-label="选择本机运行脚本" data-change="device-script" ${disabled(!able(s, d) || d.running || !names.length)}>
        ${names.map(n => `<option value="${esc(n)}" ${n === name ? 'selected' : ''}>${esc(n)}</option>`).join('') || '<option value="">暂无命名脚本</option>'}
      </select>
      ${button(locked ? '停止' : '运行', 'script-toggle', locked ? 'stop' : 'play', 'sm ' + (locked ? 'danger' : 'accent'), `data-running="${locked}" ${disabled(!able(s, d) || (!locked && !name))}`)}
    </div>
    ${d.run?.stalled ? `<div class="callout warn">⚠ 检测到脚本回调疑似卡顿，请检查日志或模板耗时。</div>` : ''}
    ${d.run?.error ? `<div class="callout warn">${esc(d.run.error)}</div>` : ''}
    <div class="mono sub" style="display:flex;justify-content:space-between;font-size:11.5px">
      <span>解码 <b data-live="decoded">${metric(s, d, 'decoded_fps')}</b></span>
      <span>脚本 <b data-live="script-fps">${metric(s, d, 'script_fps')}</b> FPS</span>
      <span>P95 <b data-live="script-p95">${metric(s, d, 'script_p95_ms')}</b>ms</span>
    </div>
  </div>

  <div class="panel-block">
    <div class="block-head">
      <span class="block-title">本机采集档位</span>
      <span class="badge ${locked ? 'warn' : ''}">${locked ? '运行锁定' : c.script_size_override ? '脚本指定尺寸' : esc(scriptSize(s, name))}</span>
    </div>
    <div class="profile-seg">
      ${profiles(s).map(([key, p]) => `<button type="button" class="${d.profile === key ? 'active' : ''}" data-action="capture-profile" data-value="${esc(key)}" ${disabled(!able(s, d) || d.running)}>${esc(profileName(key))}<small class="mono">${p.short_edge ? p.short_edge + 'P' : '原机'}·${p.max_fps}</small></button>`).join('')}
    </div>
    <div style="display:flex;align-items:center;justify-content:space-between;font-size:11.5px">
      <span class="sub trunc" title="${esc(d.serial)}">${esc(d.transport)} · ${esc(d.serial)}</span>
      ${button(d.session ? '停止采集' : '启动采集', 'session', d.session ? 'stop' : 'play', 'xs ghost', disabled(!able(s, d)))}
    </div>
  </div>

  <div class="panel-tabs">
    <button type="button" class="p-tab ${s.panelTab === 'logs' ? 'active' : ''}" data-action="panel-tab" data-value="logs">本机日志 (${devLogsCount})</button>
    <button type="button" class="p-tab ${s.panelTab === 'roi' ? 'active' : ''}" data-action="panel-tab" data-value="roi">ROI 与快测 (${s.roiEntries.length})</button>
  </div>

  <div class="panel-scroll" id="devPanelScroll">
    ${s.panelTab === 'logs' ? `
      <div data-log-scope="${esc(d.id)}">${logRowsHtml(s, 30, 'all', d.id)}</div>
    ` : `
      <div class="block-head">
        <span class="block-title">在本机实时画面测试模板</span>
        <button type="button" class="link-btn" data-section="templates">模板库 ↗</button>
      </div>
      <div style="display:flex;gap:6px">
        <select class="input sm mono grow" id="quickTestTpl" ${disabled(!ok || !s.templates.length)}>
          ${s.templates.map(t => `<option value="${esc(t.path)}">${esc(t.path)}</option>`).join('') || '<option value="">暂无模板（可先框选）</option>'}
        </select>
        ${button('测一下', 'quick-test-template', 'bolt', 'sm ok', disabled(!ok || !s.templates.length || !!s.busy))}
      </div>

      <div class="block-head" style="margin-top:8px">
        <span class="block-title">本机 ROI 位置记忆（${esc(name || '未选脚本')}）</span>
        ${s.roiEntries.length ? button('全部重置', 'reset-roi-all', 'trash', 'xs ghost', disabled(!able(s, d) || !name)) : `<span class="badge roi">0</span>`}
      </div>
      ${s.roiLoading ? '<div class="muted" style="font-size:12px">读取 ROI 状态中…</div>' :
        s.roiEntries.length ? s.roiEntries.map(roi => `
          <div class="roi-box">
            <div class="grow">
              <div class="mono trunc" style="font-size:11.5px;font-weight:650" title="${esc(roi.template)}">${esc(roi.name)}</div>
              <div class="mono muted" style="font-size:10.5px">(${roi.roi[0]},${roi.roi[1]}) → (${roi.roi[2]},${roi.roi[3]}) · ${roi.frame_width}×${roi.frame_height}</div>
            </div>
            ${button('重置', 'reset-roi', '', 'xs', `data-identity="${esc(roi.identity)}" ${disabled(!able(s, d))}`)}
          </div>`).join('') :
        '<div class="muted" style="text-align:center;padding:18px;font-size:12px">本机在此脚本下暂无已锁定的 ROI 状态。目标连续命中 3 次后会自动学习锁定。</div>'}
    `}
  </div>`;
}

function renderFleet(s) {
  const anyOnline = s.devices.some(d => d.online);
  const selected = scriptChoice(s, device(s));
  return `<div class="page-scroll"><div class="page-inner">
    <div class="page-head">
      <div><h2>全部在线设备（${s.devices.length} 台）</h2><p>点击任意卡片进入单机主舞台；缩略图默认关闭以保持零带宽消耗。</p></div>
      <div style="display:flex;gap:8px;flex-wrap:wrap;align-items:center">
        ${button('5 秒缩略图：' + (s.fleetThumbs ? '开' : '关'), 'toggle-fleet-thumbs', 'eye', 'sm' + (s.fleetThumbs ? ' ok' : ''), disabled(!s.connected || !anyOnline))}
        ${s.snapshot.scripts.length ? `<select class="input sm mono" style="width:auto" id="fleetBatchScript">${s.snapshot.scripts.map(n => `<option value="${esc(n)}" ${n === selected ? 'selected' : ''}>${esc(n)}</option>`).join('')}</select>${button('批量运行', 'run-all', 'play', 'sm accent', disabled(!s.connected || !!s.busy || !anyOnline))}` : ''}
      </div>
    </div>
    <div class="fleet-grid">
      ${s.devices.map(d => {
        const landscape = (d.session?.frame_width || 0) > (d.session?.frame_height || 0);
        const requested = d.session?.requested_screen_power;
        return `<article class="card">
          <div style="display:flex;align-items:center;justify-content:space-between;gap:8px">
            <div style="display:flex;align-items:center;gap:8px;min-width:0">
              <span class="dot ${d.running ? 'pulse' : d.online && d.session?.activity_state !== 'suspended' ? '' : 'off'}"></span>
              <strong class="trunc">${esc(d.name)}</strong>
            </div>
            <span class="badge">${esc(d.transport)} · ${landscape ? '横屏' : '竖屏'}</span>
          </div>
          <div class="fleet-thumb" data-device="${esc(d.id)}">
            ${s.fleetThumbs && d.session
              ? `<img data-fleet-thumb="${esc(d.id)}" alt="${esc(d.name)}" hidden><span class="muted" data-fleet-placeholder style="font-size:12px">正在拉取 5 秒预览…</span>`
              : `<span class="muted" style="font-size:12px">${d.session ? '零预览消耗 · 点击进入主舞台' : '未建立采集会话'}</span>`}
            ${requested === false ? '<span class="badge warn" style="position:absolute;top:8px;right:8px">已息屏</span>' : ''}
          </div>
          <div style="display:flex;justify-content:space-between;align-items:center;font-size:12px;gap:8px">
            <span class="badge ${d.running ? 'accent' : ''}">${d.running ? '▶ ' + esc(d.run?.name || '运行中') : '待机'}</span>
            <span class="mono sub">${metric(s, d, 'decoded_fps')} FPS · P95 ${metric(s, d, 'script_p95_ms')}ms</span>
          </div>
          <div style="display:flex;gap:7px">
            <button type="button" class="btn sm accent grow" data-device="${esc(d.id)}">进入操控</button>
            ${button(d.running ? '停止' : '运行', 'script-toggle', '', 'sm' + (d.running ? ' danger' : ''), `data-id="${esc(d.id)}" data-running="${d.running}" ${disabled(!able(s, d) || (!d.running && !scriptChoice(s, d)))}`)}
            ${iconButton('screen', 'power', requested === false ? '亮屏' : '息屏', `data-id="${esc(d.id)}" data-on="${requested === false}" ${disabled(!able(s, d) || !d.session)}`, 'sm' + (requested === false ? ' warn' : ''))}
          </div>
        </article>`;
      }).join('') || `<div class="center-state"><div><h3>还没有连接设备</h3><p style="margin:6px 0 14px">通过 USB 或无线 ADB 添加 Android 设备。</p>${button('连接设备', 'connect', 'plus', 'accent')}</div></div>`}
    </div>
  </div></div>`;
}

export function renderDevicesShell(s) {
  const d = device(s);
  if (s.deviceMode === 'fleet' || !d) {
    return `<div class="devices-shell"><div class="device-subbar" id="deviceSubbar">${renderDeviceSubbar(s)}</div>${renderFleet(s)}</div>`;
  }
  const ok = d.online && !!d.session;
  const preview = previewChoice(s, d);
  const visible = ok && preview.mode !== 'off';
  const canPoint = s.templateMode || s.eyedropper || able(s, d);
  const frame = d.session && (s.frameInfo?.sessionId === d.session.session_id ? s.frameInfo : null);
  const w = frame?.width || d.session?.frame_width;
  const h = frame?.height || d.session?.frame_height;
  const orientation = w && h ? (w > h ? '横屏' : '竖屏') : '';
  const requested = d.session?.requested_screen_power;

  return `<div class="devices-shell" id="deviceWorkspace" data-mounted-device="${esc(d.id)}" data-session="${esc(d.session?.session_id)}">
    <div class="device-subbar" id="deviceSubbar">${renderDeviceSubbar(s)}</div>
    <div class="device-workspace ${s.panelCollapsed ? 'collapsed' : ''}" id="deviceSplit">
      <section class="hero-stage">
        <div class="stage-bar" id="stageTopBar">${renderStageTopBar(s, d)}</div>
        <div class="canvas-area">
          <div class="screen-wrap" id="screenWrap">
            <canvas id="deviceCanvas" class="${canPoint ? 'interactive' : ''}" width="1" height="1" aria-label="完整设备画面" hidden></canvas>
            <video id="deviceVideo" class="${canPoint ? 'interactive' : ''}" muted autoplay playsinline disablepictureinpicture aria-label="完整设备直传画面" hidden></video>
            <svg id="roiOverlay" class="overlay-svg roi-overlay" aria-hidden="true" preserveAspectRatio="none" hidden></svg>
            <svg id="matchOverlay" class="overlay-svg match-overlay" aria-hidden="true" preserveAspectRatio="none" hidden></svg>
            <svg id="gestureOverlay" class="overlay-svg gesture-overlay" aria-hidden="true" preserveAspectRatio="none" hidden></svg>
            <div class="stage-empty" id="stageLoading" ${visible ? '' : 'hidden'}>
              ${icon('phone', 'lg')}
              <h3 id="stageLoadingTitle">正在获取画面</h3>
              <p id="stageLoadingText">等待当前采集会话的最新帧。</p>
            </div>
            <div class="stage-empty" id="stageOffNotice" ${visible ? 'hidden' : ''}>
              ${icon(d.session ? 'eye-off' : 'phone', 'lg')}
              <h3>${d.session ? 'Web 预览已关闭' : d.online ? '未建立采集会话' : '设备离线'}</h3>
              <p>${d.session ? '当前零预览带宽消耗，设备上的脚本会话不受影响。' : d.online ? '启动采集会话后即可实时查看与操控。' : '请检查 USB/无线连接及 ADB 授权。'}</p>
              ${button(d.session ? '打开实时预览' : d.online ? '启动采集' : '重新连接', d.session ? 'enable-preview' : d.online ? 'session' : 'reconnect', d.session ? 'eye' : 'play', 'sm accent', disabled(!s.connected || !!s.busy))}
            </div>
            <span class="badge warn stage-badge offscreen" id="offscreenBadge" ${requested === false && visible ? '' : 'hidden'}>实体息屏 · 镜像独立</span>
          </div>
          <div class="stage-caption mono">
            <span class="swatch" id="coordSwatch" hidden></span>
            <span id="frameSize">${w && h ? `${w} × ${h} (${orientation})` : '—'}</span>
            <span>·</span>
            <span id="coordinates">X — Y —</span>
            <span id="matchOverlayStatus" class="sub" hidden></span>
          </div>
        </div>
        <div class="stage-bar bottom" id="stageBottomBar">${renderStageBottomBar(s, d)}</div>
        <div class="text-pop" id="textPop" ${s.textOpen ? '' : 'hidden'}>
          <div style="display:flex;justify-content:space-between;align-items:center">
            <strong style="font-size:12px">发送文字到 ${esc(d.name)}</strong>
            <span class="mono muted" style="font-size:10.5px">Enter 发送 · Esc 关闭</span>
          </div>
          <input id="quickTextInput" class="input sm" maxlength="4096" placeholder="输入要发送的文本内容…" autocomplete="off">
          <div style="display:flex;justify-content:flex-end;gap:6px">
            ${button('取消', 'toggle-text', '', 'xs ghost')}
            ${button('发送', 'quick-text-submit', 'kbd', 'xs accent')}
          </div>
        </div>
      </section>
      <aside class="dev-panel" id="devPanel">${renderDevicePanel(s, d)}</aside>
    </div>
  </div>`;
}

export function renderScriptsView(s) {
  const names = s.snapshot.scripts;
  const current = names.includes(s.selectedScript) ? s.selectedScript : (names[0] || '');
  const ed = s.scriptEditor;
  const dirty = ed.name === current && ed.source !== ed.savedSource;
  const runningDevs = s.devices.filter(d => d.running && d.run?.name === current);
  const meta = s.scriptDetails.get(current);
  const lineCount = Math.max(1, (ed.source || '').split('\n').length);
  const lineNumbers = Array.from({length: lineCount}, (_, i) => i + 1).join('\n');

  return `<div class="scripts-split" id="scriptsView">
    <aside class="scripts-list" id="scriptsList">
      <div style="display:flex;align-items:center;justify-content:space-between;margin-bottom:4px">
        <strong style="font-size:12.5px">全局命名脚本</strong>
        <span class="badge">scripts/</span>
      </div>
      ${!s.snapshot.script_catalog_available ? '<div class="callout warn">脚本目录暂不可读取，请检查服务配置。</div>' : ''}
      ${names.map(name => {
        const cnt = s.devices.filter(d => d.running && d.run?.name === name).length;
        return `<button type="button" class="script-item ${name === current ? 'active' : ''}" data-action="select-script" data-script="${esc(name)}">
          <div style="display:flex;align-items:center;justify-content:space-between;gap:6px">
            <strong class="mono trunc">${esc(name)}</strong>
            ${cnt ? `<span class="badge ok">${cnt} 台运行</span>` : ''}
          </div>
          <span class="muted" style="font-size:11px">${esc(scriptSize(s, name))}</span>
        </button>`;
      }).join('') || '<div class="muted" style="padding:18px;text-align:center">scripts/ 下暂无命名脚本</div>'}
    </aside>

    <section class="scripts-editor-col">
      ${current ? `
        <div class="page-head">
          <div>
            <h2><span class="mono">scripts/${esc(current)}/script.lua</span><span class="badge warn">全局共享 · 修改影响所有使用此脚本的设备</span><span id="scriptDirty" class="badge accent" ${dirty ? '' : 'hidden'}>未保存</span></h2>
            <p>${ed.writable ? '本机模式可直接编辑保存；声明式尺寸覆盖仅影响几何，帧率仍跟随设备档位。' : '当前为只读模式（局域网访问默认禁用源码写入以保障安全）。'}</p>
          </div>
          <div style="display:flex;gap:8px;align-items:center;flex-wrap:wrap">
            ${ed.writable ? button('保存脚本', 'save-script-source', 'check', 'sm ok', disabled(!dirty || !!s.busy || ed.loading)) : '<span class="badge">只读保护</span>'}
            <select class="input sm" id="scriptRunTarget" style="width:auto" ${disabled(!s.devices.some(d => d.online))}>
              ${s.devices.filter(d => d.online).map(d => `<option value="${esc(d.id)}">运行于：${esc(d.name)}</option>`).join('')}
              ${s.devices.some(d => d.online) ? '<option value="__all__">运行于：全部在线设备</option>' : '<option value="">无在线设备</option>'}
            </select>
            ${button('运行', 'run-script-target', 'play', 'sm accent', disabled(!s.connected || !!s.busy || !s.devices.some(d => d.online)))}
          </div>
        </div>
        ${ed.error ? `<div class="callout warn">${esc(ed.error)}</div>` : ''}
        <div class="editor-shell">
          <pre class="line-nums mono" id="libLineNums">${lineNumbers}</pre>
          <textarea class="code-ta" id="libCodeTa" wrap="off" spellcheck="false" ${ed.writable && ed.name === current ? '' : 'readonly'} placeholder="${ed.loading ? '正在读取源码…' : ''}">${esc(ed.name === current ? ed.source : '')}</textarea>
        </div>
        <div class="card" style="padding:11px 15px;flex-direction:row;align-items:center;justify-content:space-between;flex-wrap:wrap">
          <div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap">
            <strong style="font-size:12px">正在运行此脚本的设备：</strong>
            ${runningDevs.map(d => `<button type="button" class="btn xs ok" data-device="${esc(d.id)}">${esc(d.name)} (${metric(s, d, 'script_fps')} FPS) ↗</button>`).join('') || '<span class="muted">当前无设备运行此脚本</span>'}
          </div>
          <span class="badge">${esc(meta?.capture_size ? '-- @capture_size ' + meta.capture_size : '尺寸跟随采集档位')}</span>
        </div>
      ` : '<div class="center-state">在左侧选择一个命名脚本查看或运行</div>'}
    </section>
  </div>`;
}

export function renderTemplatesView(s) {
  const list = filteredTemplates(s);
  const folders = templateFolders(s.templates);
  const pages = Math.max(1, Math.ceil(list.length / templatePageSize));
  const page = Math.min(s.templatePage, pages - 1);
  const items = list.slice(page * templatePageSize, (page + 1) * templatePageSize);
  const onlineWithSession = s.devices.filter(d => d.online && d.session);
  const targetId = onlineWithSession.some(d => d.id === s.tplTestTarget) ? s.tplTestTarget : (onlineWithSession[0]?.id || '');

  return `<div class="page-scroll"><div class="page-inner">
    <div class="page-head">
      <div>
        <h2>全局模板库 <span class="badge">templates/ 共享目录</span></h2>
        <p>所有脚本与设备共用此目录；可选择任意在线设备实时测试模板置信度与耗时。</p>
      </div>
      <div style="display:flex;gap:8px;align-items:center;flex-wrap:wrap">
        <select class="input sm" data-change="tpl-test-target" style="width:auto" ${disabled(!onlineWithSession.length)}>
          ${onlineWithSession.map(d => `<option value="${esc(d.id)}" ${d.id === targetId ? 'selected' : ''}>测试设备：${esc(d.name)}</option>`).join('') || '<option value="">无活跃采集设备</option>'}
        </select>
        ${button('刷新', 'refresh-templates', 'refresh', 'sm', disabled(!s.connected || s.templateLoading))}
        ${button('去设备框选新模板 ↗', 'template-from-view', 'crop', 'sm accent', disabled(!s.connected || !onlineWithSession.length))}
      </div>
    </div>

    <div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap">
      <button type="button" class="btn xs ${s.tplFolder === 'all' ? 'accent' : ''}" data-action="tpl-folder" data-value="all">全部 (${s.templates.length})</button>
      ${folders.map(([folder, cnt]) => `<button type="button" class="btn xs ${s.tplFolder === folder ? 'accent' : ''}" data-action="tpl-folder" data-value="${esc(folder)}">${esc(folder)}/ (${cnt})</button>`).join('')}
      <div class="spacer"></div>
      <input id="templateSearch" class="input sm" style="width:220px" placeholder="搜索模板名称或路径…" value="${esc(s.searchTemplates)}" aria-label="搜索模板">
    </div>

    ${s.templateTruncated ? '<div class="callout warn">模板目录条目已达展示上限，请使用子目录或搜索缩小范围。</div>' : ''}

    <div class="tpl-grid">
      ${items.map(t => `<article class="card" style="padding:12px">
        <div class="tpl-thumb" data-action="template-view" data-template="${esc(t.path)}" style="cursor:pointer">
          <img data-template-thumb="${esc(t.path)}" alt="${esc(t.path)}" hidden>
          <span class="muted" data-thumb-placeholder style="font-size:11.5px">加载缩略图…</span>
        </div>
        <div>
          <div class="mono trunc" style="font-weight:650;font-size:12px" title="${esc(t.path)}">${esc(t.path)}</div>
          <div class="mono muted" style="font-size:11px">${t.width} × ${t.height} px · ${(t.bytes / 1024).toFixed(1)} KiB</div>
        </div>
        <div style="display:flex;gap:6px">
          ${button('测匹配', 'test-template-global', 'bolt', 'xs ok grow', `data-template="${esc(t.path)}" ${disabled(!targetId || !!s.busy)}`)}
          ${iconButton('copy-lua-tpl', 'copy', '复制 frame:find(...) 代码', `data-template="${esc(t.path)}"`, 'xs')}
          ${iconButton('template-view', 'eye', '查看大图与下载', `data-template="${esc(t.path)}"`, 'xs')}
          ${iconButton('template-delete', 'trash', '删除模板', `data-template="${esc(t.path)}" ${disabled(!s.connected || !!s.busy)}`, 'xs ghost')}
        </div>
      </article>`).join('')}
    </div>
    ${!items.length && !s.templateLoading ? '<div class="center-state" style="padding:40px">没有符合条件的模板</div>' : ''}
    ${pages > 1 ? `<div class="pagination">${button('上一页', 'template-page', 'back', 'sm', `data-value="${page - 1}" ${disabled(page === 0)}`)}<span class="mono muted">${page + 1} / ${pages}</span>${button('下一页', 'template-page', '', 'sm', `data-value="${page + 1}" ${disabled(page + 1 >= pages)}`)}</div>` : ''}
  </div></div>`;
}

function metricBarsHtml(s, kind) {
  return s.devices.filter(d => d.online).map(d => {
    const m = s.metrics[d.id], c = capture(s, d);
    const raw = kind === 'fps' ? m?.decoded_fps : m?.script_p95_ms;
    const scale = kind === 'fps' ? (c.max_fps || 60) : (1000 / (c.max_fps || 15));
    const ratio = Number.isFinite(raw) ? Math.min(100, Math.max(0, raw / scale * 100)) : 0;
    return `<div class="bar-row"><span class="trunc">${esc(d.name)}</span><div class="bar-track"><div class="bar-fill ${kind === 'fps' ? '' : 'accent'}" style="width:${ratio}%"></div></div><b class="mono" style="text-align:right">${Number.isFinite(raw) ? raw.toFixed(1) + (kind === 'fps' ? ' FPS' : ' ms') : '—'}</b></div>`;
  }).join('') || '<div class="muted" style="font-size:12px">暂无在线设备</div>';
}

function metricsTableHtml(s) {
  return s.devices.map(d => {
    const m = s.metrics[d.id], session = d.session;
    const errors = m ? m.video_packet_errors + m.video_decode_errors : null;
    const label = session ? activityNames[m?.activity_state || session.activity_state] || '活跃' : d.online ? '无会话' : '离线';
    const orient = session ? (session.frame_width > session.frame_height ? '横屏' : '竖屏') : '—';
    return `<tr>
      <td><strong>${esc(d.name)}</strong></td>
      <td><span class="badge ${session && label !== '已挂起' ? 'ok' : ''}">${esc(label)}</span></td>
      <td class="mono">${session ? `${orient} · ${session.frame_width}×${session.frame_height}` : '—'}</td>
      <td class="mono">${metric(s, d, 'source_fps')} / ${metric(s, d, 'decoded_fps')} / ${metric(s, d, 'script_fps')}</td>
      <td class="mono">${metric(s, d, 'script_p50_ms')} / ${metric(s, d, 'script_p95_ms')} ms</td>
      <td class="mono">${metric(s, d, 'direct_preview_clients', 0)} / ${metric(s, d, 'preview_leases', 0)}</td>
      <td class="mono">${metric(s, d, 'dropped_script_frames', 0)}</td>
      <td class="mono" style="color:${errors ? 'var(--danger)' : 'var(--ok)'}">${errors ?? '—'}</td>
      <td class="mono">${metric(s, d, 'input_batches', 0)} / ${metric(s, d, 'input_failures', 0)}</td>
    </tr>`;
  }).join('') || '<tr><td colspan="9" class="muted" style="text-align:center;padding:20px">暂无设备</td></tr>';
}

export function renderDiagnosticsView(s) {
  const va = s.capabilities?.vision_acceleration;
  const gpuLabel = !va ? '未读取' : va.gpu === 'available' ? 'GPU 已就绪' : va.gpu === 'unavailable' ? '仅 CPU' : '待首次探测';
  const gpuCls = va?.gpu === 'available' ? 'ok' : '';
  return `<div class="page-scroll"><div class="page-inner">
    <div class="page-head">
      <div><h2>全局诊断与遥测</h2><p>服务级性能指标、原生视觉计算加速诊断与全设备事件日志。</p></div>
      ${button('刷新指标', 'refresh-metrics', 'refresh', 'sm', disabled(!s.connected))}
    </div>
    <div class="kpi-4 mono">
      <div class="card"><div class="muted" style="font-size:11.5px">在线确认设备</div><div class="kpi-num">${s.devices.filter(d => d.online).length} <small style="font-size:12px">台</small></div></div>
      <div class="card"><div class="muted" style="font-size:11.5px">运行中脚本</div><div class="kpi-num" style="color:var(--accent)">${s.devices.filter(d => d.running).length} <small style="font-size:12px">个</small></div></div>
      <div class="card"><div class="muted" style="font-size:11.5px">浏览器实测预览带宽</div><div class="kpi-num" data-live="preview-bandwidth">${s.previewStats.mbps.toFixed(2)} <small style="font-size:12px">Mbps</small></div></div>
      <div class="card" style="${va?.gpu === 'available' ? 'border-color:var(--ok-border)' : ''}">
        <div class="muted" style="font-size:11.5px;display:flex;align-items:center;gap:5px">${icon('cpu', 'sm')}CV 加速后端 (${esc(va?.mode || 'auto')})</div>
        <div style="margin-top:6px;display:flex;align-items:center;gap:6px;flex-wrap:wrap">
          <span class="badge ${gpuCls}">${esc(gpuLabel)}</span>
          ${va ? `<span class="sub" style="font-size:11px">GPU ${va.gpu_coarse_maps} · CPU ${va.cpu_coarse_maps} · 回退 ${va.fallbacks}</span>` : ''}
        </div>
      </div>
    </div>

    <div class="wide-2">
      <div class="card"><strong>各设备解码 FPS（相对采集档位上限）</strong><div id="fpsBars">${metricBarsHtml(s, 'fps')}</div></div>
      <div class="card"><strong>脚本处理耗时 P95（相对帧间隔预算）</strong><div id="scriptBars">${metricBarsHtml(s, 'script')}</div></div>
    </div>

    <div class="card">
      <strong>设备详细指标</strong>
      <div class="table-wrap"><table class="tbl"><thead><tr><th>设备</th><th>活动态</th><th>方向 / 分辨率</th><th>接收 / 解码 / 脚本 FPS</th><th>脚本 P50 / P95</th><th>直传 / WS 订阅</th><th>脚本丢帧</th><th>视频错误</th><th>输入 / 失败</th></tr></thead><tbody id="metricsTable">${metricsTableHtml(s)}</tbody></table></div>
    </div>

    <div class="card">
      <div style="display:flex;align-items:center;justify-content:space-between;gap:10px;flex-wrap:wrap">
        <strong>全局实时事件流</strong>
        <div style="display:flex;gap:8px;align-items:center">
          <select class="input sm" style="width:auto" data-change="log-filter">${[['all', '全部'], ['脚本', '脚本'], ['操作', '操作'], ['系统', '系统'], ['提示', '提示']].map(([v, l]) => `<option value="${v}" ${s.logFilter === v ? 'selected' : ''}>${l}</option>`).join('')}</select>
          ${button('清空本页日志', 'clear-logs', 'trash', 'xs ghost')}
        </div>
      </div>
      <div data-log-scope="global">${logRowsHtml(s, 80, s.logFilter, null)}</div>
    </div>
  </div></div>`;
}

export function renderPage(s) {
  return ({
    devices: renderDevicesShell,
    scripts: renderScriptsView,
    templates: renderTemplatesView,
    diagnostics: renderDiagnosticsView,
  }[s.section] || renderDevicesShell)(s);
}

const liveCache = new WeakMap();
function patchHtml(node, html) {
  if (!node || liveCache.get(node) === html) return;
  node.innerHTML = html;
  liveCache.set(node, html);
}

export function updateLive(s) {
  const d = device(s);
  const values = {
    'preview-bandwidth': `${s.previewStats.mbps.toFixed(2)} <small style="font-size:12px">Mbps</small>`,
    decoded: metric(s, d, 'decoded_fps'),
    'script-fps': metric(s, d, 'script_fps'),
    'script-p95': metric(s, d, 'script_p95_ms'),
  };
  for (const node of document.querySelectorAll('[data-live]')) {
    const val = values[node.dataset.live];
    if (val !== undefined) patchHtml(node, val);
  }
  if ($('fpsBars')) patchHtml($('fpsBars'), metricBarsHtml(s, 'fps'));
  if ($('scriptBars')) patchHtml($('scriptBars'), metricBarsHtml(s, 'script'));
  if ($('metricsTable')) patchHtml($('metricsTable'), metricsTableHtml(s));
}

export function updateLogs(s) {
  for (const node of document.querySelectorAll('[data-log-scope]')) {
    const scope = node.dataset.logScope;
    if (scope === 'global') node.innerHTML = logRowsHtml(s, 80, s.logFilter, null);
    else node.innerHTML = logRowsHtml(s, 30, 'all', scope);
  }
}
