// Browser console controller. The daemon owns device identity, scripts,
// capture preferences and input; this page owns only its current viewing state.
import {api, devicePath, errorMessage, templatePath, webDevicePath} from './api.js';
import {
  $, able, button, capture, device, disabled, esc, fpsChoices, icon, previewChoice,
  profileName, renderNav, renderPage, scriptChoice, scriptSize, status, tag,
  updateLive, updateLogs,
} from './views.js';
import {Workspace} from './workspace.js';
import {Gallery} from './gallery.js';

const settingsKey = 'scrcpyforge.web.preview.preferences.v1';
function readSettings() {
  let saved;
  try { saved = JSON.parse(localStorage.getItem(settingsKey)); } catch { /* optional preferences */ }
  return {
    listPreview: ['off', 'five', 'live'].includes(saved?.listPreview) ? saved.listPreview : 'five',
    focusFPS: fpsChoices.includes(saved?.focusFPS) ? saved.focusFPS : 10,
    transport: saved?.transport === 'jpeg' ? 'jpeg' : 'auto',
  };
}
const emptySnapshot = () => ({
  devices: [], sessions: [], runs: [], scripts: [],
  script_catalog_available: true, default_capture_profile: 'eco', capture_preferences: {},
});
const s = {
  authorized: false, connected: false, tokenAuth: false,
  snapshot: emptySnapshot(), devices: [], selected: null, capabilities: null,
  health: null, metrics: {}, logs: [], logFilter: 'all',
  view: 'devices', focused: false, busy: '', controlBusy: false,
  settings: readSettings(), draftSettings: null,
  previewChoices: new Map(), scriptChoices: new Map(), scriptDetails: new Map(),
  previewStats: {fps: 0, mbps: 0}, previewActive: false, frameInfo: null,
  previewTransport: 'jpeg', previewFallback: '',
  showMatches: false,
  templateMode: false, snapshotLoading: false,
  templates: [], templateLoading: false, templateTruncated: false, searchTemplates: '', templatePage: 0,
};
let authGeneration = 0, stateEtag = '', stateTimer = 0, stateRequest = null;
let metricsTimer = 0, metricsRequest = null, eventTimer = 0, eventRequest = null;
let renderPending = false, modalGeneration = 0, modalURL = '', modalRequest = null;
let connectTab = 'pair', connectEndpoint = '';
let logTimer = 0;
const metadataRequests = new Map();

function toast(title, detail = '', warning = false) {
  const node = document.createElement('div');
  node.className = 'toast' + (warning ? ' warn' : '');
  node.innerHTML = `${icon(warning ? 'warning' : 'check')}<div><strong>${esc(title)}</strong>${detail ? `<p>${esc(detail)}</p>` : ''}</div>`;
  $('toasts').append(node);
  setTimeout(() => node.remove(), 3600);
  while ($('toasts').children.length > (innerWidth < 650 ? 1 : 3)) $('toasts').firstChild.remove();
}
function log(message, kind = '操作', d = device(s)) {
  s.logs.unshift({
    time: new Date().toLocaleTimeString('zh-CN', {hour12: false}),
    kind, name: d?.name || '系统', msg: String(message).slice(0, 4000),
  });
  s.logs.length = Math.min(s.logs.length, 100);
  if (!logTimer && !document.hidden) {
    logTimer = setTimeout(() => { logTimer = 0; updateLogs(s); }, 180);
  }
}
function reportError(title, error) {
  if (error?.status === 401) { authExpired(); return; }
  const message = errorMessage(error);
  toast(title, message, true);
  log(title + '：' + message, '提示');
}

const workspace = new Workspace(s, {
  render, toast, log, error: reportError, authExpired,
  gestureEnded: () => { if (renderPending) render(); },
  control: sendControl,
});
const gallery = new Gallery(s, render, reportError);

function render(force = false) {
  if (!s.authorized) return;
  // State polls must not interrupt a pointer drag, a native select menu, or
  // a user typing. Metrics and logs update separately without replacing UI.
  if (!force && (workspace.hasGesture || $('content').contains(document.activeElement) &&
      document.activeElement.matches('input, select, textarea'))) {
    renderPending = true;
    return;
  }
  renderPending = false;
  renderNav(s);
  $('content').innerHTML = renderPage(s);
  workspace.mount();
  if (s.view === 'templates') gallery.mount();
  else gallery.clearImages();
  if (s.view === 'devices') ensureScriptDetails(scriptChoice(s, device(s)));
  syncMetrics();
}

