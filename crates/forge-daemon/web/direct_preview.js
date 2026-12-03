// Native, muted MSE playback of the phone's existing H264 stream. HTTP LAN
// works without WebCodecs/HTTPS. No canvas copy per displayed video frame.
import {api, webDevicePath} from './api.js';
import {PreviewRateWindow} from './preview_stats.js';

const STARTUP_TIMEOUT = 8500;
const UPDATE_TIMEOUT = 4000;
const STATS_INTERVAL = 500;
const NO_NEW_FRAME_MS = 3500;

function abortReason(signal) {
  return signal.reason || new DOMException('预览已取消', 'AbortError');
}

function awaitMediaEvent(target, event, signal, timeout, operation = null) {
  return new Promise((resolve, reject) => {
    let timer;
    function cleanup() {
      clearTimeout(timer);
      target.removeEventListener(event, complete);
      target.removeEventListener('error', fail);
      target.removeEventListener('abort', fail);
      signal.removeEventListener('abort', cancel);
    }
    function finish(callback, value) { cleanup(); callback(value); }
    function complete() { finish(resolve); }
    function fail() { finish(reject, new Error('浏览器媒体缓冲失败')); }
    function cancel() { finish(reject, abortReason(signal)); }
    if (signal.aborted) { cancel(); return; }
    target.addEventListener(event, complete, {once: true});
    target.addEventListener('error', fail, {once: true});
    target.addEventListener('abort', fail, {once: true});
    signal.addEventListener('abort', cancel, {once: true});
    timer = setTimeout(() => finish(reject, new Error('浏览器媒体缓冲超时')), timeout);
    if (operation) {
      try { operation(); } catch (error) { finish(reject, error); }
    }
  });
}

export class DirectPreview {
  #context;
  #video;
  #controller = new AbortController();
  #url = '';
  #timer = 0;
  #statsTimer = 0;
  #frameCallback = null;
  #events = [];
  #window = new PreviewRateWindow();
  #bytes = 0;
  #fallbackFrames = 0;
  #lastPresented = null;
  #lastPresentedAt = 0;
  #lastPacketAt = 0;
  #stats = {fps: 0, mbps: 0, droppedFps: null, bufferMs: null, notice: ''};
  #stopped = false;
  #frame = null;
  #previewId = '';
  #status = 'loading';

  static supported() {
    return typeof MediaSource !== 'undefined' && typeof MediaSource.isTypeSupported === 'function' &&
      MediaSource.isTypeSupported('video/mp4; codecs="avc1.42E01E"');
  }

  constructor(context, element, onChange, onFailure) {
    this.#context = context;
    this.#video = element || document.createElement('video');
    this.#video.id = 'deviceVideo';
    this.#video.muted = true;
    this.#video.autoplay = true;
    this.#video.playsInline = true;
    this.#video.controls = false;
    this.#video.disablePictureInPicture = true;
    this.onChange = onChange;
    this.onFailure = onFailure;
    this.#video.hidden = false;
    this.#video.style.width = '1px';
    this.#video.style.height = '1px';
  }

