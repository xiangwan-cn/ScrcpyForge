// Pure view helpers for the approved dark Web console. All values originate
// from the daemon or this browser's measured preview and local preferences.
export const $ = id => document.getElementById(id);
export const esc = value => String(value ?? '').replace(/[&<>"']/g, c => ({
  '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;',
}[c]));
export const icon = (name, cls = '') => `<svg class="icon ${cls}" aria-hidden="true"><use href="#i-${name}"></use></svg>`;
export const disabled = condition => condition ? 'disabled' : '';
export const navItems = [
  ['devices', 'device', '设备工作台'],
  ['scripts', 'script', '脚本管理'],
  ['templates', 'template', '模板管理'],
  ['performance', 'chart', '性能与日志'],
  ['settings', 'settings', '设置'],
];
const profileNames = {eco: '节能', balanced: '均衡', realtime: '实时'};
export const profileName = profile => profileNames[profile] || profile || '—';
function profiles(s) {
  const available = s.capabilities?.capture_profiles || {};
  return ['eco', 'balanced', 'realtime'].filter(key => available[key]).map(key => [key, available[key]]);
}
const activityNames = {active: '活跃', idle_grace: '空闲等待', suspended: '已挂起'};
export const fpsChoices = [2, 5, 10, 15, 30];
export const templatePageSize = 24;

export function device(s, id = s.selected) {
  return s.devices.find(d => d.id === id);
}
export function previewChoice(s, d) {
  return s.previewChoices.get(d.id) || {mode: s.settings.listPreview, fps: s.settings.focusFPS, transport: s.settings.transport};
}
export function scriptChoice(s, d) {
  if (!d) return s.snapshot.scripts[0] || '';
  if (d.running) return d.run?.name || '';
  const picked = s.scriptChoices.get(d.id);
  return picked && s.snapshot.scripts.includes(picked) ? picked :
    d.run?.name && s.snapshot.scripts.includes(d.run.name) ? d.run.name : s.snapshot.scripts[0] || '';
}
export function capture(s, d) {
  return d?.session?.capture || s.capabilities?.capture_profiles?.[d?.profile] || {};
}
export function targetFPS(s, d) {
  const p = previewChoice(s, d);
  return p.mode === 'off' ? 0 : p.mode === 'five' ? 0.2 :
    Math.min(p.fps, capture(s, d).max_fps || p.fps);
}
export function able(s, d) {
  return s.authorized && s.connected && !s.busy && d?.online;
}
export function scriptSize(s, name) {
  const meta = s.scriptDetails.get(name);
  if (meta?.invalid) return '声明读取失败';
  if (!meta) return '查看脚本声明';
  if (!meta.capture_size) return '跟随采集档位';
  if (meta.capture_size === 'native') return '原机分辨率';
  const [edge, value] = meta.capture_size.split('=');
  return `${edge === 'short_edge' ? '短边' : '长边'} ${value}P`;
}
function scriptHeader(s, name) {
  const meta = s.scriptDetails.get(name);
  if (meta?.invalid) return '声明读取失败，请查看详情';
  if (!meta) return '读取脚本详情以查看尺寸声明';
  return meta.capture_size ? '-- @capture_size ' + meta.capture_size : '-- 尺寸跟随采集档位';
}

export function button(label, action, ico = '', cls = '', attrs = '') {
  return `<button type="button" class="btn ${cls}" data-action="${action}" ${attrs}>${ico ? icon(ico) : ''}${esc(label)}</button>`;
}
export function iconButton(action, ico, label, attrs = '', cls = '') {
  return `<button type="button" class="btn icon-only ${cls}" data-action="${action}" aria-label="${esc(label)}" title="${esc(label)}" ${attrs}>${icon(ico)}</button>`;
}
export function tag(text, kind = '') {
  return `<span class="tag ${kind}">${esc(text)}</span>`;
}
export function status(text, offline = false) {
  return `<span class="status-pill ${offline ? 'offline' : ''}"><span class="dot ${offline ? 'off' : ''}"></span>${esc(text)}</span>`;
}
export function panel(title, ico, body, actions = '') {
  return `<section class="panel"><div class="panel-header"><h3 class="panel-title">${icon(ico)}${esc(title)}</h3>${actions ? `<div class="panel-actions">${actions}</div>` : ''}</div><div class="panel-body">${body}</div></section>`;
}
export function head(label, title, desc, actions = '') {
  return `<div class="page-head"><div><div class="eyebrow">${esc(label)}</div><h1>${esc(title)}</h1><p>${esc(desc)}</p></div><div class="head-actions">${actions}</div></div>`;
}
function empty(message) { return `<div class="empty-inline">${esc(message)}</div>`; }