function stopBackground() {
  clearTimeout(stateTimer);
  clearTimeout(metricsTimer);
  clearTimeout(eventTimer);
  clearTimeout(logTimer);
  logTimer = 0;
  stateRequest?.controller.abort();
  stateRequest = null;
  metricsRequest?.abort();
  metricsRequest = null;
  eventRequest?.abort();
  eventRequest = null;
  for (const request of metadataRequests.values()) request.controller.abort();
  metadataRequests.clear();
}
function activePage() { return s.authorized && !document.hidden; }

function loginView(message = '', pending = false) {
  s.authorized = false;
  stopBackground();
  workspace.hide();
  gallery.hide();
  closeModal();
  s.connected = false;
  s.tokenAuth = false;
  s.capabilities = null;
  s.health = null;
  s.devices = [];
  s.selected = null;
  s.snapshot = emptySnapshot();
  s.metrics = {};
  s.logs = [];
  s.templates = [];
  s.previewChoices.clear();
  s.scriptChoices.clear();
  s.scriptDetails.clear();
  s.view = 'devices';
  s.focused = false;
  s.busy = '';
  s.controlBusy = false;
  s.showMatches = false;
  s.draftSettings = null;
  s.searchTemplates = '';
  s.templatePage = 0;
  stateEtag = '';
  api.setToken('');
  renderNav(s);
  $('content').innerHTML = `<section class="panel auth-panel"><span class="brand-mark">${icon('lock', 'lg')}</span><h1>ScrcpyForge 控制台</h1><p>输入服务配置中的访问令牌。登录后可管理设备、脚本、预览与模板。</p><form id="loginForm"><div class="form-field"><label class="field-label" for="accessToken">访问令牌</label><input id="accessToken" class="input" type="password" autocomplete="off" maxlength="4096" placeholder="输入访问令牌" ${disabled(pending)}></div><button class="btn primary" type="submit" ${disabled(pending)}>${icon('lock')}${pending ? '正在验证…' : '进入控制台'}</button></form><p class="auth-error" id="authError" role="alert">${esc(message)}</p><p class="small" style="margin-top:16px">本机无需令牌的部署可直接验证。可信局域网访问使用现有配置令牌。</p></section>`;
}
function authExpired() {
  if (!s.authorized) return;
  ++authGeneration;
  loginView('登录已失效，请重新输入令牌。');
}

async function authenticate(token = '') {
  const generation = ++authGeneration;
  api.setToken(token);
  try {
    // Only one authorization attempt on an incorrect token. Do not spend
    // several failed attempts fetching other endpoints in parallel.
    const result = await api.get('/state', {timeout: 10000});
    if (generation !== authGeneration) return;
    const [caps, health] = await Promise.all([api.get('/capabilities'), api.get('/health')]);
    if (generation !== authGeneration) return;
    s.authorized = s.connected = true;
    s.tokenAuth = api.hasToken;
    s.capabilities = caps.data;
    s.health = health.data;
    stateEtag = result.headers.get('etag') || '';
    applySnapshot(result.data);
    log('已连接到 ScrcpyForge', '系统', null);
    render(true);
    scheduleState(1500);
    startEvents();
  } catch (error) {
    if (generation !== authGeneration) return;
    loginView(error.status === 401 && !token ? '' : errorMessage(error));
    $('accessToken')?.focus();
  }
}

function applySnapshot(snapshot) {
  const old = device(s), oldSession = old?.session?.session_id;
  const oldSessions = new Map(s.devices.map(d => [d.id, d.session?.session_id]));
  const sessions = new Map(snapshot.sessions.map(session => [session.device_id, session]));
  s.snapshot = snapshot;
  s.devices = snapshot.devices.map(raw => {
    const id = raw.device_id || raw.serial, session = sessions.get(id);
    const runs = snapshot.runs.filter(run => run.device_id === id && (!session || run.session_id === session.session_id));
    const run = runs.find(run => run.running) || runs.sort((a, b) => b.generation - a.generation)[0];
    return {
      ...raw, id, name: raw.model || raw.product || raw.serial,
      online: raw.state === 'device', session, run,
      running: !!session?.script_active || !!run?.running,
      profile: session?.capture.profile || snapshot.capture_preferences?.[id] || snapshot.default_capture_profile,
      transport: raw.wireless ? '无线 ADB' : 'USB',
    };
  });
  for (const d of s.devices) {
    if (d.running && d.run?.name && snapshot.scripts.includes(d.run.name)) s.scriptChoices.set(d.id, d.run.name);
  }
  if (!device(s)) s.selected = s.devices.find(d => d.online)?.id || s.devices[0]?.id || null;
  const current = device(s);
  if (old?.id !== current?.id || oldSession !== current?.session?.session_id || (old?.online && !current?.online)) {
    workspace.hide();
  }
  // Keep only real service identities; a removed device must not leak UI
  // selections or stale metrics into a later physical device.
  const keys = new Set(s.devices.map(d => d.id));
  for (const key of Object.keys(s.metrics)) {
    if (!keys.has(key) || oldSessions.get(key) !== device(s, key)?.session?.session_id) delete s.metrics[key];
  }
  for (const map of [s.previewChoices, s.scriptChoices]) {
    for (const key of map.keys()) if (!keys.has(key)) map.delete(key);
  }
}