  get element() { return this.#video; }
  get frame() { return this.#frame; }
  get status() { return this.#status; }
  get previewId() { return this.#previewId; }

  mount(placeholder) {
    if (!placeholder || placeholder === this.#video) return;
    // State polls render new controls, not a new media decoder/HTTP stream.
    this.#video.className = placeholder.className;
    placeholder.replaceWith(this.#video);
    if (this.#url && this.#video.paused) this.#video.play().catch(() => {});
  }

  stats() { return this.#stats; }

  #sampleStats() {
    const v = this.#video, now = performance.now();
    const quality = v.getVideoPlaybackQuality?.();
    const hasNative = Number.isFinite(quality?.totalVideoFrames) &&
      Number.isFinite(quality?.droppedVideoFrames);
    const total = hasNative ? quality.totalVideoFrames : this.#fallbackFrames;
    const dropped = hasNative ? quality.droppedVideoFrames : 0;
    const presented = Math.max(0, total - dropped);
    if (presented !== this.#lastPresented) {
      this.#lastPresentedAt = now;
      this.#lastPresented = presented;
    }
    const rates = this.#window.sample(now, this.#bytes, total, dropped);
    const bufferMs = v.buffered.length ?
      Math.max(0, v.buffered.end(v.buffered.length - 1) - v.currentTime) * 1000 : null;
    let notice = '';
    if (this.#frame && this.#lastPacketAt && now - this.#lastPacketAt >= NO_NEW_FRAME_MS) {
      // scrcpy may legitimately stop sending frames for a static screen.
      // Report the condition without forcing an encoder restart.
      notice = '等待新画面（可能静止）';
    } else if (this.#frame && (hasNative || typeof v.requestVideoFrameCallback === 'function') && this.#lastPresentedAt &&
        now - this.#lastPresentedAt >= NO_NEW_FRAME_MS) {
      notice = '接收中，等待播放';
    }
    this.#stats = {
      ...rates,
      droppedFps: hasNative ? rates.droppedFps : null,
      bufferMs,
      notice,
      fpsKnown: hasNative || typeof v.requestVideoFrameCallback === 'function',
    };
    this.onChange();
  }

  #listen(target, type, fn) {
    target.addEventListener(type, fn);
    this.#events.push([target, type, fn]);
  }

  #frameReady() {
    const v = this.#video;
    if (this.#stopped || !v.videoWidth || !v.videoHeight || v.readyState < 2) return false;
    const changed = !this.#frame || this.#frame.width !== v.videoWidth || this.#frame.height !== v.videoHeight;
    if (changed) {
      this.#frame = {
        width: v.videoWidth, height: v.videoHeight,
        id: this.#context.id, sessionId: this.#context.sessionId,
        image: v,
      };
    }
    this.#status = 'ready';
    clearTimeout(this.#timer);
    if (changed) this.onChange();
    return true;
  }

  #watchFrames() {
    const v = this.#video;
    this.#listen(v, 'loadeddata', () => this.#frameReady());
    this.#listen(v, 'resize', () => this.#frameReady());
    this.#listen(v, 'error', () => {
      if (!this.#stopped) this.#controller.abort(new Error('浏览器无法解码 H264'));
    });
    // Use native playback-quality counters when available. No per-frame JS
    // sampling or DOM updates are needed on the normal browser path.
    if (typeof v.getVideoPlaybackQuality !== 'function' &&
        typeof v.requestVideoFrameCallback === 'function') {
      let previous = null;
      const next = (_now, metadata) => {
        if (this.#stopped) return;
        const total = metadata.presentedFrames;
        this.#fallbackFrames += Number.isFinite(total) && previous !== null &&
          total >= previous ? total - previous : 1;
        previous = Number.isFinite(total) ? total : null;
        this.#frameReady();
        this.#frameCallback = v.requestVideoFrameCallback(next);
      };
      this.#frameCallback = v.requestVideoFrameCallback(next);
    }
    this.#sampleStats();
    this.#statsTimer = setInterval(() => this.#sampleStats(), STATS_INTERVAL);
  }

  async start() {
    const signal = this.#controller.signal;
    let reader;
    let failure;
    this.#timer = setTimeout(() => {
      this.#controller.abort(new Error('直传首帧超时'));
    }, STARTUP_TIMEOUT);
    try {
      const path = webDevicePath(this.#context.id) + '/video.mp4?session_id=' +
        encodeURIComponent(this.#context.sessionId);
      const response = await api.openStream(path, signal);
      if (response.headers.get('x-scrcpyforge-session-id') !== this.#context.sessionId) {
        throw new Error('直传会话已变化');
      }
      this.#previewId = response.headers.get('x-scrcpyforge-preview-id') || '';
      const mime = response.headers.get('content-type') || '';
      if (!mime.startsWith('video/mp4') || !MediaSource.isTypeSupported(mime)) {
        throw new Error('浏览器不支持当前设备的 H264 编码参数');
      }
      if (signal.aborted) throw abortReason(signal);
      const source = new MediaSource();
      this.#url = URL.createObjectURL(source);
      const opening = awaitMediaEvent(source, 'sourceopen', signal, UPDATE_TIMEOUT);
      this.#video.src = this.#url;
      await opening;
      const buffer = source.addSourceBuffer(mime);
      this.#watchFrames();
      this.#video.play().catch(() => {});
      reader = response.body.getReader();
      while (!signal.aborted) {
        const {value, done} = await reader.read();
        if (done) throw new Error('原码流已结束');
        if (!value?.byteLength) continue;
        this.#bytes += value.byteLength;
        this.#lastPacketAt = performance.now();
        // MSE accepts partial MP4 boxes. Await updateend before appending the
        // next chunk; no unbounded JS frame queue is created.
        await awaitMediaEvent(buffer, 'updateend', signal, UPDATE_TIMEOUT,
          () => buffer.appendBuffer(value));
        const ranges = buffer.buffered;
        if (ranges.length) {
          const first = ranges.start(0), latest = ranges.end(ranges.length - 1);
          const latency = latest - this.#video.currentTime;
          if (latency > .65 && this.#video.readyState >= 2) {
            // Stay near live edge rather than replaying a slow client's queue.
            this.#video.currentTime = Math.max(ranges.start(ranges.length - 1), latest - .08);
            this.#video.playbackRate = 1;
          } else this.#video.playbackRate = latency > .25 ? 1.15 : 1;
          if (latest - first > 15 && this.#video.currentTime - first > 10) {
            await awaitMediaEvent(buffer, 'updateend', signal, UPDATE_TIMEOUT,
              () => buffer.remove(first, this.#video.currentTime - 8));
          }
        }
        this.#frameReady();
      }
      throw abortReason(signal);
    } catch (error) {
      failure = signal.aborted ? abortReason(signal) : error;
    } finally {
      // Do not await the reader's network cancellation before notifying the
      // JPEG fallback. Dropping the response releases the server's lease.
      if (reader) {
        reader.cancel().catch(() => {});
        reader.releaseLock();
      }
      if (!this.#stopped) {
        const displayed = !!this.#frame;
        this.stop();
        this.onFailure(failure || new Error('直传已结束'), displayed);
      }
    }
  }

  refresh() {
    const v = this.#video, ranges = v.buffered;
    if (ranges.length && !this.#stopped) {
      const latest = ranges.end(ranges.length - 1);
      if (latest - v.currentTime > .15) {
        v.currentTime = Math.max(ranges.start(ranges.length - 1), latest - .06);
      }
      if (v.paused) v.play().catch(() => {});
    }
  }

  stop() {
    if (this.#stopped) return;
    this.#stopped = true;
    this.#controller.abort();
    clearTimeout(this.#timer);
    clearInterval(this.#statsTimer);
    const v = this.#video;
    if (this.#frameCallback !== null && typeof v.cancelVideoFrameCallback === 'function') {
      v.cancelVideoFrameCallback(this.#frameCallback);
    }
    for (const [target, type, callback] of this.#events) target.removeEventListener(type, callback);
    this.#events = [];
    v.pause();
    v.removeAttribute('src');
    v.load();
    v.hidden = true;
    if (this.#url) URL.revokeObjectURL(this.#url);
    this.#url = '';
    this.#previewId = '';
    this.#frame = null;
    this.#status = 'idle';
  }
}
