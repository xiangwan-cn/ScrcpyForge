// Device workspace: original-pixel gestures, independent preview scheduling,
// and short-lived frozen frames for exact template selection.
import {api, errorMessage, webDevicePath} from './api.js';
import {Preview, bounds, surfacePoint, fitSurface, decodeImage, disposeImage} from './preview.js';
import {MatchOverlay} from './match_overlay.js';
import {$, able, device, previewChoice, targetFPS, updateLive} from './views.js';

export class Workspace {
  #gesture = null;
  #capture = null;
  #snapshot = null;
  #expiry = 0;
  #pendingCrop = null;
  #overwritePath = '';
  #lastDisplay = 0;
  #displayKey = '';
  #bound = new WeakSet();
  #resizeObserver = null;
  #observedStage = null;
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

  configure() {
    const s = this.s, d = device(s);
    const mode = d ? previewChoice(s, d) : null;
    const visible = s.authorized && s.connected && !document.hidden && s.view === 'devices' &&
      d?.online && d.session && mode.mode !== 'off';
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
      surface.addEventListener('pointercancel', () => this.cancelGesture());
      surface.addEventListener('lostpointercapture', () => {
        if (this.#gesture) this.cancelGesture();
      });
      surface.addEventListener('contextmenu', e => e.preventDefault());
    }
    const stage = $('screenStage');
    if (stage !== this.#observedStage) {
      this.#resizeObserver?.disconnect();
      this.#observedStage = stage;
      this.#fitted = null;
      if (stage && typeof ResizeObserver !== 'undefined') {
        this.#resizeObserver = new ResizeObserver(() => this.#fit(true));
        this.#resizeObserver.observe(stage);
      }
    }
    this.#fit();
  }

  refresh() { this.preview.refresh(); }
  refreshStats() { this.#display(true); }
  refreshOverlay() { this.#syncMatchOverlay(); }

  #syncMatchOverlay() {
    const s = this.s, d = device(s), frame = this.preview.frame;
    const surface = this.preview.surface, layer = $('matchOverlay');
    const direct = this.preview.transport === 'h264';
    const supported = !direct || !surface ||
      typeof surface.requestVideoFrameCallback === 'function';
    const available = s.authorized && s.connected && !document.hidden &&
      s.view === 'devices' && s.previewActive && !s.templateMode &&
      d?.running && d.session && supported;
    const toggle = $('matchOverlayToggle');
    if (toggle) {
      if (toggle.disabled !== !available) toggle.disabled = !available;
      const pressed = String(!!s.showMatches);
      const label = s.showMatches ? '匹配框：开' : '匹配框：关';
      if (toggle.getAttribute('aria-pressed') !== pressed) toggle.setAttribute('aria-pressed', pressed);
      if (toggle.textContent !== label) toggle.textContent = label;
      const title = supported ? '仅显示脚本已有的成功模板匹配结果' :
        '当前浏览器不支持直传画面同步，可选择 JPEG 预览';
      if (toggle.title !== title) toggle.title = title;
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

  #fit(force = false) {
    const frame = this.preview.frame, stage = $('screenStage'), surface = this.preview.surface;
    if (!frame || !stage || !surface) return;
    const previous = this.#fitted;
    if (!force && previous?.stage === stage && previous.surface === surface &&
        previous.width === frame.width && previous.height === frame.height) return;
    this.#fitted = {stage, surface, width: frame.width, height: frame.height};
    stage.classList.toggle('portrait', frame.height > frame.width);
    fitSurface(surface, stage, frame.width, frame.height);
    this.matchOverlay.fit();
  }

  #display(force = false) {
    const s = this.s, frame = this.preview.frame;
    const transport = this.preview.transport, fallback = this.preview.fallbackReason;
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
      $('stageLoading').hidden = !!frame;
      $('stageLoadingTitle').textContent = s.snapshotLoading ? '正在冻结源帧' :
        this.preview.status === 'error' ? '暂未获取画面' :
        transport === 'h264' ? '正在连接 H264 原码流' : '正在获取画面';
      $('stageLoadingText').textContent = this.preview.status === 'error' ?
        this.preview.error : fallback ? '直传不可用，自动切换 JPEG：' + fallback :
        '等待当前采集会话的最新帧。';
    }
    if ($('stageBadge')) {
      const fps = s.previewStats.fpsKnown === false ? '—' : s.previewStats.fps.toFixed(1);
      const notice = s.previewStats.notice;
      $('stageBadge').textContent = s.snapshotLoading ? '正在冻结' :
        s.templateMode ? '冻结源帧 · 框选' :
        this.preview.status === 'error' ? '画面暂未更新' :
        `${transport === 'h264' ? 'H264 直传' : 'JPEG'} · ${fps} FPS${notice ? ' · ' + notice : ''}${fallback ? ' · 已回退' : ''}`;
      $('stageBadge').title = [fallback, notice,
        Number.isFinite(s.previewStats.bufferMs) ? `播放缓冲 ${Math.round(s.previewStats.bufferMs)} ms` : ''
      ].filter(Boolean).join('；');
    }
    const d = device(s);
    if ($('previewPill') && s.previewActive && d) {
      const choice = previewChoice(s, d);
      $('previewPill').textContent = choice.mode === 'five' ? '每 5 秒 · 0.2 FPS' :
        transport === 'h264' ? 'H264 · 跟随采集' : `JPEG · ${targetFPS(s, d)} FPS`;
    }
    if ($('transportLabel')) {
      $('transportLabel').textContent = transport === 'h264' && s.previewActive ? 'H264 原码流 · 浏览器解码' :
        fallback && s.previewActive ? '自动回退 JPEG · 按需生成' : '共享 JPEG · 按需生成';
    }
    if (frame) {
      if ($('frameSize')) $('frameSize').textContent = `${frame.width} × ${frame.height}`;
      this.#fit();
    } else this.#fitted = null;
    updateLive(s);
  }