function scheduleState(delay = 1500) {
  clearTimeout(stateTimer);
  if (activePage()) stateTimer = setTimeout(() => refreshState(), delay);
}
function refreshState(force = false) {
  if (!activePage()) return Promise.resolve();
  if (stateRequest && !force) return stateRequest.promise;
  if (stateRequest) stateRequest.controller.abort();
  clearTimeout(stateTimer);
  const controller = new AbortController(), request = {controller};
  stateRequest = request;
  request.promise = (async () => {
    try {
      const result = await api.get('/state', {etag: stateEtag, signal: controller.signal, timeout: 10000});
      if (stateRequest !== request) return;
      const recovered = !s.connected;
      s.connected = true;
      if (result.status !== 304) {
        stateEtag = result.headers.get('etag') || '';
        applySnapshot(result.data);
        render();
      } else if (recovered) render(true);
    } catch (error) {
      if (controller.signal.aborted || stateRequest !== request) return;
      if (error.status === 401) { authExpired(); return; }
      if (s.connected) {
        s.connected = false;
        workspace.hide();
        render(true);
        toast('与服务连接中断', errorMessage(error), true);
      }
    } finally {
      if (stateRequest === request) {
        stateRequest = null;
        scheduleState(s.connected ? 1500 : 5000);
      }
    }
  })();
  return request.promise;
}
function wakeState() {
  if (!stateRequest) scheduleState(80);
}

function wantsMetrics() { return activePage() && s.connected && ['devices', 'performance'].includes(s.view); }
function syncMetrics() {
  if (!wantsMetrics()) {
    clearTimeout(metricsTimer);
    metricsTimer = 0;
    metricsRequest?.abort();
    metricsRequest = null;
    return;
  }
  if (!metricsTimer && !metricsRequest) metricsTimer = setTimeout(refreshMetrics, 0);
}
async function refreshMetrics() {
  clearTimeout(metricsTimer);
  metricsTimer = 0;
  if (!wantsMetrics() || metricsRequest) return;
  const controller = new AbortController();
  metricsRequest = controller;
  try {
    const {data} = await api.get('/metrics', {signal: controller.signal, timeout: 8000});
    if (metricsRequest !== controller) return;
    s.metrics = data;
    workspace.refreshStats();
  } catch (error) {
    if (!controller.signal.aborted && error.status === 401) authExpired();
  } finally {
    if (metricsRequest === controller) {
      metricsRequest = null;
      if (wantsMetrics()) metricsTimer = setTimeout(refreshMetrics, 3000);
    }
  }
}

function startEvents() {
  clearTimeout(eventTimer);
  if (!activePage() || eventRequest) return;
  const controller = new AbortController();
  eventRequest = controller;
  api.events(controller.signal, event => {
    if (eventRequest !== controller) return;
    const run = s.snapshot.runs.find(run => run.run_id === event.run_id);
    const eventDevice = run?.device_id || event.device_id;
    const d = (eventDevice ? device(s, eventDevice) : null) || s.devices.find(d => d.serial === event.serial);
    switch (event.type) {
      case 'script_started':
        log('脚本已启动', '脚本', d || null);
        wakeState();
        break;
      case 'script_stopped':
        log(event.error ? '脚本异常：' + event.error : '脚本已停止', event.error ? '提示' : '脚本', d || null);
        wakeState();
        break;
      case 'script_log':
        log(event.message, '脚本', d || null);
        break;
      case 'session_changed':
      case 'device_snapshot':
        wakeState();
        break;
      case 'events_lagged':
        log('部分高速事件已跳过；设备状态以最新快照为准。', '提示', null);
        wakeState();
        break;
    }
  }).catch(error => {
    if (!controller.signal.aborted && error.status === 401) authExpired();
  }).finally(() => {
    if (eventRequest !== controller) return;
    eventRequest = null;
    if (activePage()) eventTimer = setTimeout(startEvents, 3000);
  });
}

