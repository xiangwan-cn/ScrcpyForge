// Lightweight reactive store and pure domain selectors (zero dependencies).
export const fpsChoices = [2, 5, 10, 15, 30];
export const templatePageSize = 24;
export const settingsKey = 'scrcpyforge.web.preview.preferences.v1';
export const themeKey = 'scrcpyforge.web.theme.v1';

const profileNames = {eco: '节能', balanced: '均衡', realtime: '实时'};
export const activityNames = {active: '活跃', idle_grace: '空闲等待', suspended: '已挂起'};
export const profileName = profile => profileNames[profile] || profile || '—';

export function readSettings() {
  let saved;
  try { saved = JSON.parse(localStorage.getItem(settingsKey)); } catch { /* optional */ }
  return {
    listPreview: ['off', 'five', 'live'].includes(saved?.listPreview) ? saved.listPreview : 'five',
    focusFPS: fpsChoices.includes(saved?.focusFPS) ? saved.focusFPS : 10,
    transport: saved?.transport === 'jpeg' ? 'jpeg' : 'auto',
  };
}

export function readAppearance() {
  let saved;
  try { saved = JSON.parse(localStorage.getItem(themeKey)); } catch { /* optional */ }
  return {
    theme: saved?.theme === 'light' ? 'light' : 'dark',
    palette: ['blue', 'mono', 'indigo', 'emerald'].includes(saved?.palette) ? saved.palette : 'blue',
  };
}

export function applyAppearance(appearance) {
  if (typeof document === 'undefined') return;
  const root = document.documentElement;
  root.setAttribute('data-theme', appearance.theme);
  if (appearance.palette && appearance.palette !== 'blue') {
    root.setAttribute('data-palette', appearance.palette);
  } else {
    root.removeAttribute('data-palette');
  }
}

export function emptySnapshot() {
  return {
    devices: [], sessions: [], runs: [], scripts: [],
    excluded_transports: {offline: 0, unauthorized: 0, unsupported: 0, checking: 0, unknown: 0},
    script_catalog_available: true, default_capture_profile: 'eco', capture_preferences: {},
  };
}

export function createInitialState() {
  const appearance = readAppearance();
  applyAppearance(appearance);
  return {
    authorized: false, connected: false, tokenAuth: false,
    snapshot: emptySnapshot(), devices: [], selected: null,
    capabilities: null, health: null, metrics: {},
    logs: [], logFilter: 'all',
    section: 'devices', // 'devices' | 'scripts' | 'templates' | 'diagnostics'
    deviceMode: 'single', // 'single' | 'fleet'
    panelCollapsed: false,
    panelTab: 'logs', // 'logs' | 'roi'
    fleetThumbs: false,
    busy: '', controlBusy: false,
    settings: readSettings(),
    appearance,
    previewChoices: new Map(),
    scriptChoices: new Map(),
    scriptCatalog: [], // from GET /api/v2/web/scripts
    scriptDetails: new Map(), // name -> {capture_size, invalid}
    selectedScript: '',
    scriptEditor: {name: '', source: '', savedSource: '', writable: false, loading: false, error: ''},
    previewStats: {fps: 0, mbps: 0}, previewActive: false, frameInfo: null,
    previewTransport: 'jpeg', previewFallback: '',
    showMatches: false,
    showRoi: false,
    roiEntries: [], // per-device learned ROIs for current script
    roiLoading: false,
    eyedropper: false,
    lastPick: null, // {x, y, hex}
    textOpen: false,
    templateMode: false, snapshotLoading: false, snapshotExpiresAt: 0,
    cropRect: null, cropPath: '', cropOverwrite: '', cropError: '',
    templates: [], templateLoading: false, templateTruncated: false,
    tplFolder: 'all', searchTemplates: '', templatePage: 0, tplTestTarget: '',
  };
}

export function device(s, id = s.selected) {
  return s.devices.find(d => d.id === id);
}

export function previewChoice(s, d) {
  if (!d) return {mode: s.settings.listPreview, fps: s.settings.focusFPS, transport: s.settings.transport};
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
  return s.authorized && s.connected && !s.busy && !!d?.online;
}

export function formatCaptureSize(size) {
  if (!size) return '跟随采集档位';
  if (size === 'native') return '原机分辨率';
  const [edge, value] = String(size).split('=');
  return `${edge === 'short_edge' ? '短边' : '长边'} ${value}P`;
}

export function scriptSize(s, name) {
  const meta = s.scriptDetails.get(name);
  if (meta?.invalid) return '声明有误';
  if (!meta) return '跟随采集档位';
  return formatCaptureSize(meta.capture_size);
}

export function excludedTransportsLabel(summary) {
  const counts = [
    ['待授权', summary?.unauthorized],
    ['离线', summary?.offline],
    ['不支持', summary?.unsupported],
    ['检查中', summary?.checking],
    ['状态未知', summary?.unknown],
  ].filter(([, count]) => Number.isSafeInteger(count) && count > 0);
  return counts.length
    ? '其他 ADB 连接：' + counts.map(([label, count]) => `${label} ${count}`).join(' · ')
    : '';
}

export function templateFolders(templates) {
  const map = new Map();
  for (const t of templates || []) {
    const idx = t.path.indexOf('/');
    const folder = idx > 0 ? t.path.slice(0, idx) : '';
    if (folder) map.set(folder, (map.get(folder) || 0) + 1);
  }
  return [...map.entries()].sort((a, b) => a[0].localeCompare(b[0]));
}

export function filteredTemplates(s) {
  const query = s.searchTemplates.trim().toLowerCase();
  return s.templates.filter(t => {
    if (s.tplFolder !== 'all' && !t.path.startsWith(s.tplFolder + '/')) return false;
    return !query || t.path.toLowerCase().includes(query);
  });
}