  #validPointer() {
    const s = this.s, d = device(s), frame = this.preview.frame;
    return s.view === 'devices' && s.connected && !s.busy && frame &&
      d?.session?.session_id === frame.sessionId && d.online &&
      (s.templateMode ? !!this.#snapshot && !s.snapshotLoading :
        able(s, d) && !s.controlBusy && this.preview.status === 'ready');
  }

  #pointerDown(event) {
    if (event.button === 0 && this.s.controlBusy && event.currentTarget === this.preview.surface) {
      this.cb.toast('控制尚未完成', '本次点击未发送，请等待当前操作结束。', true);
      return;
    }
    if (event.button !== 0 || this.#gesture || !this.#validPointer()) return;
    event.preventDefault();
    const surface = event.currentTarget, frame = this.preview.frame;
    if (surface !== this.preview.surface) return;
    const rect = surface.getBoundingClientRect();
    if (!rect.width || !rect.height) return;
    this.preview.hold();
    this.#gesture = {
      pointerId: event.pointerId, surface, rect,
      start: surfacePoint(rect, event, frame.width, frame.height), clientX: event.clientX, clientY: event.clientY,
      started: performance.now(),
      sessionId: frame.sessionId, id: frame.id, width: frame.width, height: frame.height,
    };
    surface.setPointerCapture(event.pointerId);
    this.#pointerMove(event);
  }

  #pointerMove(event) {
    const surface = event.currentTarget, frame = this.preview.frame;
    if (surface.hidden || surface !== this.preview.surface || !frame) return;
    const g = this.#gesture;
    const point = g && g.pointerId === event.pointerId ?
      surfacePoint(g.rect, event, g.width, g.height) :
      surfacePoint(surface.getBoundingClientRect(), event, frame.width, frame.height);
    if ($('coordinates')) $('coordinates').textContent = `X ${point.x}　Y ${point.y}`;
    if (this.s.templateMode && this.#gesture?.pointerId === event.pointerId) {
      this.preview.draw(bounds(this.#gesture.start, point));
    }
  }

  #pointerUp(event) {
    const g = this.#gesture;
    if (!g || g.pointerId !== event.pointerId) return;
    this.#gesture = null;
    const end = surfacePoint(g.rect, event, g.width, g.height);
    if (g.surface.hasPointerCapture(event.pointerId)) g.surface.releasePointerCapture(event.pointerId);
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
      this.preview.draw(rect);
      if (rect.x2 - rect.x1 < 4 || rect.y2 - rect.y1 < 4) {
        this.cb.toast('选区太小', '请拖动至少 4 × 4 像素的矩形。', true);
        this.preview.draw();
      } else this.#showCrop(rect);
    } else {
      this.preview.resume();
      const moved = Math.hypot(event.clientX - g.clientX, event.clientY - g.clientY) >= 5;
      const action = moved ? {
        type: 'swipe', x1: g.start.x, y1: g.start.y, x2: end.x, y2: end.y,
        duration_ms: Math.round(Math.max(80, Math.min(1500, performance.now() - g.started))),
      } : {type: 'tap', x: g.start.x, y: g.start.y};
      this.cb.control(g.id, g.sessionId, {...action, frame_width: g.width, frame_height: g.height},
        moved ? '滑动' : `点击 (${g.start.x}, ${g.start.y})`);
    }
    this.cb.gestureEnded();
  }

  cancelGesture() {
    const g = this.#gesture;
    this.#gesture = null;
    if (g && g.surface.hasPointerCapture(g.pointerId)) g.surface.releasePointerCapture(g.pointerId);
    this.preview.draw();
    if (!this.s.templateMode) this.preview.resume();
    if (g) this.cb.gestureEnded();
  }

  cancelSelection() {
    const s = this.s;
    this.#capture?.abort();
    this.#capture = null;
    clearTimeout(this.#expiry);
    if (this.#snapshot) api.releaseSnapshot(this.#snapshot.id);
    const hadSnapshot = s.templateMode || this.#snapshot;
    this.#snapshot = null;
    this.#pendingCrop = null;
    this.#overwritePath = '';
    s.templateMode = false;
    s.snapshotLoading = false;
    if ($('cropModal').open) $('cropModal').close();
    // Drop crop canvas's backing pixels as well as the preview bitmap.
    $('cropCanvas').width = $('cropCanvas').height = 1;
    this.cancelGesture();
    if (hadSnapshot) this.preview.stop();
  }

  hide() {
    this.matchOverlay.stop();
    this.#resizeObserver?.disconnect();
    this.#observedStage = null;
    this.#fitted = null;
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

  async captureSelection() {
    const s = this.s, d = device(s);
    if (s.busy || !s.connected || !d?.online || !d.session) {
      this.cb.toast('请选择已建立采集的在线设备', '', true);
      return;
    }
    this.cancelSelection();
    const chosen = previewChoice(s, d);
    if (chosen.mode === 'off') s.previewChoices.set(d.id, {...chosen, mode: 'five'});
    const controller = new AbortController();
    this.#capture = controller;
    s.templateMode = true;
    s.snapshotLoading = true;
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
          device(s)?.session?.session_id !== sessionId || s.view !== 'devices') return;
      const width = image.width || image.naturalWidth, height = image.height || image.naturalHeight;
      this.#snapshot = {id: snapshotId, sessionId, deviceId: d.id, width, height};
      this.preview.freeze({image, width, height, id: d.id, sessionId});
      image = null;
      snapshotId = null;
      s.snapshotLoading = false;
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

  #showCrop(rect) {
    const frame = this.preview.frame, snapshot = this.#snapshot;
    if (!frame || !snapshot) return;
    const width = rect.x2 - rect.x1, height = rect.y2 - rect.y1;
    const canvas = $('cropCanvas');
    canvas.width = width;
    canvas.height = height;
    canvas.getContext('2d').drawImage(frame.image, rect.x1, rect.y1, width, height, 0, 0, width, height);
    this.#pendingCrop = {...rect};
    this.#overwritePath = '';
    $('cropInfo').textContent = `${width} × ${height} 原始像素 · (${rect.x1}, ${rect.y1}) → (${rect.x2}, ${rect.y2})`;
    $('cropError').textContent = '';
    $('cropModal').querySelector('[data-action="save-crop"]').textContent = '保存模板';
    if (!$('cropModal').open) $('cropModal').showModal();
    $('templateName').focus();
    $('templateName').select();
  }

  cancelCrop() {
    if ($('cropModal').open) $('cropModal').close();
    this.#pendingCrop = null;
    this.#overwritePath = '';
    $('cropCanvas').width = $('cropCanvas').height = 1;
    this.preview.draw();
  }

  async saveCrop() {
    const s = this.s, snapshot = this.#snapshot, rect = this.#pendingCrop;
    if (!snapshot || !rect || s.busy) return;
    let path = $('templateName').value.trim();
    const errorNode = $('cropError');
    if (!path || /[\\\x00-\x1f\x7f]/.test(path) || path.split('/').some(part => !part || part.startsWith('.'))) {
      errorNode.textContent = '请输入有效的相对路径，不能包含隐藏目录或上级目录。';
      return;
    }
    if (!path.split('/').at(-1).includes('.')) path += '.png';
    if (!path.endsWith('.png')) {
      errorNode.textContent = '仅支持 .png 模板。';
      return;
    }
    const overwrite = this.#overwritePath === path;
    s.busy = '保存模板';
    const controls = $('cropModal').querySelectorAll('button, input');
    controls.forEach(el => el.disabled = true);
    errorNode.textContent = '';
    try {
      const response = await api.post(webDevicePath(snapshot.deviceId) + '/region', {
        session_id: snapshot.sessionId, snapshot_id: snapshot.id,
        frame_width: snapshot.width, frame_height: snapshot.height,
        path, overwrite, ...rect,
      });
      const saved = response.data.path || path;
      // The server removes a successful snapshot; cancel releases local data.
      this.#snapshot = null;
      this.cancelSelection();
      this.cb.log('保存模板：' + saved, '操作', device(s));
      this.cb.toast('模板已保存', saved);
    } catch (error) {
      if (error.status === 409 && error.message.includes('already exists')) {
        this.#overwritePath = path;
        errorNode.textContent = '同名模板已存在。如需替换，请再次点击覆盖保存。';
        $('cropModal').querySelector('[data-action="save-crop"]').textContent = '覆盖保存';
      } else if (error.status === 401) this.cb.authExpired();
      else errorNode.textContent = errorMessage(error);
    } finally {
      s.busy = '';
      controls.forEach(el => el.disabled = false);
      this.cb.render(true);
    }
  }
}