function ensureScriptDetails(name, force = false) {
  if (!name || !activePage()) return Promise.resolve(null);
  if (!force && s.scriptDetails.has(name)) return Promise.resolve(s.scriptDetails.get(name));
  if (metadataRequests.has(name)) return metadataRequests.get(name).promise;
  const controller = new AbortController(), item = {controller};
  metadataRequests.set(name, item);
  item.promise = api.get('/web/scripts/' + encodeURIComponent(name), {signal: controller.signal})
    .then(({data}) => {
      if (metadataRequests.get(name) !== item) return null;
      s.scriptDetails.set(name, data);
      if ($('scriptSize') && scriptChoice(s, device(s)) === name) $('scriptSize').textContent = scriptSize(s, name);
      return data;
    }).catch(error => {
      if (!controller.signal.aborted && error.status === 401) authExpired();
      if (!controller.signal.aborted && s.authorized && metadataRequests.get(name) === item) {
        s.scriptDetails.set(name, {invalid: true});
        if ($('scriptSize') && scriptChoice(s, device(s)) === name) $('scriptSize').textContent = scriptSize(s, name);
      }
      if (force) throw error;
      return null;
    }).finally(() => {
      if (metadataRequests.get(name) === item) metadataRequests.delete(name);
    });
  return item.promise;
}

function navigate(view, id = s.selected) {
  workspace.hide();
  gallery.hide();
  s.view = view;
  s.selected = id;
  s.focused = false;
  if (view === 'settings') s.draftSettings = {...s.settings, defaultProfile: s.snapshot.default_capture_profile};
  else s.draftSettings = null;
  render(true);
  window.scrollTo(0, 0);
  if (view === 'templates') gallery.refresh();
}

function openModal(title, body, footer = button('知道了', 'close-modal', '', 'primary')) {
  modalRequest?.abort();
  modalRequest = null;
  if (modalURL) { URL.revokeObjectURL(modalURL); modalURL = ''; }
  modalGeneration++;
  $('modalTitle').textContent = title;
  $('modalBody').innerHTML = body;
  $('modalFooter').innerHTML = footer;
  if (!$('modal').open) $('modal').showModal();
  return modalGeneration;
}
function closeModal() {
  modalGeneration++;
  modalRequest?.abort();
  modalRequest = null;
  if (modalURL) { URL.revokeObjectURL(modalURL); modalURL = ''; }
  if ($('modal').open) $('modal').close();
}
function confirmAction(title, message, action, attrs = '', danger = true) {
  openModal(title, `<p>${esc(message)}</p>`,
    button('取消', 'close-modal') + button('确认', action, danger ? 'stop' : 'check', danger ? 'danger' : 'primary', attrs));
}

async function operation(label, task, d = null) {
  if (s.busy || !s.connected || !s.authorized) return false;
  const generation = authGeneration;
  s.busy = label;
  render(true);
  try {
    const result = await task();
    if (!s.authorized || generation !== authGeneration) return false;
    await refreshState(true);
    if (!s.authorized || generation !== authGeneration) return false;
    const detail = typeof result === 'string' ? result : result?.message || '';
    const warning = !!result?.warning;
    toast(label, detail, warning);
    log(label + (detail ? '：' + detail : ''), warning ? '提示' : '操作', d);
    return true;
  } catch (error) {
    if (generation === authGeneration) {
      reportError(label + '失败', error);
      // Mutations may have completed before an HTTP timeout. Never replay them.
      await refreshState(true);
    }
    return false;
  } finally {
    if (generation === authGeneration) {
      s.busy = '';
      render(true);
    }
  }
}

async function sendControl(id, sessionId, action, label) {
  const d = device(s, id);
  if (s.controlBusy) {
    toast('控制尚未完成', '本次指令未发送，请等待当前操作结束。', true);
    return false;
  }
  if (!able(s, d) || !d.session || d.session.session_id !== sessionId ||
      (d.running && action.type === 'rotate')) return false;
  const generation = authGeneration;
  s.controlBusy = true;
  try {
    await api.post(webDevicePath(id) + '/control', {session_id: sessionId, ...action}, {timeout: 7000});
    if (!s.authorized || generation !== authGeneration) return false;
    log(label, '操作', d);
    // Direct playback is already live. Do not force a new seek on each
    // successful control request; it can re-decode frames and stall playback.
    if (s.previewTransport !== 'h264') workspace.refresh();
    if (['screen_power', 'rotate'].includes(action.type)) {
      await refreshState(true);
      toast(label, '指令已发送。');
    }
    return true;
  } catch (error) {
    if (generation === authGeneration) {
      reportError('控制指令未完成', error);
      await refreshState(true);
      if (s.previewTransport !== 'h264') workspace.refresh();
    }
    return false;
  } finally { if (generation === authGeneration) s.controlBusy = false; }
}

