// Device workspace stage controller: portrait & landscape aspect-fit,
// original-pixel gestures with visual feedback, 8x pixel loupe & eyedropper,
// inline frozen-frame crop studio, match-overlay & ROI memory layer.
import {api, errorMessage, webDevicePath} from './api.js';
import {Preview, bounds, surfacePoint, fitSurface, decodeImage, disposeImage} from './preview.js';
import {MatchOverlay} from './match_overlay.js';
import {able, device, previewChoice, targetFPS} from './store.js';
import {$, updateLive} from './views.js';

const SVG_NS = 'http://www.w3.org/2000/svg';
const SNAPSHOT_TTL_MS = 120000;

export class Workspace {
  #gesture = null;
  #capture = null;
  #snapshot = null;
  #expiry = 0;
  #ttlTimer = 0;
  #flashTimer = 0;
  #lastDisplay = 0;
  #displayKey = '';
  #bound = new WeakSet();
  #resizeObserver = null;
  #observedWrap = null;
  #fitted = null;

  constructor(state, callbacks) {
    this.s = state;
    this.cb = callbacks;
    this.matchOverlay = new MatchOverlay(() => this.cb.authExpired());
    this.preview = new Preview(() => this.#display(), error => {
      if (error.status === 401) this.cb.authExpired();
    });
  }

  get hasGesture() { return !!this.#gesture; }
  get snapshot() { return this.#snapshot; }

  configure() {
    const s = this.s, d = device(s);
    const mode = d ? previewChoice(s, d) : null;
    const activeWorkspace = s.authorized && s.connected && !document.hidden &&
      s.section === 'devices' && s.deviceMode === 'single';
    const visible = activeWorkspace && d?.online && d.session && mode.mode !== 'off';
    s.previewActive = !!visible && !s.templateMode;
    if (!visible) {
      if (s.templateMode) this.cancelSelection();
      this.preview.configure(null);
    } else if (s.templateMode) {
      this.preview.hold(true);
    } else if (!this.#gesture) {
      this.preview.configure({
        id: d.id, sessionId: d.session.session_id, mode: mode.mode,
        fps: Math.max(1, targetFPS(s, d)),
        transport: mode.transport,
        codec: d.session.video_codec,
        width: d.session.frame_width, height: d.session.frame_height,
      });
    }
    this.#display(true);
  }

  mount() {
    this.preview.mount($('deviceCanvas'), $('deviceVideo'));
    this.configure();
    for (const surface of [$('deviceCanvas'), $('deviceVideo')]) {
      if (!surface || this.#bound.has(surface)) continue;
      this.#bound.add(surface);
      surface.addEventListener('pointerdown', e => this.#pointerDown(e));
      surface.addEventListener('pointermove', e => this.#pointerMove(e));
      surface.addEventListener('pointerup', e => this.#pointerUp(e));
      surface.addEventListener('pointerleave', () => this.#hideLoupe());
      surface.addEventListener('pointercancel', () => this.cancelGesture());
      surface.addEventListener('lostpointercapture', () => {
        if (this.#gesture) this.cancelGesture();
      });
      surface.addEventListener('contextmenu', e => e.preventDefault());
    }
    const wrap = $('screenWrap');
    if (wrap !== this.#observedWrap) {
      this.#resizeObserver?.disconnect();
      this.#observedWrap = wrap;
      this.#fitted = null;
      if (wrap && typeof ResizeObserver !== 'undefined') {
        this.#resizeObserver = new ResizeObserver(() => this.#fit(true));
        this.#resizeObserver.observe(wrap);
      }
    }
    this.#fit(true);
    this.renderRoiOverlay();
    this.paintCropPreview();
  }

  refresh() { this.preview.refresh(); }
  refreshStats() { this.#display(true); }
  refreshOverlay() {
    this.#syncMatchOverlay();
    this.renderRoiOverlay();
  }
  refit() { this.#fit(true); }

  #syncMatchOverlay() {
    const s = this.s, d = device(s), frame = this.preview.frame;
    const surface = this.preview.surface, layer = $('matchOverlay');
    const direct = this.preview.transport === 'h264';
    const supported = !direct || !surface ||
      typeof surface.requestVideoFrameCallback === 'function';
    const available = s.authorized && s.connected && !document.hidden &&
      s.section === 'devices' && s.deviceMode === 'single' && s.previewActive &&
      !s.templateMode && d?.running && d.session && supported;
    const toggle = $('matchOverlayToggle');
    if (toggle) {
      toggle.disabled = !available;
      toggle.classList.toggle('ok', !!s.showMatches && available);
      toggle.setAttribute('aria-pressed', String(!!s.showMatches));
      toggle.title = supported ? '仅显示脚本已有的成功模板匹配结果' :
        '当前浏览器不支持直传画面同步，可切换 JPEG 预览';
    }
    if (!available || !s.showMatches || !frame || !layer || !surface ||
        this.preview.status !== 'ready' || frame.sessionId !== d.session.session_id) {
      this.matchOverlay.stop();
      return;
    }
    this.matchOverlay.configure({
      id: d.id, sessionId: d.session.session_id, generation: d.session.script_generation,
      direct, previewId: this.preview.directPreviewId, frameSeq: frame.frameSeq,
      width: frame.width, height: frame.height, surface, layer, status: $('matchOverlayStatus'),
    });
  }

  renderRoiOverlay() {
    const layer = $('roiOverlay'), surface = this.preview.surface, frame = this.preview.frame;
    if (!layer) return;
    const show = this.s.showRoi && !this.s.templateMode && frame && surface && this.s.roiEntries.length > 0;
    if (!show) {
      layer.setAttribute('hidden', '');
      layer.replaceChildren();
      return;
    }
    this.#syncOverlayGeometry(layer, surface, frame);
    layer.replaceChildren();
    let count = 0;
    for (const entry of this.s.roiEntries) {
      if (entry.frame_width !== frame.width || entry.frame_height !== frame.height) continue;
      const [x1, y1, x2, y2] = entry.roi;
      if (x2 <= x1 || y2 <= y1) continue;
      const g = document.createElementNS(SVG_NS, 'g');
      const rect = document.createElementNS(SVG_NS, 'rect');
      rect.setAttribute('x', x1);
      rect.setAttribute('y', y1);
      rect.setAttribute('width', x2 - x1);
      rect.setAttribute('height', y2 - y1);
      const text = document.createElementNS(SVG_NS, 'text');
      text.setAttribute('x', x1 + 4);
      text.setAttribute('y', y1 + 3);
      text.textContent = `ROI · ${entry.name}`;
      g.append(rect, text);
      layer.append(g);
      count++;
    }
    layer.toggleAttribute('hidden', count === 0);
  }

  flashTestMatch(result) {
    const layer = $('gestureOverlay'), surface = this.preview.surface, frame = this.preview.frame;
    if (!layer || !surface || !frame || !result?.box) return;
    this.#syncOverlayGeometry(layer, surface, frame);
    clearTimeout(this.#flashTimer);
    layer.replaceChildren();
    const {x, y, width, height} = result.box;
    const color = result.found ? '#22c55e' : '#f59e0b';
    const rect = document.createElementNS(SVG_NS, 'rect');
    rect.setAttribute('x', Math.max(0, x));
    rect.setAttribute('y', Math.max(0, y));
    rect.setAttribute('width', width);
    rect.setAttribute('height', height);
    rect.setAttribute('fill', result.found ? 'rgba(34,197,94,0.14)' : 'rgba(245,158,11,0.14)');
    rect.setAttribute('stroke', color);
    rect.setAttribute('stroke-width', '2.5');
    rect.setAttribute('vector-effect', 'non-scaling-stroke');
    const text = document.createElementNS(SVG_NS, 'text');
    text.setAttribute('x', Math.max(4, x));
    text.setAttribute('y', Math.max(4, y - 4));
    text.setAttribute('fill', color);
    text.setAttribute('stroke', '#090a0d');
    text.setAttribute('stroke-width', '2.5');
    text.setAttribute('paint-order', 'stroke');
    text.setAttribute('font-weight', '700');
    const pct = (Math.max(0, Math.min(1, result.confidence || 0)) * 100).toFixed(1);
    text.textContent = `${result.found ? '✓' : '×'} ${pct}% · ${result.elapsed_ms ?? 0}ms`;
    layer.append(rect, text);
    layer.removeAttribute('hidden');
    this.#flashTimer = setTimeout(() => {
      if (!this.#gesture && $('gestureOverlay')) {
        $('gestureOverlay').replaceChildren();
        $('gestureOverlay').setAttribute('hidden', '');
      }
    }, 2400);
  }

  #syncOverlayGeometry(layer, surface, frame) {
    if (!layer || !surface || !frame) return;
    if (layer.style.width !== surface.style.width) layer.style.width = surface.style.width;
    if (layer.style.height !== surface.style.height) layer.style.height = surface.style.height;
    layer.setAttribute('viewBox', `0 0 ${frame.width} ${frame.height}`);
    const rendered = parseFloat(surface.style.width) || frame.width;
    layer.setAttribute('font-size', String(Math.max(12, 11 * frame.width / rendered)));
  }

  #fit(force = false) {
    const frame = this.preview.frame, wrap = $('screenWrap'), surface = this.preview.surface;
    if (!frame || !wrap || !surface) return;
    const previous = this.#fitted;
    if (!force && previous?.wrap === wrap && previous.surface === surface &&
        previous.width === frame.width && previous.height === frame.height) return;
    this.#fitted = {wrap, surface, width: frame.width, height: frame.height};
    fitSurface(surface, wrap, frame.width, frame.height);
    this.matchOverlay.fit();
    this.renderRoiOverlay();
    const gLayer = $('gestureOverlay');
    if (gLayer && !gLayer.hidden) this.#syncOverlayGeometry(gLayer, surface, frame);
  }

  #display(force = false) {
    const s = this.s, frame = this.preview.frame;
    const transport = this.preview.transport, fallback = this.preview.fallbackReason;
    const prevOrientation = s.frameInfo ? s.frameInfo.width > s.frameInfo.height : null;
    s.frameInfo = frame ? {width: frame.width, height: frame.height, sessionId: frame.sessionId} : null;
    s.previewTransport = transport;
    s.previewFallback = fallback;
    this.#syncMatchOverlay();
    const key = `${frame?.sessionId}/${frame?.width}/${frame?.height}/${transport}/${this.preview.status}/${fallback}/${s.templateMode}/${s.snapshotLoading}`;
    const now = performance.now();
    if (!force && key === this.#displayKey && now - this.#lastDisplay < 250) return;
    this.#displayKey = key;
    this.#lastDisplay = now;
    s.previewStats = this.preview.stats();
    if ($('stageLoading')) {
      $('stageLoading').hidden = !!frame || (!s.previewActive && !s.snapshotLoading);
      $('stageLoadingTitle').textContent = s.snapshotLoading ? '正在冻结源帧' :
        this.preview.status === 'error' ? '暂未获取画面' :
        transport === 'h264' ? '正在连接 H264 原码流' : '正在获取画面';
      $('stageLoadingText').textContent = this.preview.status === 'error' ?
        this.preview.error : fallback ? '直传不可用，自动切换 JPEG：' + fallback :
        '等待当前采集会话的最新帧。';
    }
    if ($('streamStatusText')) {
      const fps = s.previewStats.fpsKnown === false ? '—' : s.previewStats.fps.toFixed(1);
      const notice = s.previewStats.notice;
      $('streamStatusText').textContent = !s.previewActive && !s.templateMode ? '预览已关闭 · 零带宽' :
        s.templateMode ? '冻结源帧 · 原始 PNG' :
        this.preview.status === 'error' ? '画面暂未更新' :
        `${transport === 'h264' ? 'H264 直传' : 'JPEG'} · ${fps} FPS · ${s.previewStats.mbps.toFixed(2)} Mbps${notice ? ' · ' + notice : ''}${fallback ? ' · 已回退' : ''}`;
    }
    if (frame) {
      const landscape = frame.width > frame.height;
      if ($('frameSize')) $('frameSize').textContent = `${frame.width} × ${frame.height} (${landscape ? '横屏' : '竖屏'})`;
      this.#fit(prevOrientation !== landscape);
      if (s.templateMode) this.preview.draw(s.cropRect);
    } else {
      this.#fitted = null;
    }
    updateLive(s);
  }

  #hideLoupe() {
    const loupe = $('loupe');
    if (loupe) loupe.hidden = true;
  }

  #updateLoupe(event, point, hex) {
    const loupe = $('loupe'), canvas = $('loupeCanvas'), tag = $('loupeTag');
    if (!loupe || !canvas) return;
    if (!(this.s.templateMode || this.s.eyedropper)) {
      loupe.hidden = true;
      return;
    }
    if (!this.preview.drawLoupe(canvas, point.x, point.y, 9)) {
      loupe.hidden = true;
      return;
    }
    loupe.hidden = false;
    loupe.style.left = Math.min(window.innerWidth - 134, event.clientX + 18) + 'px';
    loupe.style.top = Math.max(58, event.clientY - 62) + 'px';
    if (tag) tag.textContent = this.s.eyedropper && hex ? `${point.x},${point.y} ${hex}` : `${point.x}, ${point.y}`;
  }

  #validPointer() {
    const s = this.s, d = device(s), frame = this.preview.frame;
    return s.section === 'devices' && s.deviceMode === 'single' && s.connected && !s.busy && frame &&
      d?.session?.session_id === frame.sessionId && d.online &&
      (s.templateMode ? !!this.#snapshot && !s.snapshotLoading :
        s.eyedropper ? true :
        able(s, d) && !s.controlBusy && this.preview.status === 'ready');
  }

  #pointerDown(event) {
    if (event.button === 0 && !this.s.templateMode && !this.s.eyedropper &&
        this.s.controlBusy && event.currentTarget === this.preview.surface) {
      this.cb.toast('控制尚未完成', '本次点击未发送，请等待当前操作结束。', true);
      return;
    }
    if (event.button !== 0 || this.#gesture || !this.#validPointer()) return;
    event.preventDefault();
    const surface = event.currentTarget, frame = this.preview.frame;
    if (surface !== this.preview.surface) return;
    const rect = surface.getBoundingClientRect();
    if (!rect.width || !rect.height) return;
    const start = surfacePoint(rect, event, frame.width, frame.height);
    if (this.s.eyedropper) {
      const hex = this.preview.samplePixel(start.x, start.y) || '';
      this.s.lastPick = {x: start.x, y: start.y, hex};
      const text = hex ? `${start.x}, ${start.y} ${hex}` : `${start.x}, ${start.y}`;
      navigator.clipboard?.writeText(text).catch(() => {});
      this.cb.toast('已吸取坐标与色值', `(${start.x}, ${start.y})${hex ? ' · ' + hex : ''}（已复制）`);
      this.#updateCaption(start, hex);
      return;
    }
    this.preview.hold();
    this.#gesture = {
      pointerId: event.pointerId, surface, rect, start,
      clientX: event.clientX, clientY: event.clientY,
      started: performance.now(),
      sessionId: frame.sessionId, id: frame.id, width: frame.width, height: frame.height,
    };
    surface.setPointerCapture(event.pointerId);
    this.#pointerMove(event);
  }

  #updateCaption(point, hex) {
    if ($('coordinates')) $('coordinates').textContent = `(${point.x}, ${point.y})${hex ? ' · ' + hex : ''}`;
    if ($('coordSwatch')) {
      $('coordSwatch').style.background = hex || 'transparent';
      $('coordSwatch').hidden = !hex;
    }
  }

  #pointerMove(event) {
    const surface = event.currentTarget, frame = this.preview.frame;
    if (surface.hidden || surface !== this.preview.surface || !frame) return;
    const g = this.#gesture;
    const point = g && g.pointerId === event.pointerId ?
      surfacePoint(g.rect, event, g.width, g.height) :
      surfacePoint(surface.getBoundingClientRect(), event, frame.width, frame.height);
    const hex = this.s.eyedropper ? this.preview.samplePixel(point.x, point.y) : null;
    this.#updateCaption(point, hex);
    this.#updateLoupe(event, point, hex);

    if (g && g.pointerId === event.pointerId) {
      if (this.s.templateMode) {
        this.s.cropRect = bounds(g.start, point);
        this.preview.draw(this.s.cropRect);
        this.paintCropPreview();
      } else if (Math.hypot(event.clientX - g.clientX, event.clientY - g.clientY) >= 6) {
        const layer = $('gestureOverlay');
        if (layer) {
          this.#syncOverlayGeometry(layer, surface, frame);
          const color = getComputedStyle(document.documentElement).getPropertyValue('--accent').trim() || '#3b82f6';
          layer.innerHTML = `<line x1="${g.start.x}" y1="${g.start.y}" x2="${point.x}" y2="${point.y}" stroke="${color}" stroke-width="3" stroke-linecap="round" vector-effect="non-scaling-stroke"/><circle cx="${g.start.x}" cy="${g.start.y}" r="5" fill="${color}"/><circle cx="${point.x}" cy="${point.y}" r="6" fill="none" stroke="${color}" stroke-width="2.5" vector-effect="non-scaling-stroke"/>`;
          layer.removeAttribute('hidden');
        }
      }
    }
  }

  #spawnRipple(surface, clientX, clientY) {
    const wrap = $('screenWrap');
    if (!wrap) return;
    const wr = wrap.getBoundingClientRect();
    const ripple = document.createElement('div');
    ripple.className = 'ripple';
    ripple.style.left = (clientX - wr.left) + 'px';
    ripple.style.top = (clientY - wr.top) + 'px';
    wrap.append(ripple);
    setTimeout(() => ripple.remove(), 440);
  }

  #pointerUp(event) {
    const g = this.#gesture;
    if (!g || g.pointerId !== event.pointerId) return;
    this.#gesture = null;
    const end = surfacePoint(g.rect, event, g.width, g.height);
    if (g.surface.hasPointerCapture(event.pointerId)) g.surface.releasePointerCapture(event.pointerId);
    const gLayer = $('gestureOverlay');
    if (gLayer) { gLayer.replaceChildren(); gLayer.setAttribute('hidden', ''); }
    const frame = this.preview.frame;
    if (!frame || g.surface !== this.preview.surface || frame.sessionId !== g.sessionId ||
        frame.width !== g.width || frame.height !== g.height) {
      this.preview.resume();
      this.cb.toast('画面已变化', '请根据新画面重新操作。', true);
      this.cb.gestureEnded();
      return;
    }
    if (this.s.templateMode) {
      const rect = bounds(g.start, end);
      if (rect.x2 - rect.x1 < 4 || rect.y2 - rect.y1 < 4) {
        this.cb.toast('选区太小', '请拖动至少 4 × 4 像素的矩形。', true);
        this.s.cropRect = null;
        this.preview.draw();
      } else {
        this.s.cropRect = rect;
        this.s.cropOverwrite = '';
        this.s.cropError = '';
        this.preview.draw(rect);
      }
      this.cb.renderPanel();
      this.paintCropPreview();
    } else {
      this.preview.resume();
      const moved = Math.hypot(event.clientX - g.clientX, event.clientY - g.clientY) >= 5;
      if (!moved) this.#spawnRipple(g.surface, event.clientX, event.clientY);
      const action = moved ? {
        type: 'swipe', x1: g.start.x, y1: g.start.y, x2: end.x, y2: end.y,
        duration_ms: Math.round(Math.max(80, Math.min(1500, performance.now() - g.started))),
      } : {type: 'tap', x: g.start.x, y: g.start.y};
      this.cb.control(g.id, g.sessionId, {...action, frame_width: g.width, frame_height: g.height},
        moved ? '滑动' : `点击 (${g.start.x}, ${g.start.y})`);
    }
    this.cb.gestureEnded();
  }

  paintCropPreview() {
    const canvas = $('cropMini'), frame = this.preview.frame, rect = this.s.cropRect;
    if (!canvas || !frame?.image || !rect) return;
    const width = rect.x2 - rect.x1, height = rect.y2 - rect.y1;
    if (width <= 0 || height <= 0) return;
    canvas.width = width;
    canvas.height = height;
    canvas.getContext('2d').drawImage(frame.image, rect.x1, rect.y1, width, height, 0, 0, width, height);
    if ($('cropDimText')) $('cropDimText').textContent = `${width} × ${height} px`;
  }

  updateCropCoord(key, rawValue) {
    const snap = this.#snapshot;
    if (!snap || !this.s.cropRect) return;
    const val = parseInt(rawValue, 10);
    if (!Number.isFinite(val)) return;
    const r = {...this.s.cropRect};
    if (key === 'x1') r.x1 = Math.max(0, Math.min(r.x2 - 4, val));
    if (key === 'y1') r.y1 = Math.max(0, Math.min(r.y2 - 4, val));
    if (key === 'x2') r.x2 = Math.max(r.x1 + 4, Math.min(snap.width, val));
    if (key === 'y2') r.y2 = Math.max(r.y1 + 4, Math.min(snap.height, val));
    this.s.cropRect = r;
    this.preview.draw(r);
    this.paintCropPreview();
  }

  cancelGesture() {
    const g = this.#gesture;
    this.#gesture = null;
    if (g && g.surface.hasPointerCapture(g.pointerId)) g.surface.releasePointerCapture(g.pointerId);
    const gLayer = $('gestureOverlay');
    if (gLayer) { gLayer.replaceChildren(); gLayer.setAttribute('hidden', ''); }
    this.preview.draw(this.s.templateMode ? this.s.cropRect : null);
    if (!this.s.templateMode) this.preview.resume();
    if (g) this.cb.gestureEnded();
  }

  cancelSelection() {
    const s = this.s;
    this.#capture?.abort();
    this.#capture = null;
    clearTimeout(this.#expiry);
    clearInterval(this.#ttlTimer);
    this.#ttlTimer = 0;
    if (this.#snapshot) api.releaseSnapshot(this.#snapshot.id);
    const hadSnapshot = s.templateMode || this.#snapshot;
    this.#snapshot = null;
    s.templateMode = false;
    s.snapshotLoading = false;
    s.snapshotExpiresAt = 0;
    s.cropRect = null;
    s.cropOverwrite = '';
    s.cropError = '';
    this.#hideLoupe();
    this.cancelGesture();
    if (hadSnapshot) this.preview.stop();
  }

  hide() {
    this.matchOverlay.stop();
    clearTimeout(this.#flashTimer);
    this.#resizeObserver?.disconnect();
    this.#observedWrap = null;
    this.#fitted = null;
    this.#hideLoupe();
    this.cancelSelection();
    this.preview.stop();
  }

  async toggleSelection() {
    if (this.s.templateMode) {
      this.cancelSelection();
      this.cb.render(true);
      return;
    }
    await this.captureSelection();
  }

  #startTtlTick() {
    clearInterval(this.#ttlTimer);
    const tick = () => {
      const rem = Math.max(0, this.s.snapshotExpiresAt - Date.now());
      const secs = Math.ceil(rem / 1000);
      const min = String(Math.floor(secs / 60)).padStart(2, '0');
      const sec = String(secs % 60).padStart(2, '0');
      if ($('ttlText')) $('ttlText').textContent = `${min}:${sec}`;
      if ($('ttlFill')) $('ttlFill').style.width = `${Math.max(0, Math.min(100, rem / SNAPSHOT_TTL_MS * 100))}%`;
    };
    tick();
    this.#ttlTimer = setInterval(tick, 500);
  }

  async captureSelection() {
    const s = this.s, d = device(s);
    if (s.busy || !s.connected || !d?.online || !d.session) {
      this.cb.toast('请选择已建立采集的在线设备', '', true);
      return;
    }
    this.cancelSelection();
    s.eyedropper = false;
    s.panelCollapsed = false;
    const chosen = previewChoice(s, d);
    if (chosen.mode === 'off') s.previewChoices.set(d.id, {...chosen, mode: 'five'});
    const controller = new AbortController();
    this.#capture = controller;
    s.templateMode = true;
    s.snapshotLoading = true;
    s.cropPath = s.cropPath || 'new-template.png';
    this.preview.hold(true);
    this.cb.render(true);
    const sessionId = d.session.session_id;
    let snapshotId;
    let image;
    try {
      const result = await api.post(webDevicePath(d.id) + '/snapshot', {
        session_id: sessionId,
      }, {format: 'blob', signal: controller.signal, timeout: 8000});
      snapshotId = result.headers.get('x-scrcpyforge-snapshot-id');
      if (!snapshotId || result.headers.get('x-scrcpyforge-session-id') !== sessionId) {
        throw new Error('冻结会话与选中设备不一致');
      }
      image = await decodeImage(result.data);
      if (controller.signal.aborted || this.#capture !== controller ||
          device(s)?.session?.session_id !== sessionId || s.section !== 'devices') return;
      const width = image.width || image.naturalWidth, height = image.height || image.naturalHeight;
      this.#snapshot = {id: snapshotId, sessionId, deviceId: d.id, width, height};
      this.preview.freeze({image, width, height, id: d.id, sessionId});
      image = null;
      snapshotId = null;
      s.snapshotLoading = false;
      s.snapshotExpiresAt = Date.now() + 115000;
      this.#startTtlTick();
      this.#expiry = setTimeout(() => {
        this.cancelSelection();
        this.cb.render(true);
        this.cb.toast('冻结源帧已过期', '请重新获取画面后框选。', true);
      }, 115000);
      this.cb.render(true);
    } catch (error) {
      if (!controller.signal.aborted) {
        this.cancelSelection();
        this.cb.render(true);
        this.cb.error('无法冻结模板源帧', error);
      }
    } finally {
      if (this.#capture === controller) this.#capture = null;
      disposeImage(image);
      if (snapshotId) api.releaseSnapshot(snapshotId);
    }
  }

  async saveCrop(testAfter = false) {
    const s = this.s, snapshot = this.#snapshot, rect = s.cropRect;
    if (!snapshot || !rect || s.busy) return;
    let path = ($('cropPathInput')?.value ?? s.cropPath ?? '').trim();
    if (!path || /[\\\x00-\x1f\x7f]/.test(path) || path.split('/').some(part => !part || part.startsWith('.'))) {
      s.cropError = '请输入有效的相对路径，不能包含隐藏目录或上级目录。';
      this.cb.renderPanel();
      return;
    }
    if (!path.split('/').at(-1).includes('.')) path += '.png';
    if (!path.endsWith('.png')) {
      s.cropError = '仅支持 .png 模板。';
      this.cb.renderPanel();
      return;
    }
    const overwrite = s.cropOverwrite === path;
    s.busy = '保存模板';
    s.cropPath = path;
    s.cropError = '';
    this.cb.renderPanel();
    try {
      const response = await api.post(webDevicePath(snapshot.deviceId) + '/region', {
        session_id: snapshot.sessionId, snapshot_id: snapshot.id,
        frame_width: snapshot.width, frame_height: snapshot.height,
        path, overwrite, ...rect,
      });
      const saved = response.data.path || path;
      this.#snapshot = null;
      this.cancelSelection();
      this.cb.log('保存模板：' + saved, '操作', device(s));
      this.cb.toast('模板已保存到全局模板库', saved);
      this.cb.onSavedTemplate?.(saved, testAfter);
    } catch (error) {
      if (error.status === 409 && error.message.includes('already exists')) {
        s.cropOverwrite = path;
        s.cropError = '同名模板已存在，再次点击即可覆盖保存。';
      } else if (error.status === 401) {
        this.cb.authExpired();
      } else {
        s.cropError = errorMessage(error);
      }
    } finally {
      s.busy = '';
      this.cb.render(true);
    }
  }
}
