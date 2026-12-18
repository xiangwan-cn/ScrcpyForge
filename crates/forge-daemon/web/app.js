// ScrcpyForge Web Console v5 controller.
// Clear scope separation: Devices (single/fleet) vs Global Scripts, Templates & Diagnostics.
// Persistent video/canvas stage with fine-grained patching (no full-page innerHTML nuking).
import {api, devicePath, errorMessage, templatePath, webDevicePath} from './api.js';
import {
  able, applyAppearance, createInitialState, device, emptySnapshot, previewChoice,
  profileName, scriptChoice, settingsKey, themeKey,
} from './store.js';
import {
  $, button, esc, icon, renderDevicePanel, renderDeviceSubbar, renderPage,
  renderStageBottomBar, renderStageTopBar, renderTopNav, updateLive, updateLogs,
} from './views.js';
import {Workspace} from './workspace.js';
import {FleetThumbs, Gallery} from './gallery.js';

const s = createInitialState();

let authGeneration = 0, stateEtag = '', stateTimer = 0, stateRequest = null;
let metricsTimer = 0, metricsRequest = null, eventTimer = 0, eventRequest = null;
let roiRequest = null, scriptCatalogRequest = null, scriptSourceRequest = null;
let renderPending = false, modalGeneration = 0, modalURL = '', modalRequest = null;
let connectTab = 'pair', connectEndpoint = '', logTimer = 0;

function toast(title, detail = '', warning = false) {
  const node = document.createElement('div');
  node.className = 'toast' + (warning ? ' warn' : '');
  node.innerHTML = `${icon(warning ? 'warning' : 'check', 'sm')}<div><strong>${esc(title)}</strong>${detail ? `<p>${esc(detail)}</p>` : ''}</div>`;
  $('toasts').append(node);
  setTimeout(() => node.remove(), 3400);
  while ($('toasts').children.length > (innerWidth < 650 ? 1 : 3)) $('toasts').firstChild.remove();
}

function log(message, kind = '操作', d = device(s)) {
  s.logs.unshift({
    time: new Date().toLocaleTimeString('zh-CN', {hour12: false}),
    kind,
    deviceId: d?.id || null,
    name: d?.name || '系统',
    msg: String(message).slice(0, 4000),
  });
  s.logs.length = Math.min(s.logs.length, 150);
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
  render,
  renderPanel: patchDevicePanel,
  toast,
  log,
  error: reportError,
  authExpired,
  gestureEnded: () => { if (renderPending) render(); },
  control: sendControl,
  onSavedTemplate: (saved, testAfter) => {
    refreshTemplatesQuiet();
    if (testAfter) setTimeout(() => testTemplateOnDevice(device(s), saved, true), 220);
  },
});
const gallery = new Gallery(s, render, reportError);
const fleetThumbs = new FleetThumbs(s, authExpired);

function patchDevicePanel() {
  const panel = $('devPanel'), d = device(s);
  if (!panel || !d) return;
  if (panel.contains(document.activeElement) && document.activeElement.matches('input, select, textarea')) return;
  panel.innerHTML = renderDevicePanel(s, d);
  if (s.templateMode) workspace.paintCropPreview();
}

function render(force = false) {
  if (!s.authorized) return;
  if (!force && (workspace.hasGesture || ($('appHost').contains(document.activeElement) &&
      document.activeElement.matches('input, select, textarea')))) {
    renderPending = true;
    return;
  }
  renderPending = false;
  renderTopNav(s);

  const d = device(s);
  const mountedWs = $('deviceWorkspace');
  const sameSingleStage = s.section === 'devices' && s.deviceMode === 'single' && d &&
    mountedWs && mountedWs.dataset.mountedDevice === d.id &&
    mountedWs.dataset.session === (d.session?.session_id || '');

  if (sameSingleStage) {
    // Persistent stage fast-path: NEVER destroy <video>/<canvas> during state updates!
    if ($('deviceSubbar')) $('deviceSubbar').innerHTML = renderDeviceSubbar(s);
    if ($('deviceSplit')) $('deviceSplit').classList.toggle('collapsed', s.panelCollapsed);
    if ($('stageTopBar')) $('stageTopBar').innerHTML = renderStageTopBar(s, d);
    if ($('stageBottomBar')) $('stageBottomBar').innerHTML = renderStageBottomBar(s, d);
    const visible = d.online && !!d.session && previewChoice(s, d).mode !== 'off';
    if ($('stageOffNotice')) $('stageOffNotice').hidden = visible;
    if ($('offscreenBadge')) $('offscreenBadge').hidden = !(visible && d.session?.requested_screen_power === false);
    if ($('textPop')) $('textPop').hidden = !s.textOpen;
    patchDevicePanel();
    workspace.configure();
    workspace.refit();
    syncMetrics();
    return;
  }

  // Keep Lua code editor alive on background state polls
  if (!force && s.section === 'scripts' && $('scriptsView') && $('libCodeTa')) {
    return;
  }

  $('appHost').innerHTML = renderPage(s);
  if (s.section === 'devices' && s.deviceMode === 'single' && d) {
    fleetThumbs.stop();
    gallery.clearImages();
    workspace.mount();
  } else {
    workspace.hide();
    if (s.section === 'devices' && s.deviceMode === 'fleet') fleetThumbs.sync();
    else fleetThumbs.stop();
    if (s.section === 'templates') gallery.mount();
    else gallery.clearImages();
  }
  if (s.section === 'scripts') syncEditorLines();
  syncMetrics();
}