function scan() {
  return operation('设备扫描完成', async () => {
    const {data} = await api.post('/devices/scan');
    return `发现 ${data.filter(d => d.state === 'device').length} 台已授权设备。`;
  });
}

function openConnect(tab = 'pair', endpoint = '') {
  connectTab = tab;
  connectEndpoint = endpoint;
  const generation = openModal('连接设备',
    `<p>通过 USB 或无线 ADB 连接 Android 设备。无线配对时，请在手机开发者选项中打开无线调试。</p><div class="dialog-tabs">${[['pair','无线配对'],['direct','已配对连接'],['usb','USB 扫描']].map(([value,label]) => button(label, 'connect-tab', '', tab === value ? 'active' : '', `data-value="${value}"`)).join('')}</div>${tab === 'usb' ?
      '<div class="hint-panel">连接 USB 数据线，并在手机上确认 USB 调试授权；点击扫描发现设备。</div>' :
      `${tab === 'pair' ? '<div class="form-field"><label class="field-label">发现的无线配对服务</label><select class="input" id="pairingServices"><option value="">正在查找…</option></select></div>' : ''}<div class="form-field"><label class="field-label" for="connectEndpoint">${tab === 'pair' ? '配对地址和端口' : '连接地址和端口'}</label><input id="connectEndpoint" class="input" placeholder="设备地址:端口" autocomplete="off" value="${esc(endpoint)}"></div>${tab === 'pair' ? '<div class="form-field"><label class="field-label" for="connectCode">六位配对码</label><input id="connectCode" class="input" maxlength="6" inputmode="numeric" autocomplete="off" placeholder="000000"></div>' : ''}`
    }<p id="connectError" style="color:var(--red);margin-top:12px"></p>`,
    button('取消', 'close-modal') + button(tab === 'usb' ? '扫描设备' : tab === 'pair' ? '配对' : '连接', 'connect-submit', 'link', 'primary'));
  if (tab === 'pair') {
    const controller = new AbortController();
    modalRequest = controller;
    api.get('/devices/pairing-services', {signal: controller.signal, timeout: 12000}).then(({data}) => {
      if (modalGeneration !== generation || controller.signal.aborted) return;
      $('pairingServices').innerHTML = '<option value="">手动输入地址</option>' +
        data.map(service => `<option value="${esc(service.endpoint)}">${esc(service.name)} · ${esc(service.endpoint)}</option>`).join('');
    }).catch(error => {
      if (controller.signal.aborted || modalGeneration !== generation) return;
      $('pairingServices').innerHTML = '<option value="">未发现服务，请手动输入</option>';
      if (error.status === 401) authExpired();
    });
  }
}
async function submitConnect() {
  const endpoint = $('connectEndpoint')?.value.trim(), code = $('connectCode')?.value.trim();
  const tab = connectTab;
  if (tab !== 'usb' && (!endpoint || !/^\S+:\d{1,5}$/.test(endpoint))) {
    $('connectError').textContent = '请输入有效的设备地址和端口。'; return;
  }
  if (tab === 'pair' && !/^\d{6}$/.test(code || '')) {
    $('connectError').textContent = '请输入六位配对码。'; return;
  }
  closeModal();
  if (tab === 'usb') { await scan(); return; }
  await operation(tab === 'pair' ? '无线配对完成' : '设备连接完成', async () => {
    const {data} = await api.post(tab === 'pair' ? '/devices/pair' : '/devices/connect',
      tab === 'pair' ? {endpoint, code} : {endpoint}, {timeout: 45000});
    if (tab === 'pair' && !data.connected) return {
      message: '已配对；若设备尚未出现，请使用无线调试页中的连接地址再连接。', warning: true,
    };
    const devices = Array.isArray(data) ? data : data.devices || [];
    return `当前有 ${devices.filter(d => d.state === 'device').length} 台已授权设备。`;
  });
}