export function logRows(s, limit = 8, filter = 'all') {
  const rows = s.logs.filter(l => filter === 'all' || l.kind === filter).slice(0, limit);
  if (!rows.length) return empty('暂无事件记录');
  return `<div class="log-list">${rows.map(l =>
    `<div class="log-row"><span class="log-time">${esc(l.time)}</span><span class="log-type ${l.kind === '提示' ? 'warn' : l.kind === '系统' ? 'info' : ''}">${esc(l.kind)}</span><div class="log-message grow">${esc(l.msg)}<small>${esc(l.name)}</small></div></div>`
  ).join('')}</div>`;
}

export function renderNav(s) {
  document.querySelector('.topbar-title').textContent = navItems.find(item => item[0] === s.view)?.[2] || '设备工作台';
  const online = s.devices.filter(d => d.online).length;
  const running = s.devices.filter(d => d.running).length;
  $('nav').innerHTML = navItems.map(([id, i, label]) =>
    `<button type="button" class="nav-btn ${s.view === id ? 'selected' : ''}" data-view="${id}" aria-current="${s.view === id ? 'page' : 'false'}" ${disabled(!s.authorized)}>${icon(i)}<span>${label}</span>${id === 'devices' ? `<span class="nav-count">${online}</span>` : id === 'scripts' ? `<span class="nav-count">${running}</span>` : ''}</button>`
  ).join('');
  $('deviceLabel').textContent = `设备 · ${online}/${s.devices.length}`;
  $('deviceList').innerHTML = s.devices.map(d =>
    `<button type="button" class="device-tile ${d.id === s.selected ? 'selected' : ''}" data-device="${esc(d.id)}"><span class="device-tile-icon">${icon('device', 'lg')}</span><span class="grow"><strong>${esc(d.name)}</strong><small>${d.online ? d.running ? '脚本运行中' : d.session ? `${esc(profileName(d.profile))} · ${d.session.capture.max_fps} FPS` : '未采集' : esc(d.state === 'unauthorized' ? '等待授权' : '离线')}</small></span><span class="dot tile-state ${d.online ? '' : 'off'}"></span></button>`
  ).join('') || empty(s.authorized ? '暂无设备' : '请先登录');
  $('serviceStatus').innerHTML = `<span class="dot ${s.connected ? '' : 'off'}"></span>${s.connected ? '服务在线' : s.authorized ? '连接中断' : '等待连接'}`;
  $('accessBadge').textContent = s.authorized ? (s.tokenAuth ? '令牌已授权' : '本机控制') : '';
  $('versionInfo').textContent = `API v2${s.capabilities?.scrcpy_server ? ' · scrcpy ' + s.capabilities.scrcpy_server : ''}`;
  $('logoutButton').hidden = !s.authorized || !s.tokenAuth;
  document.querySelectorAll('.topbar [data-action="connect"], .topbar [data-action="scan"], .sidebar [data-action="scan"]').forEach(el => el.disabled = !s.authorized || !s.connected || !!s.busy);
}

