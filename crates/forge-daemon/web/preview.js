// One selected-device preview, with bounded H264 direct playback or one
// JPEG request in flight. Neither changes the shared PD/capture settings.
import {api, devicePath} from './api.js';
import {DirectPreview} from './direct_preview.js';

export async function decodeImage(blob) {
  if ('createImageBitmap' in window) {
    return createImageBitmap(blob);
  }
  const url = URL.createObjectURL(blob);
  try {
    const img = new Image();
    img.src = url;
    await img.decode();
    return img;
  } finally { URL.revokeObjectURL(url); }
}

export function disposeImage(image) { image?.close?.(); }

export class Preview {
  #timer = 0;
  #request = null;
  #generation = 0;
  #context = null;
  #canvas = null;
  #videoSlot = null;
  #direct = null;
  #transport = 'jpeg';
  #fallbackReason = '';
  #directRestarts = 0;
  #directStarted = 0;
  #etag = '';
  #held = false;
  #frozen = false;
  #samples = [];
  #lastChecked = 0;
  #frame = null;
  #probeCanvas = null;
  #state = 'idle';
  #error = '';

  constructor(onChange, onError) {
    this.onChange = onChange;
    this.onError = onError;
  }

  get frame() { return this.#direct?.frame || this.#frame; }
  get surface() { return this.#direct?.element || this.#canvas; }
  get transport() { return this.#transport; }
  get directPreviewId() { return this.#direct?.previewId || ''; }
  get fallbackReason() { return this.#fallbackReason; }
  get frozen() { return this.#frozen; }
  get status() { return this.#direct?.status || this.#state; }
  get error() { return this.#error; }
  get lastChecked() { return this.#lastChecked; }

  stats() {
    if (this.#direct) return this.#direct.stats();
    if (this.#transport === 'h264') return {fps: 0, mbps: 0};
    const now = performance.now();
    this.#samples = this.#samples.filter(sample => sample.time > now - 5000);
    if (!this.#context || this.#held || this.#frozen) return {fps: 0, mbps: 0};
    // Measured delivered images and payload bytes over a five-second window.
    return {
      fps: this.#samples.length / 5,
      mbps: this.#samples.reduce((n, sample) => n + sample.bytes, 0) * 8 / 5_000_000,
    };
  }

  #cancel() {
    clearTimeout(this.#timer);
    this.#timer = 0;
    this.#generation++;
    this.#request?.abort();
    this.#request = null;
  }

  #clearFrame() {
    disposeImage(this.#frame?.image);
    this.#frame = null;
    this.#etag = '';
    this.#lastChecked = 0;
    this.#samples = [];
  }

  #stopDirect() {
    if (this.#direct) {
      this.#videoSlot = this.#direct.element;
      this.#direct.stop();
      this.#direct = null;
    }
  }

  stop() {
    this.#cancel();
    this.#stopDirect();
    this.#transport = 'jpeg';
    this.#fallbackReason = '';
    this.#directRestarts = 0;
    this.#context = null;
    this.#held = false;
    this.#frozen = false;
    this.#clearFrame();
    this.#state = 'idle';
    this.#error = '';
    this.draw();
    this.onChange();
  }

  configure(context) {
    if (!context) {
      if (this.#context || this.frame) this.stop();
      return;
    }
    const previous = this.#context;
    const sameSession = previous?.id === context.id && previous?.sessionId === context.sessionId;
    const sameGeometry = sameSession && previous.width === context.width && previous.height === context.height;
    const sameChoice = sameGeometry && previous.mode === context.mode &&
      previous.fps === context.fps && previous.transport === context.transport &&
      previous.codec === context.codec;
    if (sameChoice && !this.#held && !this.#frozen) return;
    this.#cancel();
    this.#stopDirect();
    if (!sameGeometry) this.#clearFrame();
    if (!sameChoice) {
      this.#fallbackReason = '';
      this.#directRestarts = 0;
    }
    this.#context = context;
    this.#held = false;
    this.#frozen = false;
    this.#error = '';
    const wantsDirect = context.mode === 'live' && context.transport === 'auto';
    if (wantsDirect && context.codec === 'h264' && DirectPreview.supported()) {
      if (!this.#fallbackReason) {
        this.#startDirect();
        return;
      }
    } else if (wantsDirect) {
      this.#fallbackReason = context.codec !== 'h264' ? '当前编码不是 H264' : '浏览器不支持 H264 媒体播放';
    }
    this.#startJpeg();
  }

  #startJpeg() {
    this.#transport = 'jpeg';
    this.#state = this.#frame ? 'ready' : 'loading';
    this.#schedule(0);
    this.draw();
    this.onChange();
  }

  #startDirect() {
    const context = this.#context;
    if (!context || document.hidden || this.#held || this.#frozen) return;
    this.#cancel();
    this.#clearFrame();
    this.#transport = 'h264';
    this.#state = 'loading';
    this.#directStarted = performance.now();
    const direct = new DirectPreview(context, this.#videoSlot, () => {
      if (this.#direct === direct) this.onChange();
    }, (error, displayed) => {
      if (this.#direct !== direct) return;
      this.#videoSlot = direct.element;
      this.#direct = null;
      if (error?.status === 401) { this.onError(error); return; }
      if (!this.#context || document.hidden) return;
      // An ordinary codec/header reset or lagged subscriber can reconnect at
      // a fresh keyframe. Repeated failures fall back for this view, rather
      // than repeatedly resetting the phone's encoder.
      if (displayed && (this.#directRestarts < 1 || performance.now() - this.#directStarted > 10000)) {
        this.#directRestarts = performance.now() - this.#directStarted > 10000 ? 1 : this.#directRestarts + 1;
        const generation = this.#generation;
        this.#state = 'loading';
        this.#timer = setTimeout(() => {
          if (generation === this.#generation) this.#startDirect();
        }, 160);
        this.onChange();
        return;
      }
      this.#fallbackReason = error?.message || '直传不可用';
      this.#startJpeg();
    });
    this.#direct = direct;
    this.#videoSlot = direct.element;
    this.draw();
    this.onChange();
    direct.start();
  }

  // JPEG can freeze on a pointer gesture. Direct video keeps playing so a
  // human operation does not accumulate latency, with geometry checked at
  // pointer-up and again by the backend. Snapshot selection stops either.
  hold(snapshot = false) {
    if (this.#direct && !snapshot) return;
    if (this.#held || this.#frozen) return;
    this.#held = true;
    this.#cancel();
    if (snapshot) {
      this.#stopDirect();
      this.#transport = 'jpeg';
      this.#state = this.#frame ? 'ready' : 'loading';
      this.draw();
      this.onChange();
    }
  }

  resume() {
    if (!this.#held || this.#frozen) return;
    this.#held = false;
    if (this.#context) this.#schedule(0);
  }

  freeze(frame) {
    this.#cancel();
    this.#stopDirect();
    this.#transport = 'jpeg';
    this.#clearFrame();
    this.#frame = frame;
    this.#held = true;
    this.#frozen = true;
    this.#state = 'ready';
    this.#error = '';
    this.draw();
    this.onChange();
  }

  refresh() {
    if (this.#direct) { this.#direct.refresh(); return; }
    if (!this.#context || this.#held || this.#frozen || this.#request) return;
    clearTimeout(this.#timer);
    this.#schedule(0);
  }

  mount(canvas, video) {
    this.#canvas = canvas;
    if (this.#direct && video) {
      this.#direct.mount(video);
      this.#videoSlot = this.#direct.element;
    } else {
      this.#videoSlot = video;
      if (video) video.hidden = true;
    }
    this.draw();
  }

  draw(selection = null) {
    const canvas = this.#canvas;
    if (!canvas || !canvas.isConnected) return;
    if (this.#transport === 'h264') { canvas.hidden = true; return; }
    const frame = this.#frame;
    canvas.hidden = !frame;
    if (!frame) return;
    if (canvas.width !== frame.width) canvas.width = frame.width;
    if (canvas.height !== frame.height) canvas.height = frame.height;
    const ctx = canvas.getContext('2d', {alpha: false});
    ctx.drawImage(frame.image, 0, 0);
    if (selection) {
      const {x1, y1, x2, y2} = selection;
      const w = x2 - x1, h = y2 - y1;
      ctx.fillStyle = '#08141c88';
      ctx.fillRect(0, 0, frame.width, y1);
      ctx.fillRect(0, y2, frame.width, frame.height - y2);
      ctx.fillRect(0, y1, x1, h);
      ctx.fillRect(x2, y1, frame.width - x2, h);
      ctx.lineWidth = Math.max(2, (frame.width / (canvas.clientWidth || frame.width)) * 2);
      ctx.strokeStyle = getComputedStyle(document.documentElement).getPropertyValue('--accent').trim() || '#3b82f6';
      ctx.strokeRect(x1, y1, w, h);
    }
  }

  samplePixel(x, y) {
    const frame = this.frame;
    if (!frame || !frame.image) return null;
    try {
      const probe = this.#probeCanvas || (this.#probeCanvas = document.createElement('canvas'));
      probe.width = 1;
      probe.height = 1;
      const ctx = probe.getContext('2d', {willReadFrequently: true});
      ctx.drawImage(frame.image, x, y, 1, 1, 0, 0, 1, 1);
      const data = ctx.getImageData(0, 0, 1, 1).data;
      return '#' + [data[0], data[1], data[2]].map(v => v.toString(16).padStart(2, '0')).join('').toUpperCase();
    } catch {
      return null;
    }
  }

  drawLoupe(targetCanvas, x, y, radius = 9) {
    const frame = this.frame;
    if (!frame || !frame.image || !targetCanvas) return false;
    try {
      const ctx = targetCanvas.getContext('2d');
      ctx.imageSmoothingEnabled = false;
      ctx.clearRect(0, 0, targetCanvas.width, targetCanvas.height);
      const size = radius * 2 + 1;
      ctx.drawImage(frame.image, x - radius, y - radius, size, size, 0, 0, targetCanvas.width, targetCanvas.height);
      return true;
    } catch {
      return false;
    }
  }

  #schedule(delay) {
    if (this.#transport !== 'jpeg' || !this.#context || this.#held || this.#frozen || document.hidden) return;
    clearTimeout(this.#timer);
    this.#timer = setTimeout(() => this.#tick(), delay);
  }

  async #tick() {
    const context = this.#context;
    if (this.#transport !== 'jpeg' || !context || this.#held || this.#frozen || document.hidden || this.#request) return;
    const generation = this.#generation;
    const controller = new AbortController();
    this.#request = controller;
    const started = performance.now();
    let failed = false;
    const current = () => generation === this.#generation && !controller.signal.aborted;
    try {
      const result = await api.get(devicePath(context.id) + '/frame.jpg', {
        format: 'blob', etag: this.#etag, signal: controller.signal, timeout: 6500,
      });
      if (!current()) return;
      if (result.headers.get('x-scrcpyforge-session-id') !== context.sessionId) {
        throw new Error('采集会话已变化，等待设备状态刷新');
      }
      this.#lastChecked = Date.now();
      if (result.status !== 304) {
        const image = await decodeImage(result.data);
        if (!current()) { disposeImage(image); return; }
        const width = image.width || image.naturalWidth, height = image.height || image.naturalHeight;
        const old = this.#frame?.image;
        this.#frame = {image, width, height, id: context.id, sessionId: context.sessionId,
          frameSeq: result.headers.get('x-scrcpyforge-frame-seq') || ''};
        this.#etag = result.headers.get('etag') || '';
        this.#samples.push({time: performance.now(), bytes: result.data.size});
        disposeImage(old);
        this.draw();
      }
      this.#state = 'ready';
      this.#error = '';
      this.onChange();
    } catch (error) {
      if (!current()) return;
      failed = true;
      this.#state = 'error';
      this.#error = error.message || '画面获取失败';
      this.onChange();
      this.onError(error);
    } finally {
      if (generation === this.#generation) {
        this.#request = null;
        const interval = context.mode === 'five' ? 5000 : 1000 / context.fps;
        this.#schedule(Math.max(failed ? 1200 : 0, interval - (performance.now() - started)));
      }
    }
  }
}

// The rendered surface is exactly aspect-fitted to its stage. Coordinates
// always use original media dimensions, not CSS pixels or letterbox space.
export function surfacePoint(rect, event, width, height) {
  return {
    x: Math.max(0, Math.min(width - 1, Math.floor((event.clientX - rect.left) * width / rect.width))),
    y: Math.max(0, Math.min(height - 1, Math.floor((event.clientY - rect.top) * height / rect.height))),
  };
}

export function fitSurface(surface, stage, width, height) {
  if (!surface || !stage || !width || !height) return;
  const css = getComputedStyle(stage);
  const availableWidth = stage.clientWidth - parseFloat(css.paddingLeft) - parseFloat(css.paddingRight);
  const availableHeight = stage.clientHeight - parseFloat(css.paddingTop) - parseFloat(css.paddingBottom);
  if (availableWidth <= 0 || availableHeight <= 0) return;
  const scale = Math.min(availableWidth / width, availableHeight / height);
  const w = Math.max(1, Math.floor(width * scale)), h = Math.max(1, Math.floor(height * scale));
  // Set both rendered dimensions explicitly. Browsers otherwise disagree on
  // the intrinsic sizing of very tall canvas/video replaced flex elements.
  if (surface.style.width !== w + 'px') surface.style.width = w + 'px';
  if (surface.style.height !== h + 'px') surface.style.height = h + 'px';
}

export function bounds(a, b) {
  // x2/y2 are exclusive, including the last selected source pixel.
  return {x1: Math.min(a.x, b.x), y1: Math.min(a.y, b.y), x2: Math.max(a.x, b.x) + 1, y2: Math.max(a.y, b.y) + 1};
}