async function toggleScript(d, name = scriptChoice(s, d)) {
  if (!able(s, d)) return;
  if (d.running) {
    await operation('已停止脚本', () => api.post('/scripts/devices/' + encodeURIComponent(d.id) + '/stop'), d);
  } else if (name) {
    s.scriptChoices.set(d.id, name);
    await operation('脚本已启动', async () => {
      await api.post('/scripts/run-named', {serial: d.id, name}, {timeout: 45000});
      return name;
    }, d);
  }
}
async function scriptDetail(name) {
  if (!name) return;
  const generation = openModal('脚本信息', '<p>正在读取脚本声明…</p>');
  try {
    const meta = await ensureScriptDetails(name, true);
    if (modalGeneration !== generation || !meta) return;
    $('modalBody').innerHTML = `<div class="script-summary"><div class="script-symbol">${icon('script')}</div><div class="grow"><strong>${esc(name)}</strong><p class="small muted">${esc(name)}/script.lua</p></div></div><div class="detail-row"><div><strong>采集尺寸</strong><p>声明只覆盖几何尺寸，帧率跟随设备档位。</p></div>${tag(scriptSize(s, name), 'teal')}</div><div class="code">${esc(meta.capture_size ? '-- @capture_size ' + meta.capture_size : '-- 未声明，跟随采集档位')}</div>`;
  } catch (error) {
    if (modalGeneration === generation) $('modalBody').textContent = errorMessage(error);
  }
}

async function showTemplate(path) {
  const template = s.templates.find(t => t.path === path);
  if (!template) return;
  const generation = openModal(path, '<p>正在读取模板…</p>');
  const controller = new AbortController();
  modalRequest = controller;
  try {
    const {data} = await api.get(templatePath(path), {format: 'blob', signal: controller.signal});
    if (modalGeneration !== generation || controller.signal.aborted) return;
    modalURL = URL.createObjectURL(data);
    $('modalBody').innerHTML = `<div class="crop-stage" style="height:260px"><img alt="${esc(path)}"></div><p style="margin-top:10px">原始尺寸 ${template.width} × ${template.height} px · ${(template.bytes / 1024).toFixed(1)} KiB</p>`;
    $('modalBody').querySelector('img').src = modalURL;
    const link = document.createElement('a');
    link.className = 'btn';
    link.textContent = '下载 PNG';
    link.href = modalURL;
    link.download = path.split('/').at(-1);
    $('modalFooter').prepend(link);
  } catch (error) {
    if (!controller.signal.aborted && modalGeneration === generation) $('modalBody').textContent = errorMessage(error);
  }
}