function stat(label, value, desc, i, kind = '', key = '') {
  return `<div class="stat"><div class="grow"><div class="stat-label">${esc(label)}</div><div class="stat-value" ${key ? `data-live="${key}"` : ''}>${value}</div><div class="stat-desc">${esc(desc)}</div></div><div class="stat-icon ${kind}">${icon(i)}</div></div>`;
}
function statRow(s) {
  const online = s.devices.filter(d => d.online).length;
  const running = s.devices.filter(d => d.running).length;
  return `<div class="stats-row">${stat('在线设备', `${online}<small> / ${s.devices.length}</small>`, '物理设备去重', 'device', 'teal')}${stat('正在运行脚本', `${running}<small> 个</small>`, '共用最新采集帧', 'script', 'blue')}${stat('Web 预览设备', `${s.previewActive ? 1 : 0}<small> 台</small>`, '当前浏览器，按需观看', 'eye', '', 'preview-devices')}${stat('Web 预览带宽', `${s.previewStats.mbps.toFixed(2)}<small> Mbps</small>`, '当前浏览器实测 · 5 秒窗口', 'wifi', 'amber', 'preview-bandwidth')}</div>`;
}
function miniMetric(label, value, unit = '', good = false, key = '') {
  return `<div class="metric-mini"><div class="label">${esc(label)}</div><div class="number ${good ? 'good' : ''}" ${key ? `data-live="${key}"` : ''}>${esc(value)}${unit ? ` <small>${esc(unit)}</small>` : ''}</div></div>`;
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
function profilePresets(s, d) {
  return profiles(s).map(([key, p]) =>
    `<button type="button" class="preset ${d.profile === key ? 'selected' : ''}" data-action="capture-profile" data-value="${esc(key)}" ${disabled(!able(s, d) || d.running)}><span class="radio-dot"></span><span class="grow"><strong>${esc(profileName(key))}${s.snapshot.default_capture_profile === key ? ' · 默认' : ''}</strong><small>${p.short_edge ? '短边 ' + p.short_edge + 'P' : '原机分辨率'} · ${(p.bit_rate / 1000000).toFixed(1).replace(/\.0$/, '')} Mbps</small></span><span class="fps">${p.max_fps} FPS</span></button>`
  ).join('');
}
function scriptSelect(s, d, includeId = false) {
  const selected = scriptChoice(s, d);
  const names = [...s.snapshot.scripts];
  if (d?.running && !names.includes(selected)) names.unshift(selected);
  const attr = includeId ? `data-id="${esc(d.id)}"` : '';
  const options = names.map(name => `<option value="${esc(name)}" ${name === selected ? 'selected' : ''}>${esc(name || '未命名运行脚本')}</option>`).join('');
  return `<select class="input" aria-label="选择脚本" data-change="script" ${attr} ${disabled(!able(s, d) || d.running || !names.length)}>${options || '<option value="">暂无命名脚本</option>'}</select>`;
}

function stage(s, d, visible, preview) {
  const c = capture(s, d);
  const frame = d.session && (s.frameInfo?.sessionId === d.session.session_id ? s.frameInfo : null);
  const w = frame?.width || d.session?.frame_width;
  const h = frame?.height || d.session?.frame_height;
  const canPoint = s.templateMode || able(s, d);
  return `<div class="preview-body"><div class="screen-stage ${h > w ? 'portrait' : ''}" id="screenStage">${visible ?
    `<canvas id="deviceCanvas" class="${canPoint ? 'interactive' : ''}" width="1" height="1" aria-label="完整设备画面" hidden></canvas><video id="deviceVideo" class="${canPoint ? 'interactive' : ''}" muted autoplay playsinline disablepictureinpicture aria-label="完整设备直传画面" hidden></video><svg id="matchOverlay" class="match-overlay" aria-hidden="true" preserveAspectRatio="none" hidden></svg><div class="stage-loading" id="stageLoading"><div class="stage-empty"><span class="empty-icon">${icon('screen', 'lg')}</span><h3 id="stageLoadingTitle">正在获取画面</h3><p id="stageLoadingText">等待当前采集会话的最新帧。</p></div></div><span class="stage-badge" id="stageBadge">${s.templateMode ? '冻结源帧 · 框选' : s.previewTransport === 'h264' ? 'H264 · 直传' : 'JPEG · 按需'}</span>${d.session.requested_screen_power === false ? '<span class="stage-badge offscreen">已发送息屏指令 · 镜像独立</span>' : ''}` :
    `<div class="stage-empty"><span class="empty-icon">${icon(d.session ? 'eye-off' : 'device', 'lg')}</span><h3>${d.session ? '预览已关闭' : d.online ? '未开始采集' : '设备离线'}</h3><p>${d.session ? '脚本不受影响，当前不会请求 Web 预览帧。' : d.online ? '启动采集会话后即可获取画面。' : '检查设备连接及 ADB 授权。'}</p>${button(d.session ? '打开预览' : d.online ? '启动采集' : '重新连接', d.session ? 'enable-preview' : d.online ? 'session' : 'reconnect', d.session ? 'eye' : 'play', 'primary sm', disabled(!s.connected || !!s.busy))}</div>`
  }</div><div class="screen-caption"><span><strong id="frameSize">${w && h ? `${w} × ${h}` : '—'}</strong> 原始像素 · 采集 ${c.max_fps || '—'} FPS</span><span id="matchOverlayStatus" class="match-overlay-status" hidden></span><span id="coordinates" class="coordinate">X —　Y —</span></div>${s.templateMode ?
    `<div class="hint-panel">${icon('crop')}${s.snapshotLoading ? '正在冻结源帧…' : '在完整画面上拖动框选；保存使用同一原始帧。'}${button('取消', 'template-mode', '', 'ghost sm', disabled(!!s.busy))}</div>` : d.running ?
    `<div class="hint-panel">${icon('info')}脚本运行中仍可手动点击、滑动、按键与输入文字；手势按顺序执行，不中断脚本。旋转和采集档位变更需先停止脚本。</div>` :
    `<div class="hint-panel">${icon('info')}点击或拖动完整画面即可控制手机。实际坐标按原始像素映射；会话变化时需重新获取画面。</div>`
  }</div>`;
}

function renderDevices(s) {
  const d = device(s);
  const globalDisabled = disabled(!s.connected || !!s.busy);
  const header = head('DEVICE WORKSPACE', '设备工作台', '同一设备只维护一条采集会话，预览和脚本各自按需工作。',
    button('全部停止脚本', 'stop-all', 'stop', 'danger sm', disabled(!s.connected || !!s.busy || !s.devices.some(d => d.running))) +
    button('扫描设备', 'scan', 'refresh', 'sm', globalDisabled));
  if (!d) return header + statRow(s) + panel('设备画面', 'screen',
    `<div class="stage-empty" style="padding:55px 15px"><span class="empty-icon">${icon('device', 'lg')}</span><h3>还没有连接设备</h3><p>通过 USB 或无线 ADB 添加 Android 设备。</p>${button('连接设备', 'connect', 'plus', 'primary', globalDisabled)}</div>`);
  const c = capture(s, d), preview = previewChoice(s, d);
  const ok = d.online && !!d.session, locked = d.running && ok;
  const visible = ok && preview.mode !== 'off';
  const canInput = able(s, d) && ok && !s.templateMode;
  const canSelect = visible && s.connected && !s.busy;
  const name = scriptChoice(s, d), mode = {off: '关闭', five: '每 5 秒', live: '实时'}[preview.mode];
  const requested = d.session?.requested_screen_power;
  const screenLabel = requested === false ? '亮屏' : '息屏';
  const profileLabel = c.script_size_override ? '脚本指定尺寸' : '固定档位';
  const sessionAction = d.online ? 'session' : 'reconnect';
  return header + statRow(s) + `
<div class="device-heading"><div class="large-device-icon">${icon('device', 'lg')}</div><div><h2>${esc(d.name)}</h2><p class="subtle">${esc(d.transport)} · ${esc(d.serial)}</p></div>${status(d.online ? '在线' : d.state === 'unauthorized' ? '等待授权' : '离线', !d.online)}${tag(ok ? '会话已建立' : '无采集会话', ok ? 'teal' : 'neutral')}<div class="device-actions">${button(d.online ? d.session ? '停止采集' : '启动采集' : '重新连接', sessionAction, d.session ? 'stop' : 'play', 'sm', globalDisabled)}${button(screenLabel, 'screen', 'power', 'sm ' + (requested === false ? 'active' : ''), `data-on="${requested === false}" ${disabled(!able(s, d) || !ok)}`)}</div></div>
<div class="workspace ${s.focused ? 'focused' : ''}"><section class="panel preview-panel"><div class="panel-header"><div class="preview-head-info"><h3 class="panel-title">${icon('screen')}设备画面</h3><span id="previewPill" class="tag ${visible ? 'teal' : 'neutral'}">${visible ? `${mode} · ${targetFPS(s, d)} FPS` : '预览停止'}</span></div><div class="preview-tools"><div class="segment" aria-label="预览方式">${[['off', '关闭'], ['five', '5 秒'], ['live', '实时']].map(([v, label]) => `<button type="button" class="${preview.mode === v ? 'selected' : ''}" data-action="preview-mode" data-value="${v}" ${disabled(!ok || !!s.busy)}>${label}</button>`).join('')}</div>${preview.mode === 'live' ? `<select class="input small-input" aria-label="实时预览传输和帧率" data-change="preview-fps" style="width:auto" ${disabled(!ok || !!s.busy)}><option value="auto" ${preview.transport === 'auto' ? 'selected' : ''}>H264 直传（自动）</option>${fpsChoices.map(f => `<option value="${f}" ${preview.transport === 'jpeg' && preview.fps === f ? 'selected' : ''}>JPEG ${f} FPS</option>`).join('')}</select>` : ''}<button id="matchOverlayToggle" type="button" class="btn sm ghost match-toggle" data-action="toggle-matches" aria-pressed="${!!s.showMatches}" ${disabled(!visible || !d.running || !s.connected || s.templateMode)}>${s.showMatches ? '匹配框：开' : '匹配框：关'}</button>${iconButton('focus', s.focused ? 'shrink' : 'expand', s.focused ? '退出专注预览' : '专注预览', '', 'ghost')}</div></div>
<div class="control-bar"><div class="controls-left">${iconButton('back', 'back', '返回', disabled(!canInput))}${iconButton('home', 'home', '主页', disabled(!canInput))}${iconButton('recent', 'recent', '最近任务', disabled(!canInput))}${iconButton('rotate', 'rotate', '旋转设备', disabled(!canInput || locked))}<span class="bar-divider"></span>${button('输入文字', 'text', 'keyboard', '', disabled(!canInput))}</div><div class="controls-right">${button(s.templateMode ? '取消框选' : '框选模板', 'template-mode', 'crop', s.templateMode ? 'active' : '', disabled(!canSelect))}${button('刷新画面', 'refresh-frame', 'refresh', 'ghost', disabled(!canSelect || s.templateMode))}</div></div>
${stage(s, d, visible, preview)}
</section>
<div class="control-stack"><section class="panel"><div class="panel-header"><h3 class="panel-title">${icon('script')}脚本运行</h3><div class="panel-actions">${status(locked ? '运行中' : '已停止', !locked)}</div></div><div class="panel-body"><label class="field-label">当前脚本</label>${scriptSelect(s, d)}<div class="script-meta"><span>尺寸 <b id="scriptSize">${esc(name ? scriptSize(s, name) : '—')}</b></span><span>随采集 <b>${c.max_fps || '—'} FPS</b></span></div><div class="script-action">${button(locked ? '停止脚本' : '运行脚本', 'script-toggle', locked ? 'stop' : 'play', locked ? 'danger' : 'primary', `data-running="${locked}" ${disabled(!able(s, d) || (!locked && !name))}`)}${button('详情', 'script-detail', 'info', '', disabled(!name))}</div>${d.run?.error ? `<div class="hint-panel warn">${icon('warning')}${esc(d.run.error)}</div>` : ''}<div class="pipeline"><span class="pipe-node ${ok ? 'live' : ''}">采集</span>→<span class="pipe-node ${ok && d.session.activity_state !== 'suspended' ? 'live' : ''}">解码</span>→<span class="pipe-node ${locked ? 'live' : ''}">最新帧脚本</span></div></div></section>
<section class="panel"><div class="panel-header"><h3 class="panel-title">${icon('bolt')}采集档位</h3><div class="panel-actions">${tag(locked ? '脚本锁定' : profileLabel, locked ? 'amber' : 'neutral')}</div></div><div class="panel-body"><div class="preset-list">${profilePresets(s, d)}</div><div class="inline-info">${icon(locked ? 'lock' : 'info')} ${locked ? '停止脚本后可切换档位' : '按设备实际宽高比计算，不改变方向'}</div>${c.script_size_override ? `<div class="hint-panel">${icon('script')}采集尺寸由脚本声明确定；帧率仍由档位决定。</div>` : ''}</div></section>
<section class="panel"><div class="panel-header"><h3 class="panel-title">${icon('power')}会话与屏幕</h3></div><div class="panel-body"><div class="detail-row"><div><strong>实体屏幕</strong><p>${requested === null || requested === undefined ? '尚未发送亮屏/息屏指令' : requested ? '已发送亮屏指令' : '已发送息屏指令，镜像独立'}</p></div><div class="screen-power-actions">${button('息屏', 'screen', 'power', 'sm', `data-on="false" ${disabled(!ok || !able(s, d))}`)}${button('亮屏', 'screen', '', 'sm', `data-on="true" ${disabled(!ok || !able(s, d))}`)}</div></div><div class="detail-row"><div><strong>采集会话</strong><p>${ok ? '保持一个采集实例' : '当前未采集'}</p></div>${button(d.session ? '停止' : '启动', 'session', d.session ? 'stop' : 'play', 'sm', disabled(!able(s, d)))}</div><div class="detail-row"><div><strong>预览传输</strong><p id="transportLabel">按当前预览策略选择</p></div>${tag(visible ? '按需请求' : '无需求', visible ? 'teal' : 'neutral')}</div></div></section></div></div>
<div class="lower-grid">${panel('会话指标', 'chart', `<div class="metric-list">${miniMetric('接收码流 FPS', metric(s, d, 'source_fps'), '', true, 'source-fps')}${miniMetric('解码 FPS', metric(s, d, 'decoded_fps'), '', true, 'decoded')}${miniMetric('脚本 FPS', metric(s, d, 'script_fps'), '', true, 'script-fps')}${miniMetric('浏览器播放 FPS', browserMetric(s, 'fps'), '', false, 'browser-fps')}${miniMetric('播放丢帧/s', browserMetric(s, 'droppedFps'), '', false, 'dropped-fps')}${miniMetric('播放缓冲', browserMetric(s, 'bufferMs', 0), 'ms', false, 'buffer-ms')}</div><div class="section-foot">H264 直传复用手机编码，不生成 JPEG；关闭预览后释放全部 Web 视频需求。脚本与其他客户端采集需求保持独立。</div>`, button('详细指标', 'view-performance', 'chart', 'sm ghost'))}${panel('最近事件', 'log', `<div data-log-rows="3">${logRows(s, 3)}</div>`)}</div>`;
}

function renderScripts(s) {
  const d = device(s), selected = scriptChoice(s, d);
  const available = s.connected && !s.busy;
  const names = s.snapshot.scripts;
  return head('SCRIPT MANAGEMENT', '脚本管理', '选择设备运行命名脚本。脚本声明的采集尺寸独立于档位帧率。',
    button('全部运行选中脚本', 'run-all', 'play', 'primary', disabled(!available || !selected || !s.devices.some(x => x.online))) +
    button('停止全部', 'stop-all', 'stop', 'danger', disabled(!available || !s.devices.some(x => x.running)))) +
    `${!s.snapshot.script_catalog_available ? '<div class="hint-panel warn">脚本目录暂不可读取，请检查服务配置。</div>' : ''}<div class="wide-grid">${names.map(name => {
      const active = s.devices.filter(d => d.running && d.run?.name === name).length;
      return `<section class="script-card"><div class="script-card-top"><div class="script-symbol">${icon('script', 'lg')}</div><div class="grow"><h2>${esc(name)}</h2><p class="mono">${esc(name)}/script.lua</p></div>${tag(active ? active + ' 台运行中' : '未运行', active ? 'teal' : 'neutral')}</div><p>使用已保存的命名 Lua 脚本，运行时由 SF 管理采集会话。</p><div class="code">${esc(scriptHeader(s, name))}</div><div class="card-actions">${button('在选中设备运行', 'run-script', 'play', 'primary sm', `data-script="${esc(name)}" ${disabled(!able(s, d) || d.running)}`)}${button('查看信息', 'script-detail', 'info', 'sm', `data-script="${esc(name)}"`)}</div></section>`;
    }).join('')}</div>${!names.length ? empty('未找到命名脚本') : ''}<section class="panel" style="margin-top:15px"><div class="panel-header"><h3 class="panel-title">${icon('device')}设备脚本分配</h3></div><div class="table-wrap"><table class="table"><thead><tr><th>设备</th><th>脚本</th><th>采集档位</th><th>运行状态</th><th>操作</th></tr></thead><tbody>${s.devices.map(d =>
      `<tr><td>${esc(d.name)}</td><td>${scriptSelect(s, d, true)}</td><td>${esc(profileName(d.profile))} · ${capture(s, d).max_fps || '—'} FPS</td><td>${status(d.running ? '运行中' : d.online ? '等待' : '离线', !d.running)}</td><td>${button(d.running ? '停止' : '运行', 'script-toggle', '', d.running ? 'danger sm' : 'sm', `data-id="${esc(d.id)}" data-running="${d.running}" ${disabled(!able(s, d) || (!d.running && !scriptChoice(s, d)))}`)}</td></tr>`
    ).join('')}</tbody></table>${!s.devices.length ? empty('暂无设备') : ''}</div></section>`;
}

export function filteredTemplates(s) {
  const query = s.searchTemplates.toLowerCase();
  return s.templates.filter(t => t.path.toLowerCase().includes(query));
}
function renderTemplates(s) {
  const list = filteredTemplates(s);
  const pages = Math.max(1, Math.ceil(list.length / templatePageSize));
  const page = Math.min(s.templatePage, pages - 1);
  const items = list.slice(page * templatePageSize, (page + 1) * templatePageSize);
  return head('TEMPLATE LIBRARY', '模板管理', '从当前设备完整画面框选区域，预览后保存原始像素模板。',
    button('刷新列表', 'refresh-templates', 'refresh', 'sm', disabled(!s.connected || s.templateLoading)) +
    button('从设备获取模板', 'template-from-view', 'crop', 'primary', disabled(!s.connected || !s.devices.some(d => d.online && d.session)))) +
    `<div class="panel" style="padding:13px;margin-bottom:13px"><div class="searchbar">${icon('search')}<input class="input small-input" id="templateSearch" placeholder="搜索模板名称或路径" value="${esc(s.searchTemplates)}" aria-label="搜索模板"><span class="small muted">${s.templateLoading ? '读取中…' : list.length + ' 个可用模板'}${s.templateTruncated ? '（目录结果已达上限）' : ''}</span></div></div><div class="templates-grid">${items.map(t =>
      `<article class="template-card"><div class="template-thumb"><img data-template-thumb="${esc(t.path)}" alt="${esc(t.path)}" hidden><span class="empty-inline" data-thumb-placeholder>等待图片</span></div><h3 title="${esc(t.path)}">${esc(t.path)}</h3><p class="small muted">${t.width} × ${t.height} px · ${(t.bytes / 1024).toFixed(1)} KiB</p><div class="template-actions">${button('查看', 'template-view', 'eye', 'sm', `data-template="${esc(t.path)}"`)}${iconButton('template-delete', 'trash', '删除模板', `data-template="${esc(t.path)}" ${disabled(!s.connected || !!s.busy)}`, 'ghost')}</div></article>`
    ).join('')}</div>${!items.length && !s.templateLoading ? empty('没有符合条件的模板') : ''}${pages > 1 ? `<div class="template-pagination">${button('上一页', 'template-page', 'back', 'sm', `data-value="${page - 1}" ${disabled(page === 0)}`)}<span class="small muted">${page + 1} / ${pages}</span>${button('下一页', 'template-page', '', 'sm', `data-value="${page + 1}" ${disabled(page + 1 >= pages)}`)}</div>` : ''}<div class="big-note">模板从冻结的原始解码帧裁切。会话 ID、像素尺寸与选区都会被服务端校验；冻结选择最长保留 2 分钟。</div>`;
}

function metricBars(s, kind) {
  return s.devices.filter(d => d.online).map(d => {
    const m = s.metrics[d.id], c = capture(s, d);
    const raw = kind === 'fps' ? m?.decoded_fps : m?.script_p95_ms;
    const scale = kind === 'fps' ? (c.max_fps || 60) : (1000 / (c.max_fps || 15));
    const ratio = Number.isFinite(raw) ? Math.min(100, Math.max(0, raw / scale * 100)) : 0;
    return `<div class="chart-row"><span>${esc(d.name)}</span><div class="bar"><div class="bar-fill ${kind === 'fps' ? '' : 'blue'}" style="width:${ratio}%"></div></div><b>${Number.isFinite(raw) ? raw.toFixed(1) + (kind === 'fps' ? ' FPS' : ' ms') : '—'}</b></div>`;
  }).join('') || empty('暂无会话');
}

function metricTable(s) {
  return s.devices.map(d => {
    const m = s.metrics[d.id], session = d.session;
    const errors = m ? m.video_packet_errors + m.video_decode_errors : null;
    const label = session ? activityNames[m?.activity_state || session.activity_state] || '运行中' : d.online ? '无会话' : '离线';
    return `<tr><td>${esc(d.name)}</td><td>${status(label, !session || label === '已挂起')}</td><td class="mono">${session ? session.frame_width + ' × ' + session.frame_height : '—'}</td><td>${metric(s, d, 'source_fps')} / ${metric(s, d, 'decoded_fps')} / ${metric(s, d, 'script_fps')}</td><td>${metric(s, d, 'preview_fps')} / ${metric(s, d, 'preview_leases', 0)}</td><td>${metric(s, d, 'direct_preview_clients', 0)}</td><td>${metric(s, d, 'dropped_script_frames', 0)}</td><td style="color:${errors ? 'var(--red)' : 'var(--green)'}">${errors ?? '—'}</td><td>${metric(s, d, 'input_batches', 0)} / ${metric(s, d, 'input_failures', 0)}</td></tr>`;
  }).join('');
}
function renderPerformance(s) {
  return head('PERFORMANCE', '性能与日志', '真实会话指标与当前浏览器的预览消耗；离开设备工作台即停止 Web 画面请求。',
    button('刷新指标', 'refresh-metrics', 'refresh', 'sm', disabled(!s.connected))) +
    statRow(s) + `<div class="wide-grid">${panel('各设备解码帧率（实测）', 'cpu', `<div id="fpsBars">${metricBars(s, 'fps')}</div><div class="section-foot">相对于手机采集档位上限。静态画面、无脚本且无预览时帧率可能降至 0。</div>`)}${panel('脚本处理耗时 P95（实测）', 'chart', `<div id="scriptBars">${metricBars(s, 'script')}</div><div class="section-foot">相对于采集帧间隔。脚本处理慢时只取最新帧，不积压旧画面。</div>`)}</div><section class="panel" style="margin-top:14px"><div class="panel-header"><h3 class="panel-title">${icon('chart')}设备详细指标</h3></div><div class="table-wrap"><table class="table"><thead><tr><th>设备</th><th>活动状态</th><th>采集尺寸</th><th>接收 / 解码 / 脚本 FPS</th><th>WS 预览 FPS / 订阅</th><th>H264 直传订阅</th><th>脚本丢帧</th><th>视频错误</th><th>输入 / 失败</th></tr></thead><tbody id="metricsTable">${metricTable(s)}</tbody></table></div><div class="panel-body small muted">Web 直传订阅与服务端解码、PD 的 WS JPEG 订阅独立。带宽为当前浏览器实际接收值，CPU 增量不作模拟推算。</div></section><section class="panel" style="margin-top:14px"><div class="panel-header"><h3 class="panel-title">${icon('log')}操作事件</h3><div class="panel-actions"><select class="input small-input" aria-label="日志类型" data-change="log-filter" style="width:auto">${[['all','全部'],['操作','操作'],['脚本','脚本'],['系统','系统'],['提示','提示']].map(([v,l]) => `<option value="${v}" ${s.logFilter === v ? 'selected' : ''}>${l}</option>`).join('')}</select>${button('清空本页日志', 'clear-logs', 'trash', 'sm ghost')}</div></div><div class="panel-body"><p class="small muted" style="margin-bottom:12px">仅显示本浏览器已连接期间收到的事件，不额外持久化服务端日志。</p><div data-log-rows="80">${logRows(s, 80, s.logFilter)}</div></div></section>`;
}

function renderSettings(s) {
  const draft = s.draftSettings || {...s.settings, defaultProfile: s.snapshot.default_capture_profile};
  return head('SETTINGS', '设置', '预览策略与采集默认值独立配置，不改变运行中的脚本。',
    button('保存设置', 'save-settings', 'check', 'primary', disabled(!s.connected || !!s.busy))) +
    `<div class="settings-grid">${panel('采集默认设置', 'bolt', `<div class="settings-row"><div><strong>默认采集档位</strong><p>服务端持久化。没有独立档位的新会话使用该设置。</p></div><select class="input small-input" aria-label="默认采集档位" data-settings="defaultProfile">${profiles(s).map(([key,p]) => `<option value="${esc(key)}" ${draft.defaultProfile === key ? 'selected' : ''}>${esc(profileName(key))} · ${p.max_fps} FPS</option>`).join('')}</select></div><div class="settings-row"><div><strong>按设备宽高比计算</strong><p>不拉伸、不放大，不用固定机型分辨率。</p></div>${tag('始终启用','teal')}</div><div class="settings-row"><div><strong>脚本尺寸声明</strong><p>声明几何尺寸，FPS 仍跟随档位。</p></div>${tag('支持','teal')}</div>`)}${panel('预览策略', 'eye', `<div class="settings-row"><div><strong>默认预览方式</strong><p>本浏览器首次查看设备时使用的策略。</p></div><select class="input small-input" aria-label="默认预览方式" data-settings="listPreview">${[['off','关闭'],['five','每 5 秒'],['live','实时']].map(([key,label]) => `<option value="${key}" ${draft.listPreview === key ? 'selected' : ''}>${label}</option>`).join('')}</select></div><div class="settings-row"><div><strong>默认控制 FPS</strong><p>不改变手机采集档位或脚本频率。</p></div><select class="input small-input" data-settings="focusFPS" aria-label="默认控制帧率">${fpsChoices.map(f => `<option value="${f}" ${draft.focusFPS === f ? 'selected' : ''}>${f} FPS</option>`).join('')}</select></div><div class="settings-row"><div><strong>后台自动释放预览</strong><p>页面隐藏、切换视图时自动停止请求。</p></div>${tag('始终启用','teal')}</div>`)}${panel('预览传输方案', 'wifi', `<div class="preset-list">${[['auto','自动 · H264 直传优先','实时预览服从采集帧率，低频与不兼容时使用 JPEG'],['jpeg','JPEG · 通用兼容','按所选的 Web 帧率获取共享 JPEG']].map(([value,label,desc]) => `<button type="button" class="preset ${draft.transport === value ? 'selected' : ''}" data-action="transport-policy" data-value="${value}"><span class="radio-dot"></span><span class="grow"><strong>${esc(label)}</strong><small>${esc(desc)}</small></span>${tag(value === 'auto' ? '推荐' : '兼容', value === 'auto' ? 'teal' : 'neutral')}</button>`).join('')}</div><p class="section-foot">直传只是封装手机已有 H264，浏览器负责解码，无需服务端重新编码。单独选择 JPEG FPS 可限制预览帧率；直传不可用时按默认控制 FPS 回退。</p>`)}${panel('局域网与控制权限', 'lock', `<div class="settings-row"><div><strong>Web 访问地址</strong><p>由原服务配置决定，沿用现有端口和域名。</p></div><span class="mono small" style="overflow-wrap:anywhere">${esc(s.health?.web_url || location.origin + '/')}</span></div><div class="settings-row"><div><strong>完整设备控制</strong><p>局域网共享配置令牌；本机沿用原认证规则。</p></div>${tag(s.tokenAuth ? '令牌已授权' : '本机','teal')}</div><div class="security-callout">仅在可信局域网使用。令牌保留在当前页面内存，不写入浏览器永久存储；非可信网络请使用 TLS 和强令牌。</div>`)}</div>`;
}

export function renderPage(s) {
  return ({devices: renderDevices, scripts: renderScripts, templates: renderTemplates, performance: renderPerformance, settings: renderSettings}[s.view] || renderDevices)(s);
}

const liveMarkup = new WeakMap();
function setLiveMarkup(node, value) {
  if (!node || liveMarkup.get(node) === value) return;
  node.innerHTML = value;
  liveMarkup.set(node, value);
}

export function updateLive(s) {
  const d = device(s);
  const values = {
    'preview-devices': `${s.previewActive ? 1 : 0}<small> 台</small>`,
    'preview-bandwidth': `${s.previewStats.mbps.toFixed(2)}<small> Mbps</small>`,
    'preview-mbps': `${s.previewStats.mbps.toFixed(2)} <small>Mbps</small>`,
    decoded: metric(s, d, 'decoded_fps'), 'script-fps': metric(s, d, 'script_fps'),
    'source-fps': metric(s, d, 'source_fps'), 'browser-fps': browserMetric(s, 'fps'),
    'dropped-fps': browserMetric(s, 'droppedFps'),
    'buffer-ms': `${browserMetric(s, 'bufferMs', 0)} <small>ms</small>`,
  };
  for (const node of document.querySelectorAll('[data-live]')) {
    const value = values[node.dataset.live];
    if (value !== undefined) setLiveMarkup(node, value);
  }
  if ($('fpsBars')) setLiveMarkup($('fpsBars'), metricBars(s, 'fps'));
  if ($('scriptBars')) setLiveMarkup($('scriptBars'), metricBars(s, 'script'));
  if ($('metricsTable')) setLiveMarkup($('metricsTable'), metricTable(s));
}

export function updateLogs(s) {
  for (const node of document.querySelectorAll('[data-log-rows]')) {
    node.innerHTML = logRows(s, Number(node.dataset.logRows), s.view === 'performance' ? s.logFilter : 'all');
  }
}