function syncEditorLines() {
  const ta = $('libCodeTa'), ln = $('libLineNums');
  if (!ta || !ln) return;
  const count = Math.max(1, ta.value.split('\n').length);
  ln.textContent = Array.from({length: count}, (_, i) => i + 1).join('\n');
  ln.scrollTop = ta.scrollTop;
}

function hasDraft() {
  const ed = s.scriptEditor;
  return ed.writable && ed.source !== ed.savedSource;
}

function stopBackground() {
  clearTimeout(stateTimer);
  clearTimeout(metricsTimer);
  clearTimeout(eventTimer);
  clearTimeout(logTimer);
  logTimer = 0;
  stateRequest?.controller.abort(); stateRequest = null;
  metricsRequest?.abort(); metricsRequest = null;
  eventRequest?.abort(); eventRequest = null;
  roiRequest?.abort(); roiRequest = null;
  scriptCatalogRequest?.abort(); scriptCatalogRequest = null;
  scriptSourceRequest?.abort(); scriptSourceRequest = null;
}

function activePage() { return s.authorized && !document.hidden; }

function loginView(message = '', pending = false) {
  s.authorized = false;
  stopBackground();
  workspace.hide();
  gallery.hide();
  fleetThumbs.stop();
  closeModal();
  Object.assign(s, {
    connected: false, tokenAuth: false, capabilities: null, health: null,
    devices: [], selected: null, snapshot: emptySnapshot(), metrics: {}, logs: [],
    templates: [], roiEntries: [], busy: '', controlBusy: false,
    scriptEditor: createInitialState().scriptEditor, selectedScript: '', scriptCatalog: [],
    section: 'devices', deviceMode: 'single', showMatches: false, showRoi: false,
    eyedropper: false, textOpen: false, templateMode: false,
  });
  s.previewChoices.clear();
  s.scriptChoices.clear();
  s.scriptDetails.clear();
  stateEtag = '';
  api.setToken('');
  renderTopNav(s);
  $('appHost').innerHTML = `<div class="center-state"><section class="auth-card">
    <div class="brand"><div class="brand-mark">SF</div><span class="brand-name">ScrcpyForge</span></div>
    <h1>控制台令牌验证</h1>
    <p>输入服务配置中的访问令牌以管理设备、脚本、模板与诊断指标。</p>
    <form id="loginForm">
      <div class="form-field"><label class="field-label" for="accessToken">访问令牌</label><input id="accessToken" class="input" type="password" autocomplete="off" maxlength="4096" placeholder="输入访问令牌" ${pending ? 'disabled' : ''}></div>
      <button class="btn accent" style="width:100%" type="submit" ${pending ? 'disabled' : ''}>${icon('lock', 'sm')}${pending ? '正在验证…' : '进入控制台'}</button>
    </form>
    <p class="auth-error" id="authError" role="alert">${esc(message)}</p>
    <p class="muted" style="font-size:11.5px;margin-top:8px">令牌仅驻留当前页面内存，绝不写入浏览器永久存储。</p>
  </section></div>`;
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
    refreshScriptCatalog();
    refreshTemplatesQuiet();
  } catch (error) {
    if (generation !== authGeneration) return;
    loginView(error.status === 401 && !token ? '' : errorMessage(error));
    $('accessToken')?.focus();
  }
}