const handlers = {
  scan, connect: () => openConnect(),
  'connect-tab': b => openConnect(b.dataset.value, $('connectEndpoint')?.value || connectEndpoint),
  'connect-submit': submitConnect, 'close-modal': closeModal,
  logout: () => { ++authGeneration; loginView('已退出令牌登录。'); },
  session: (_, d) => {
    if (!able(s, d)) return;
    if (d.session && d.running) {
      confirmAction('停止采集', '停止采集也会停止该设备正在运行的脚本，确认继续？', 'session-confirm',
        `data-id="${esc(d.id)}" data-session="${esc(d.session.session_id)}"`);
    } else return sessionChange(d);
  },
  'session-confirm': (b, d) => {
    closeModal();
    if (d?.session?.session_id !== b.dataset.session) return toast('采集会话已变化', '请重新确认设备状态。', true);
    return sessionChange(d);
  },
  reconnect: (_, d) => {
    const endpoint = [d?.serial, ...(d?.aliases || [])].find(value => value && /^\S+:\d{1,5}$/.test(value));
    openConnect(endpoint ? 'direct' : 'usb', endpoint || '');
  },
  'preview-mode': (b, d) => {
    if (!d) return;
    workspace.cancelSelection();
    s.previewChoices.set(d.id, {...previewChoice(s, d), mode: b.dataset.value});
    render(true);
  },
  'enable-preview': (_, d) => {
    s.previewChoices.set(d.id, {mode: 'live', fps: s.settings.focusFPS, transport: s.settings.transport});
    render(true);
  },
  focus: () => { s.focused = !s.focused; render(true); },
  'refresh-frame': () => workspace.refresh(),
  'toggle-matches': () => {
    s.showMatches = !s.showMatches;
    workspace.refreshOverlay();
  },
  'capture-profile': (b, d) => {
    if (!able(s, d) || d.running || b.dataset.value === d.profile && d.session) return;
    workspace.cancelSelection();
    return operation('采集档位已切换', async () => {
      await api.post(devicePath(d.id) + '/capture-profile', {profile: b.dataset.value}, {timeout: 45000});
      return profileName(b.dataset.value);
    }, d);
  },
  'script-toggle': (b, d) => {
    if (!d || d.running !== (b.dataset.running === 'true')) return toast('脚本状态已变化', '请刷新后重试。', true);
    return toggleScript(d);
  },
  'run-script': (b, d) => {
    if (!d || d.running) return toast('当前已有运行脚本', '请先停止后再启动。', true);
    return toggleScript(d, b.dataset.script);
  },
  'script-detail': (b, d) => scriptDetail(b.dataset.script || scriptChoice(s, d)),
  'run-all': (_, d) => {
    const name = scriptChoice(s, d);
    if (!name) return;
    confirmAction('批量运行脚本', `所有在线设备将运行「${name}」；已有脚本可能被替换。确认继续？`,
      'run-all-confirm', `data-script="${esc(name)}"`, false);
  },
  'run-all-confirm': b => {
    closeModal();
    return operation('批量运行完成', async () => {
      const {data} = await api.post('/scripts/run-all', {name: b.dataset.script}, {timeout: 120000});
      const failures = Object.entries(data.failed || {});
      return {message: `已启动 ${data.run_ids.length} 台${failures.length ? '；失败 ' + failures.map(([id, reason]) => id + ': ' + reason).join('；') : ''}`, warning: failures.length > 0};
    });
  },
  'stop-all': () => confirmAction('停止全部脚本', '停止所有设备的运行脚本，保留设备采集会话。', 'stop-all-confirm'),
  'stop-all-confirm': () => { closeModal(); return operation('已停止全部脚本', () => api.post('/scripts/stop-all')); },
  screen: (b, d) => sendControl(d.id, d.session?.session_id, {type: 'screen_power', on: b.dataset.on === 'true'}, b.dataset.on === 'true' ? '亮屏' : '息屏'),
  back: (_, d) => sendControl(d.id, d.session?.session_id, {type: 'back'}, '返回'),
  home: (_, d) => sendControl(d.id, d.session?.session_id, {type: 'home'}, '主页'),
  recent: (_, d) => sendControl(d.id, d.session?.session_id, {type: 'recent'}, '最近任务'),
  rotate: (_, d) => sendControl(d.id, d.session?.session_id, {type: 'rotate'}, '旋转设备'),
  text: (_, d) => {
    if (!able(s, d) || !d.session) return;
    openModal('输入文字', '<p>文字将通过 scrcpy 发送到当前设备的输入焦点；支持范围取决于 Android 的键盘映射。</p><div class="form-field"><label class="field-label" for="controlText">文本内容</label><textarea id="controlText" class="input" rows="4" maxlength="4096" placeholder="输入文字"></textarea></div>',
      button('取消', 'close-modal') + button('发送文字', 'text-submit', 'keyboard', 'primary', `data-id="${esc(d.id)}" data-session="${esc(d.session.session_id)}"`));
    $('controlText').focus();
  },
  'text-submit': async (b, d) => {
    const value = $('controlText').value;
    if (!value || new TextEncoder().encode(value).length > 4096) {
      toast('请输入不超过 4096 字节的文字', '', true); return;
    }
    if (await sendControl(d.id, b.dataset.session, {type: 'text', value}, '发送文字')) closeModal();
  },
  'template-mode': () => workspace.toggleSelection(),
  'template-from-view': () => {
    const d = device(s)?.session && device(s).online ? device(s) : s.devices.find(d => d.online && d.session);
    if (!d) return;
    navigate('devices', d.id);
    return workspace.captureSelection();
  },
  'save-crop': () => workspace.saveCrop(),
  'cancel-crop': () => workspace.cancelCrop(),
  'refresh-templates': () => gallery.refresh(),
  'template-page': b => { s.templatePage = Math.max(0, Number(b.dataset.value) || 0); render(true); },
  'template-view': b => showTemplate(b.dataset.template),
  'template-delete': b => confirmAction('删除模板', `永久删除模板「${b.dataset.template}」？如有脚本依赖该文件，可能影响识别。`, 'template-delete-confirm', `data-template="${esc(b.dataset.template)}"`),
  'template-delete-confirm': async b => {
    closeModal();
    if (await operation('模板已删除', async () => {
      await api.delete('/web/templates?path=' + encodeURIComponent(b.dataset.template));
      return b.dataset.template;
    })) await gallery.refresh();
  },
  'view-performance': () => navigate('performance'),
  'refresh-metrics': refreshMetrics,
  'clear-logs': () => { s.logs = []; updateLogs(s); toast('本页日志已清空'); },
  'transport-policy': b => {
    s.draftSettings ||= {...s.settings, defaultProfile: s.snapshot.default_capture_profile};
    s.draftSettings.transport = b.dataset.value === 'jpeg' ? 'jpeg' : 'auto';
    render(true);
  },
  'save-settings': () => {
    const draft = s.draftSettings;
    if (!draft) return;
    return operation('设置已保存', async () => {
      if (draft.defaultProfileDirty && draft.defaultProfile !== s.snapshot.default_capture_profile) {
        await api.post('/web/default-capture-profile', {profile: draft.defaultProfile});
      }
      s.settings = {listPreview: draft.listPreview, focusFPS: draft.focusFPS, transport: draft.transport};
      try { localStorage.setItem(settingsKey, JSON.stringify(s.settings)); } catch { /* page-only fallback */ }
      s.draftSettings = null;
      return '默认采集档位由服务保存，预览偏好由本浏览器保存。';
    });
  },
};

function sessionChange(d) {
  if (!able(s, d)) return;
  workspace.cancelSelection();
  return operation(d.session ? '采集已停止' : '采集已启动', () =>
    api.post(devicePath(d.id) + (d.session ? '/stop' : '/start'), d.session ? undefined : {}, {timeout: 45000}), d);
}

document.addEventListener('submit', event => {
  if (event.target.id !== 'loginForm') return;
  event.preventDefault();
  const token = $('accessToken').value;
  if (token && !/^[\x21-\x7e]+$/.test(token)) { $('authError').textContent = '请输入配置中的有效令牌。'; return; }
  $('accessToken').value = '';
  loginView('', true);
  authenticate(token);
});

document.addEventListener('click', event => {
  const target = event.target.closest('button');
  if (!target || target.disabled || !s.authorized) return;
  if (target.dataset.view) { navigate(target.dataset.view); return; }
  if (target.dataset.device) { navigate('devices', target.dataset.device); return; }
  const handler = handlers[target.dataset.action];
  if (!handler) return;
  const d = device(s, target.dataset.id || s.selected);
  Promise.resolve().then(() => handler(target, d)).catch(error => reportError('操作未完成', error));
});

document.addEventListener('change', event => {
  const el = event.target;
  if (!s.authorized) return;
  const d = device(s, el.dataset.id || s.selected);
  if (el.id === 'pairingServices') {
    if (el.value) $('connectEndpoint').value = el.value;
    return;
  }
  if (el.dataset.settings) {
    const key = el.dataset.settings;
    s.draftSettings ||= {...s.settings, defaultProfile: s.snapshot.default_capture_profile};
    s.draftSettings[key] = key === 'focusFPS' ? Number(el.value) : el.value;
    if (key === 'defaultProfile') s.draftSettings.defaultProfileDirty = true;
    return;
  }
  if (el.dataset.change === 'preview-fps' && d) {
    s.previewChoices.set(d.id, el.value === 'auto' ?
      {...previewChoice(s, d), transport: 'auto'} :
      {...previewChoice(s, d), transport: 'jpeg', fps: Number(el.value)});
    render(true);
  } else if (el.dataset.change === 'script' && d) {
    s.scriptChoices.set(d.id, el.value);
    render(true);
  } else if (el.dataset.change === 'log-filter') {
    s.logFilter = el.value;
    updateLogs(s);
  }
});
document.addEventListener('input', event => {
  if (event.target.id !== 'templateSearch') return;
  s.searchTemplates = event.target.value;
  s.templatePage = 0;
  const start = event.target.selectionStart, end = event.target.selectionEnd;
  render(true);
  $('templateSearch').focus();
  $('templateSearch').setSelectionRange(start, end);
});
document.addEventListener('focusout', () => {
  if (renderPending) setTimeout(() => render(), 0);
});
$('modal').addEventListener('cancel', event => { event.preventDefault(); closeModal(); });
$('cropModal').addEventListener('cancel', event => {
  event.preventDefault();
  if (!s.busy) workspace.cancelCrop();
});
document.addEventListener('visibilitychange', () => {
  if (document.hidden) {
    stopBackground();
    workspace.hide();
    gallery.hide();
  } else if (s.authorized) {
    refreshState(true).then(() => { render(true); if (s.view === 'templates') gallery.refresh(); });
    startEvents();
  }
});
window.addEventListener('pagehide', () => {
  stopBackground();
  workspace.hide();
  gallery.hide();
});
window.addEventListener('pageshow', event => {
  if (event.persisted && s.authorized) { refreshState(true); startEvents(); }
});

renderNav(s);
authenticate();