function applySnapshot(snapshot) {
  const old = device(s), oldSession = old?.session?.session_id;
  const oldScript = scriptChoice(s, old);
  const oldSessions = new Map(s.devices.map(d => [d.id, d.session?.session_id]));
  const sessions = new Map(snapshot.sessions.map(session => [session.device_id, session]));
  s.snapshot = snapshot;
  s.devices = snapshot.devices.filter(raw => raw.state === 'device').map(raw => {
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
  if (!s.selectedScript || !snapshot.scripts.includes(s.selectedScript)) s.selectedScript = snapshot.scripts[0] || '';
  const current = device(s);
  if (old?.id !== current?.id || oldSession !== current?.session?.session_id || (old?.online && !current?.online)) {
    workspace.hide();
    refreshRoiState();
  } else if (oldScript !== scriptChoice(s, current)) {
    refreshRoiState();
  }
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
        fleetThumbs.stop();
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

function wakeState() { if (!stateRequest) scheduleState(80); }

function wantsMetrics() {
  return activePage() && s.connected && (s.section === 'devices' || s.section === 'diagnostics');
}

function syncMetrics() {
  if (!wantsMetrics()) {
    clearTimeout(metricsTimer); metricsTimer = 0;
    metricsRequest?.abort(); metricsRequest = null;
    return;
  }
  if (!metricsTimer && !metricsRequest) metricsTimer = setTimeout(refreshMetrics, 0);
}

async function refreshMetrics() {
  clearTimeout(metricsTimer); metricsTimer = 0;
  if (!wantsMetrics() || metricsRequest) return;
  const controller = new AbortController();
  metricsRequest = controller;
  try {
    const {data} = await api.get('/metrics', {signal: controller.signal, timeout: 8000});
    if (metricsRequest !== controller) return;
    s.metrics = data;
    if (s.section === 'devices' && s.deviceMode === 'single') workspace.refreshStats();
    else updateLive(s);
  } catch (error) {
    if (!controller.signal.aborted && error.status === 401) authExpired();
  } finally {
    if (metricsRequest === controller) {
      metricsRequest = null;
      if (wantsMetrics()) metricsTimer = setTimeout(refreshMetrics, 3000);
    }
  }
}

async function refreshScriptCatalog() {
  if (!activePage() || !s.connected) return;
  scriptCatalogRequest?.abort();
  const controller = new AbortController();
  scriptCatalogRequest = controller;
  try {
    const {data} = await api.get('/web/scripts', {signal: controller.signal});
    if (scriptCatalogRequest !== controller) return;
    s.scriptCatalog = data.scripts || [];
    for (const item of s.scriptCatalog) {
      s.scriptDetails.set(item.name, {capture_size: item.capture_size, invalid: !!item.invalid});
    }
    if (s.section === 'scripts') render(true);
    else patchDevicePanel();
  } catch (error) {
    if (!controller.signal.aborted && error.status === 401) authExpired();
  }
}

async function loadScriptSource(name) {
  if (!name || !activePage() || !s.connected) return;
  if (hasDraft() && s.scriptEditor.name === name) return;
  scriptSourceRequest?.abort();
  const controller = new AbortController();
  scriptSourceRequest = controller;
  s.scriptEditor = {name, source: '', savedSource: '', writable: false, loading: true, error: ''};
  if (s.section === 'scripts') render(true);
  try {
    const {data} = await api.get('/web/scripts/' + encodeURIComponent(name) + '/source', {signal: controller.signal});
    if (scriptSourceRequest !== controller) return;
    s.scriptEditor = {
      name: data.name, source: data.source || '', savedSource: data.source || '',
      writable: !!data.writable, loading: false, error: data.invalid || '',
    };
    s.scriptDetails.set(data.name, {capture_size: data.capture_size, invalid: !!data.invalid});
    if (s.section === 'scripts') render(true);
  } catch (error) {
    if (controller.signal.aborted || scriptSourceRequest !== controller) return;
    if (error.status === 401) { authExpired(); return; }
    s.scriptEditor = {name, source: '', savedSource: '', writable: false, loading: false, error: errorMessage(error)};
    if (s.section === 'scripts') render(true);
  }
}

async function refreshTemplatesQuiet() {
  if (!activePage() || !s.connected) return;
  try {
    const {data} = await api.get('/web/templates');
    s.templates = data.templates || [];
    s.templateTruncated = !!data.truncated;
    renderTopNav(s);
    if (s.section === 'devices' && s.panelTab === 'roi') patchDevicePanel();
  } catch { /* non-blocking background catalog */ }
}

async function refreshRoiState() {
  const d = device(s), name = scriptChoice(s, d);
  roiRequest?.abort(); roiRequest = null;
  s.roiLoading = false;
  s.roiEntries = [];
  workspace.renderRoiOverlay();
  if (!activePage() || !s.connected || !d || !name) {
    return;
  }
  const controller = new AbortController();
  roiRequest = controller;
  s.roiLoading = true;
  try {
    const {data} = await api.get(webDevicePath(d.id) + '/roi-state?script=' + encodeURIComponent(name), {signal: controller.signal});
    if (roiRequest !== controller) return;
    s.roiEntries = data.entries || [];
  } catch (error) {
    if (!controller.signal.aborted && error.status === 401) authExpired();
  } finally {
    if (roiRequest === controller) {
      s.roiLoading = false;
      roiRequest = null;
      workspace.renderRoiOverlay();
      if (s.section === 'devices' && s.deviceMode === 'single') {
        if ($('stageTopBar')) $('stageTopBar').innerHTML = renderStageTopBar(s, device(s));
        if (s.panelTab === 'roi') patchDevicePanel();
      }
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
        refreshRoiState();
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

function navigate(section, opts = {}) {
  if (section === 'scripts' && hasDraft() && (opts.script || s.selectedScript) !== s.scriptEditor.name &&
      !window.confirm(`「${s.scriptEditor.name}」有未保存的修改。放弃修改并切换脚本？`)) return;
  if (section !== 'devices' || opts.deviceMode === 'fleet' || (opts.deviceId && opts.deviceId !== s.selected)) {
    workspace.hide();
  }
  if (section !== 'templates') gallery.hide();
  if (section !== 'devices' || opts.deviceMode !== 'fleet') fleetThumbs.stop();
  s.section = section;
  if (opts.deviceMode) s.deviceMode = opts.deviceMode;
  if (opts.deviceId) { s.selected = opts.deviceId; s.deviceMode = 'single'; }
  if (opts.script) s.selectedScript = opts.script;
  s.textOpen = false;
  s.eyedropper = false;
  render(true);
  if (section === 'templates') gallery.refresh();
  if (section === 'scripts') {
    refreshScriptCatalog();
    const target = s.selectedScript || s.snapshot.scripts[0];
    if (target) loadScriptSource(target);
  }
  if (section === 'devices' && s.deviceMode === 'single') refreshRoiState();
  if (section === 'diagnostics') {
    api.get('/capabilities').then(({data}) => { s.capabilities = data; render(true); }).catch(() => {});
  }
}

function openModal(title, body, footer = button('知道了', 'close-modal', '', 'sm accent')) {
  modalRequest?.abort(); modalRequest = null;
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
  modalRequest?.abort(); modalRequest = null;
  if (modalURL) { URL.revokeObjectURL(modalURL); modalURL = ''; }
  if ($('modal').open) $('modal').close();
}

function confirmAction(title, message, action, attrs = '', danger = true) {
  openModal(title, `<p class="sub">${esc(message)}</p>`,
    button('取消', 'close-modal', '', 'sm') + button('确认', action, danger ? 'stop' : 'check', 'sm ' + (danger ? 'danger' : 'accent'), attrs));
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

async function testTemplateOnDevice(d, path, flashOnStage = false) {
  if (!d?.online || !d.session || !path || s.busy) return;
  s.busy = '测试模板';
  try {
    const {data} = await api.post(webDevicePath(d.id) + '/test-template', {
      session_id: d.session.session_id, path, threshold: 0.8,
    }, {timeout: 12000});
    const pct = (Math.max(0, Math.min(1, data.confidence || 0)) * 100).toFixed(1);
    toast(
      data.found ? `匹配命中 · ${pct}%` : `未达阈值 · 最高 ${pct}%`,
      `${d.name} · ${path}（耗时 ${data.elapsed_ms} ms）`,
      !data.found,
    );
    log(`模板测试 ${path}：${data.found ? '命中' : '未命中'} ${pct}% (${data.elapsed_ms}ms)`, '操作', d);
    if (flashOnStage && s.section === 'devices' && s.deviceMode === 'single' && device(s)?.id === d.id) {
      workspace.flashTestMatch(data);
    }
  } catch (error) {
    reportError('模板测试失败', error);
  } finally {
    s.busy = '';
  }
}

function openConnect(tab = 'pair', endpoint = '') {
  connectTab = tab;
  connectEndpoint = endpoint;
  const generation = openModal('连接 Android 设备',
    `<p class="sub">通过 USB 或无线 ADB 连接设备。无线配对请先在手机开发者选项中开启无线调试。</p>
    <div class="seg" style="width:100%">${[['pair', '无线配对'], ['direct', '已配对连接'], ['usb', 'USB 扫描']].map(([v, l]) =>
      `<button type="button" style="flex:1" class="${tab === v ? 'active' : ''}" data-action="connect-tab" data-value="${v}">${l}</button>`
    ).join('')}</div>
    ${tab === 'usb'
      ? '<div class="callout">插入 USB 数据线并在手机同意调试授权，点击下方扫描即可自动发现并建立会话。</div>'
      : `${tab === 'pair' ? '<div><label class="field-label">发现的 mDNS 配对服务</label><select class="input" id="pairingServices"><option value="">正在查找…</option></select></div>' : ''}
         <div><label class="field-label" for="connectEndpoint">${tab === 'pair' ? '配对地址和端口' : '连接地址和端口'}</label><input id="connectEndpoint" class="input mono" placeholder="192.168.1.10:端口" autocomplete="off" value="${esc(endpoint)}"></div>
         ${tab === 'pair' ? '<div><label class="field-label" for="connectCode">六位配对码</label><input id="connectCode" class="input mono" maxlength="6" inputmode="numeric" autocomplete="off" placeholder="000000" style="letter-spacing:0.3em"></div>' : ''}`}
    <p id="connectError" style="color:var(--danger);font-size:12px"></p>`,
    button('取消', 'close-modal', '', 'sm') + button(tab === 'usb' ? '扫描设备' : tab === 'pair' ? '配对' : '连接', 'connect-submit', 'link', 'sm accent'));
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
  if (tab === 'usb') { await handlers.scan(); return; }
  await operation(tab === 'pair' ? '无线配对完成' : '设备连接完成', async () => {
    const {data} = await api.post(tab === 'pair' ? '/devices/pair' : '/devices/connect',
      tab === 'pair' ? {endpoint, code} : {endpoint}, {timeout: 45000});
    if (tab === 'pair' && !data.connected) return {
      message: '已配对；若设备尚未出现，请改用「已配对连接」输入无线调试连接端口。', warning: true,
    };
    const devices = Array.isArray(data) ? data : data.devices || [];
    return `当前有 ${devices.filter(d => d.state === 'device').length} 台已授权设备。`;
  });
}

function openSettingsModal() {
  const avail = s.capabilities?.capture_profiles || {};
  const profs = ['eco', 'balanced', 'realtime'].filter(k => avail[k]);
  openModal('系统设置与外观', `
    <div class="settings-row">
      <div><strong>默认采集档位（服务端持久化）</strong><p class="muted" style="font-size:11.5px">无独立偏好的新设备默认使用</p></div>
      <select class="input sm" id="setDefaultProfile">${profs.map(k => `<option value="${k}" ${s.snapshot.default_capture_profile === k ? 'selected' : ''}>${esc(profileName(k))} · ${avail[k].max_fps} FPS</option>`).join('')}</select>
    </div>
    <div class="settings-row">
      <div><strong>默认预览方式（仅本浏览器）</strong><p class="muted" style="font-size:11.5px">不修改桌面端或共享会话模式</p></div>
      <select class="input sm" id="setListPreview">${[['off', '关闭'], ['five', '每 5 秒'], ['live', '实时']].map(([k, l]) => `<option value="${k}" ${s.settings.listPreview === k ? 'selected' : ''}>${l}</option>`).join('')}</select>
    </div>
    <div class="settings-row">
      <div><strong>预览传输优先（仅本浏览器）</strong><p class="muted" style="font-size:11.5px">H264 直传优先，不兼容自动回退 JPEG</p></div>
      <select class="input sm" id="setTransport"><option value="auto" ${s.settings.transport === 'auto' ? 'selected' : ''}>H264 直传优先</option><option value="jpeg" ${s.settings.transport === 'jpeg' ? 'selected' : ''}>强制共享 JPEG</option></select>
    </div>
    <div class="settings-row">
      <div><strong>JPEG 回退帧率</strong><p class="muted" style="font-size:11.5px">仅在选择 JPEG 或回退时生效</p></div>
      <select class="input sm" id="setFocusFps">${[2, 5, 10, 15, 30].map(f => `<option value="${f}" ${s.settings.focusFPS === f ? 'selected' : ''}>${f} FPS</option>`).join('')}</select>
    </div>
    <div class="settings-row">
      <div><strong>主题强调色</strong><p class="muted" style="font-size:11.5px">霜蓝 / 单色极简 / 靛紫 / 翡翠</p></div>
      <div class="palette-row">
        ${[['blue', '#3b82f6', '霜蓝青石'], ['mono', '#e4e4e7', '单色极简'], ['indigo', '#6366f1', '星云靛紫'], ['emerald', '#10b981', '极光翡翠']].map(([k, c, name]) =>
          `<button type="button" class="p-dot ${s.appearance.palette === k ? 'active' : ''}" data-action="set-palette" data-value="${k}" style="background:${c}" title="${name}" aria-label="${name}"></button>`
        ).join('')}
      </div>
    </div>
    <div class="callout">
      <strong>安全与访问地址</strong>：${esc(s.health?.web_url || location.origin + '/')}（${s.tokenAuth ? '令牌已授权' : '本机控制'}）。令牌仅存当前页面内存；局域网模式严守白名单，脚本源码保存仅限本机回环。
    </div>`,
    button('取消', 'close-modal', '', 'sm') + button('保存设置', 'save-settings', 'check', 'sm accent'));
}

async function showTemplateLightbox(path) {
  const template = s.templates.find(t => t.path === path);
  if (!template) return;
  const generation = openModal(path, '<p class="sub">正在读取模板原图…</p>');
  const controller = new AbortController();
  modalRequest = controller;
  try {
    const {data} = await api.get(templatePath(path), {format: 'blob', signal: controller.signal});
    if (modalGeneration !== generation || controller.signal.aborted) return;
    modalURL = URL.createObjectURL(data);
    $('modalBody').innerHTML = `<div class="crop-preview" style="height:260px"><img alt="${esc(path)}"></div>
      <p class="mono sub" style="font-size:12px">原始尺寸 ${template.width} × ${template.height} px · ${(template.bytes / 1024).toFixed(1)} KiB</p>`;
    $('modalBody').querySelector('img').src = modalURL;
    const link = document.createElement('a');
    link.className = 'btn sm';
    link.textContent = '下载 PNG';
    link.href = modalURL;
    link.download = path.split('/').at(-1);
    $('modalFooter').prepend(link);
  } catch (error) {
    if (!controller.signal.aborted && modalGeneration === generation) $('modalBody').textContent = errorMessage(error);
  }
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

function sessionChange(d) {
  if (!able(s, d)) return;
  workspace.cancelSelection();
  return operation(d.session ? '采集已停止' : '采集已启动', () =>
    api.post(devicePath(d.id) + (d.session ? '/stop' : '/start'), d.session ? undefined : {}, {timeout: 45000}), d);
}

const handlers = {
  scan: () => operation('设备扫描完成', async () => {
    const {data} = await api.post('/devices/scan');
    return `发现 ${data.filter(d => d.state === 'device').length} 台已授权设备。`;
  }),
  connect: () => openConnect(),
  'connect-tab': b => openConnect(b.dataset.value, $('connectEndpoint')?.value || connectEndpoint),
  'connect-submit': submitConnect,
  settings: openSettingsModal,
  'close-modal': closeModal,
  logout: () => { ++authGeneration; loginView('已退出令牌登录。'); },
  'toggle-theme': () => {
    s.appearance.theme = s.appearance.theme === 'dark' ? 'light' : 'dark';
    applyAppearance(s.appearance);
    try { localStorage.setItem(themeKey, JSON.stringify(s.appearance)); } catch { /* optional */ }
  },
  'set-palette': b => {
    s.appearance.palette = b.dataset.value;
    applyAppearance(s.appearance);
    try { localStorage.setItem(themeKey, JSON.stringify(s.appearance)); } catch { /* optional */ }
    document.querySelectorAll('.p-dot').forEach(el => el.classList.toggle('active', el.dataset.value === s.appearance.palette));
  },
  'save-settings': () => {
    const defaultProfile = $('setDefaultProfile')?.value;
    const listPreview = $('setListPreview')?.value;
    const transport = $('setTransport')?.value === 'jpeg' ? 'jpeg' : 'auto';
    const focusFPS = Number($('setFocusFps')?.value) || 10;
    closeModal();
    return operation('设置已保存', async () => {
      if (defaultProfile && defaultProfile !== s.snapshot.default_capture_profile) {
        await api.post('/web/default-capture-profile', {profile: defaultProfile});
      }
      s.settings = {listPreview, focusFPS, transport};
      try { localStorage.setItem(settingsKey, JSON.stringify(s.settings)); } catch { /* optional */ }
      return '服务端默认档位与本浏览器预览偏好已更新。';
    });
  },
  'device-mode': b => navigate('devices', {deviceMode: b.dataset.value}),
  'toggle-panel': () => { s.panelCollapsed = !s.panelCollapsed; render(true); },
  'panel-tab': b => {
    s.panelTab = b.dataset.value;
    patchDevicePanel();
    if (s.panelTab === 'roi') refreshRoiState();
  },
  'toggle-fleet-thumbs': () => { s.fleetThumbs = !s.fleetThumbs; render(true); },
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
    const endpoint = [d?.serial, ...(d?.aliases || [])].find(v => v && /^\S+:\d{1,5}$/.test(v));
    openConnect(endpoint ? 'direct' : 'usb', endpoint || '');
  },
  'preview-mode': (b, d) => {
    if (!d) return;
    workspace.cancelSelection();
    s.previewChoices.set(d.id, {...previewChoice(s, d), mode: b.dataset.value});
    render(true);
  },
  'enable-preview': (_, d) => {
    if (!d) return;
    s.previewChoices.set(d.id, {mode: 'live', fps: s.settings.focusFPS, transport: s.settings.transport});
    render(true);
  },
  'refresh-frame': () => workspace.refresh(),
  'toggle-matches': () => { s.showMatches = !s.showMatches; workspace.refreshOverlay(); },
  'toggle-roi': () => {
    s.showRoi = !s.showRoi;
    if (s.showRoi) refreshRoiState();
    else workspace.renderRoiOverlay();
    if ($('stageTopBar')) $('stageTopBar').innerHTML = renderStageTopBar(s, device(s));
  },
  'toggle-eyedropper': () => {
    s.eyedropper = !s.eyedropper;
    if ($('stageBottomBar')) $('stageBottomBar').innerHTML = renderStageBottomBar(s, device(s));
    toast(s.eyedropper ? '取点取色吸管已开启' : '已退出吸管', s.eyedropper ? '悬停查看 8× 放大镜，单击复制坐标与 #HEX。' : '');
  },
  'capture-profile': (b, d) => {
    if (!able(s, d) || d.running || (b.dataset.value === d.profile && d.session)) return;
    workspace.cancelSelection();
    return operation('本机采集档位已切换', async () => {
      await api.post(devicePath(d.id) + '/capture-profile', {profile: b.dataset.value}, {timeout: 45000});
      return profileName(b.dataset.value);
    }, d);
  },
  'script-toggle': (b, d) => {
    if (!d || d.running !== (b.dataset.running === 'true')) return toast('脚本状态已变化', '请刷新后重试。', true);
    return toggleScript(d);
  },
  'goto-script-editor': b => navigate('scripts', {script: b.dataset.script}),
  'select-script': b => navigate('scripts', {script: b.dataset.script}),
  'save-script-source': () => {
    const editor = s.scriptEditor;
    const {name, source} = editor;
    if (!name || name !== s.selectedScript || !hasDraft()) return;
    return operation('全局脚本已保存', async () => {
      const {data} = await api.put('/web/scripts/' + encodeURIComponent(name) + '/source', {source});
      editor.savedSource = source;
      editor.error = '';
      s.scriptDetails.set(name, {capture_size: data.capture_size, invalid: false});
      return `${name}/script.lua`;
    });
  },
  'run-script-target': () => {
    const name = s.selectedScript;
    const target = $('scriptRunTarget')?.value;
    if (!name || !target) return;
    if (hasDraft()) return toast('请先保存脚本', '运行使用的是已保存的源码。', true);
    if (target === '__all__') {
      confirmAction('批量运行脚本', `所有在线设备将运行「${name}」，已有脚本会被替换。确认继续？`,
        'run-all-confirm', `data-script="${esc(name)}"`, false);
    } else {
      const d = device(s, target);
      if (d?.running) return toast('设备已有脚本在运行', '请先在设备页停止当前脚本。', true);
      if (d) return toggleScript(d, name);
    }
  },
  'run-all': () => {
    const name = $('fleetBatchScript')?.value || scriptChoice(s, device(s));
    if (!name) return;
    confirmAction('批量运行脚本', `所有在线设备将运行「${name}」，已有脚本会被替换。确认继续？`,
      'run-all-confirm', `data-script="${esc(name)}"`, false);
  },
  'run-all-confirm': b => {
    closeModal();
    return operation('批量运行完成', async () => {
      const {data} = await api.post('/scripts/run-all', {name: b.dataset.script}, {timeout: 120000});
      const failures = Object.entries(data.failed || {});
      return {
        message: `已启动 ${data.run_ids.length} 台${failures.length ? '；失败 ' + failures.map(([id, r]) => id + ': ' + r).join('；') : ''}`,
        warning: failures.length > 0,
      };
    });
  },
  'stop-all': () => confirmAction('停止全部脚本', '停止所有设备的运行脚本，保留设备采集会话。', 'stop-all-confirm'),
  'stop-all-confirm': () => { closeModal(); return operation('已停止全部脚本', () => api.post('/scripts/stop-all')); },
  screen: (b, d) => sendControl(d.id, d.session?.session_id, {type: 'screen_power', on: b.dataset.on === 'true'}, b.dataset.on === 'true' ? '亮屏' : '息屏'),
  back: (_, d) => sendControl(d.id, d.session?.session_id, {type: 'back'}, '返回'),
  home: (_, d) => sendControl(d.id, d.session?.session_id, {type: 'home'}, '主页'),
  recent: (_, d) => sendControl(d.id, d.session?.session_id, {type: 'recent'}, '最近任务'),
  rotate: (_, d) => sendControl(d.id, d.session?.session_id, {type: 'rotate'}, '旋转设备'),
  'vol-up': (_, d) => sendControl(d.id, d.session?.session_id, {type: 'volume_up'}, '音量 +'),
  'vol-down': (_, d) => sendControl(d.id, d.session?.session_id, {type: 'volume_down'}, '音量 -'),
  'toggle-text': () => {
    s.textOpen = !s.textOpen;
    if ($('textPop')) $('textPop').hidden = !s.textOpen;
    if ($('stageBottomBar')) $('stageBottomBar').innerHTML = renderStageBottomBar(s, device(s));
    if (s.textOpen) $('quickTextInput')?.focus();
  },
  'quick-text-submit': async (_, d) => {
    const input = $('quickTextInput');
    const value = input?.value || '';
    if (!value || new TextEncoder().encode(value).length > 4096) {
      toast('请输入不超过 4096 字节的文字', '', true); return;
    }
    if (await sendControl(d.id, d.session?.session_id, {type: 'text', value}, '发送文字')) {
      input.value = '';
      s.textOpen = false;
      if ($('textPop')) $('textPop').hidden = true;
      if ($('stageBottomBar')) $('stageBottomBar').innerHTML = renderStageBottomBar(s, d);
    }
  },
  'template-mode': () => workspace.toggleSelection(),
  'save-crop': () => workspace.saveCrop(false),
  'save-crop-test': () => workspace.saveCrop(true),
  'template-from-view': () => {
    const d = device(s, s.tplTestTarget)?.session ? device(s, s.tplTestTarget)
      : device(s)?.session && device(s).online ? device(s)
      : s.devices.find(x => x.online && x.session);
    if (!d) return;
    navigate('devices', {deviceId: d.id, deviceMode: 'single'});
    return workspace.captureSelection();
  },
  'quick-test-template': (_, d) => testTemplateOnDevice(d, $('quickTestTpl')?.value, true),
  'test-template-global': b => {
    const d = device(s, s.tplTestTarget) || s.devices.find(x => x.online && x.session);
    return testTemplateOnDevice(d, b.dataset.template, false);
  },
  'copy-lua-tpl': b => {
    const snippet = `frame:find("${b.dataset.template}", 0.85)`;
    navigator.clipboard?.writeText(snippet).catch(() => {});
    toast('已复制 Lua 调用片段', snippet);
  },
  'reset-roi': (b, d) => {
    const name = scriptChoice(s, d);
    if (!d || !name) return;
    return operation('已重置该目标 ROI 记忆', async () => {
      await api.delete(webDevicePath(d.id) + '/roi-state?script=' + encodeURIComponent(name) + '&identity=' + encodeURIComponent(b.dataset.identity));
      await refreshRoiState();
    }, d);
  },
  'reset-roi-all': (_, d) => {
    const name = scriptChoice(s, d);
    if (!d || !name) return;
    return operation('已清空本机 ROI 记忆', async () => {
      await api.delete(webDevicePath(d.id) + '/roi-state?script=' + encodeURIComponent(name));
      await refreshRoiState();
    }, d);
  },
  'refresh-templates': () => gallery.refresh(),
  'tpl-folder': b => { s.tplFolder = b.dataset.value; s.templatePage = 0; render(true); },
  'template-page': b => { s.templatePage = Math.max(0, Number(b.dataset.value) || 0); render(true); },
  'template-view': b => showTemplateLightbox(b.dataset.template),
  'template-delete': b => confirmAction('删除全局模板', `永久删除模板「${b.dataset.template}」？依赖该文件的脚本可能受到影响。`, 'template-delete-confirm', `data-template="${esc(b.dataset.template)}"`),
  'template-delete-confirm': async b => {
    closeModal();
    if (await operation('模板已删除', async () => {
      await api.delete('/web/templates?path=' + encodeURIComponent(b.dataset.template));
      return b.dataset.template;
    })) await gallery.refresh();
  },
  'refresh-metrics': refreshMetrics,
  'clear-logs': () => { s.logs = []; updateLogs(s); toast('本页日志已清空'); },
};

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
  const target = event.target.closest('button, [data-device], [data-action="template-view"]');
  if (!target || target.disabled || !s.authorized) return;
  if (target.dataset.section) { navigate(target.dataset.section); return; }
  if (target.dataset.device && !target.dataset.action) {
    navigate('devices', {deviceId: target.dataset.device, deviceMode: 'single'});
    return;
  }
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
    if (el.value && $('connectEndpoint')) $('connectEndpoint').value = el.value;
    return;
  }
  if (el.dataset.cropCoord) {
    workspace.updateCropCoord(el.dataset.cropCoord, el.value);
    return;
  }
  if (el.dataset.change === 'preview-fps' && d) {
    s.previewChoices.set(d.id, el.value === 'auto'
      ? {...previewChoice(s, d), transport: 'auto'}
      : {...previewChoice(s, d), transport: 'jpeg', fps: Number(el.value)});
    render(true);
  } else if (el.dataset.change === 'device-script' && d) {
    s.scriptChoices.set(d.id, el.value);
    el.blur();
    patchDevicePanel();
    refreshRoiState();
  } else if (el.dataset.change === 'tpl-test-target') {
    s.tplTestTarget = el.value;
  } else if (el.dataset.change === 'log-filter') {
    s.logFilter = el.value;
    updateLogs(s);
  }
});

document.addEventListener('input', event => {
  const el = event.target;
  if (el.id === 'templateSearch') {
    s.searchTemplates = el.value;
    s.templatePage = 0;
    const start = el.selectionStart, end = el.selectionEnd;
    render(true);
    $('templateSearch')?.focus();
    $('templateSearch')?.setSelectionRange(start, end);
  } else if (el.id === 'cropPathInput') {
    s.cropPath = el.value;
    s.cropOverwrite = '';
  } else if (el.id === 'libCodeTa') {
    s.scriptEditor.source = el.value;
    syncEditorLines();
    $('scriptDirty').hidden = !hasDraft();
    const saveBtn = document.querySelector('[data-action="save-script-source"]');
    if (saveBtn) saveBtn.disabled = s.scriptEditor.source === s.scriptEditor.savedSource || !!s.busy;
  }
});

document.addEventListener('scroll', event => {
  if (event.target.id === 'libCodeTa') $('libLineNums').scrollTop = event.target.scrollTop;
}, true);

window.addEventListener('beforeunload', event => {
  if (!hasDraft()) return;
  event.preventDefault();
  event.returnValue = true;
});

document.addEventListener('keydown', event => {
  if (!s.authorized) return;
  if (event.target.id === 'quickTextInput' && event.key === 'Enter') {
    event.preventDefault();
    handlers['quick-text-submit'](event.target, device(s));
    return;
  }
  if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 's' && s.section === 'scripts' && s.scriptEditor.writable) {
    event.preventDefault();
    handlers['save-script-source']();
    return;
  }
  if (event.key === 'Escape') {
    if (s.textOpen) { handlers['toggle-text'](); return; }
    if (s.templateMode && !s.busy) { workspace.cancelSelection(); render(true); return; }
    if (s.eyedropper) { handlers['toggle-eyedropper'](); return; }
  }
});

document.addEventListener('focusout', () => {
  if (renderPending) setTimeout(() => render(), 0);
});

$('modal').addEventListener('cancel', event => { event.preventDefault(); closeModal(); });

document.addEventListener('visibilitychange', () => {
  if (document.hidden) {
    stopBackground();
    workspace.hide();
    gallery.hide();
    fleetThumbs.stop();
  } else if (s.authorized) {
    refreshState(true).then(() => {
      render(true);
      if (s.section === 'templates') gallery.refresh();
      if (s.section === 'scripts' && s.scriptEditor.loading) loadScriptSource(s.selectedScript);
      if (s.section === 'devices' && s.deviceMode === 'single') {
        workspace.mount();
        refreshRoiState();
      }
    });
    startEvents();
  }
});

window.addEventListener('pagehide', () => {
  stopBackground();
  workspace.hide();
  gallery.hide();
  fleetThumbs.stop();
});

window.addEventListener('pageshow', event => {
  if (event.persisted && s.authorized) { refreshState(true); startEvents(); }
});

renderTopNav(s);
authenticate();
