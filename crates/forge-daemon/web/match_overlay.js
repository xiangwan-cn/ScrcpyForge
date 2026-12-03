// One passive SVG layer. Source pixels and script actions are never changed.
import {api, webDevicePath} from './api.js';

const SVG_NS = 'http://www.w3.org/2000/svg';
const MAX_RECORDS = 128;
const MAX_BOXES = 64;
const TIME_TOLERANCE_US = 1000;
const RECENT_HOLD_MS = 1200;

// The video muxer supplies its real normalized presentation timestamps.
// Never independently estimate an offset from source PTS or video latency.
export function displayedMatch(records, key, direct) {
  if (key == null) return null;
  if (records.has(key)) return records.get(key);
  if (!direct) return null;
  let result = null;
  for (const [time, snapshot] of records) {
    if (Math.abs(time - key) <= TIME_TOLERANCE_US) {
      if (result) return null;
      result = snapshot;
    }
  }
  return result;
}

function resultAge(snapshot, now) {
  return Math.max(0, Number(snapshot.age_ms) || 0) +
    Math.max(0, now - (snapshot.receivedAt ?? now));
}

// An exact positive match is solid. Sparse scans would otherwise appear for
// only one 25ms frame; a bounded, visibly historical trace makes it readable.
// It never substitutes a future result or crosses a later failed scan.
export function diagnosticMatch(records, key, direct, now) {
  if (key == null) return null;
  const exact = displayedMatch(records, key, direct);
  if (exact) {
    return exact.boxes.length && (!direct || resultAge(exact, now) <= 2000) ?
      {snapshot: exact, recent: false, remaining: 0} : null;
  }
  const current = Number(key);
  if (!Number.isFinite(current)) return null;
  let latest = null, latestKey = -Infinity;
  for (const [identity, snapshot] of records) {
    const n = Number(identity);
    if (n <= current && n > latestKey) {
      latest = snapshot;
      latestKey = n;
    }
  }
  if (!latest?.boxes.length) return null;
  const mediaAge = direct ? (current - latestKey) / 1000 : 0;
  const remaining = RECENT_HOLD_MS - Math.max(resultAge(latest, now), mediaAge);
  return remaining > 0 ? {snapshot: latest, recent: true, remaining} : null;
}

function setAttr(node, key, value) {
  const text = String(value);
  if (node.getAttribute(key) !== text) node.setAttribute(key, text);
}

export class MatchOverlay {
  #context = null;
  #key = '';
  #controller = null;
  #retry = 0;
  #surface = null;
  #layer = null;
  #records = new Map();
  #current = null;
  #frameCallback = null;
  #groups = [];
  #drawn = null;
  #drawnRecent = false;
  #expiry = 0;
  #lastResult = null;
  #frameWidth = 0;
  #frameHeight = 0;
  #clearVideo = () => {
    this.#current = null;
    this.#paint();
  };

  constructor(onAuthError) { this.onAuthError = onAuthError; }

  configure(context) {
    if (!context || !context.layer || !context.surface ||
        (context.direct && !context.previewId)) {
      this.stop();
      return;
    }
    const key = [context.id, context.sessionId, context.generation,
      context.direct ? context.previewId : 'jpeg'].join('/');
    if (this.#key !== key) {
      this.stop();
      this.#key = key;
      this.#context = context;
      this.#open();
    }
    this.#context = context;
    if (this.#layer !== context.layer) {
      this.#layer?.setAttribute('hidden', '');
      this.#layer = context.layer;
      this.#groups = [];
      this.#drawn = null;
    }
    if (this.#surface !== context.surface) {
      this.#unwatchVideo();
      this.#surface = context.surface;
      this.#current = null;
      if (context.direct) this.#watchVideo();
    }
    this.#frameWidth = context.width;
    this.#frameHeight = context.height;
    if (!context.direct) this.#current = context.frameSeq || null;
    this.fit();
    this.#paint();
  }

  fit() {
    const layer = this.#layer, surface = this.#surface;
    if (!layer || !surface || !this.#frameWidth || !this.#frameHeight) return;
    if (layer.style.width !== surface.style.width) layer.style.width = surface.style.width;
    if (layer.style.height !== surface.style.height) layer.style.height = surface.style.height;
    setAttr(layer, 'viewBox', `0 0 ${this.#frameWidth} ${this.#frameHeight}`);
    const rendered = parseFloat(surface.style.width) || this.#frameWidth;
    setAttr(layer, 'font-size', Math.max(12, 11 * this.#frameWidth / rendered));
  }

  #watchVideo() {
    const v = this.#surface;
    if (typeof v.requestVideoFrameCallback !== 'function') return;
    v.addEventListener('seeking', this.#clearVideo);
    v.addEventListener('emptied', this.#clearVideo);
    const next = (_now, metadata) => {
      if (this.#surface !== v || !this.#context?.direct) return;
      this.#current = Math.round(metadata.mediaTime * 1_000_000);
      this.#paint();
      this.#frameCallback = v.requestVideoFrameCallback(next);
    };
    this.#frameCallback = v.requestVideoFrameCallback(next);
  }

  #unwatchVideo() {
    const v = this.#surface;
    if (v) {
      if (this.#frameCallback !== null) v.cancelVideoFrameCallback?.(this.#frameCallback);
      v.removeEventListener('seeking', this.#clearVideo);
      v.removeEventListener('emptied', this.#clearVideo);
    }
    this.#frameCallback = null;
  }

  #open() {
    const context = this.#context;
    if (!context) return;
    const controller = new AbortController();
    this.#controller = controller;
    let path = webDevicePath(context.id) + '/matches?session_id=' +
      encodeURIComponent(context.sessionId);
    if (context.direct) path += '&preview_id=' + encodeURIComponent(context.previewId);
    api.events(controller.signal, message => {
      if (this.#controller !== controller) return;
      if (message.type === 'clear') {
        this.#records.clear();
        this.#lastResult = null;
        this.#paint();
        return;
      }
      if (message.type !== 'matches' || message.generation !== this.#context.generation ||
          !Array.isArray(message.boxes)) return;
      const snapshot = {...message, receivedAt: performance.now()};
      this.#lastResult = snapshot;
      const key = context.direct ? message.media_time_us : String(message.frame_seq);
      if ((context.direct && !Number.isSafeInteger(key)) ||
          (!context.direct && !Number.isSafeInteger(message.frame_seq))) {
        this.#syncStatus();
        return;
      }
      this.#records.delete(key);
      this.#records.set(key, snapshot);
      while (this.#records.size > MAX_RECORDS) {
        this.#records.delete(this.#records.keys().next().value);
      }
      this.#paint();
    }, path).catch(error => {
      if (this.#controller === controller && !controller.signal.aborted && error.status === 401) {
        this.onAuthError();
      }
    }).finally(() => {
      if (this.#controller !== controller) return;
      this.#controller = null;
      this.#records.clear();
      this.#lastResult = null;
      this.#paint();
      if (this.#context) this.#retry = setTimeout(() => this.#open(), 1500);
    });
  }

  #syncStatus() {
    const status = this.#context?.status;
    if (!status) return;
    status.hidden = false;
    const last = this.#lastResult;
    const count = last?.boxes.length || 0;
    const seconds = last ? Math.floor(resultAge(last, performance.now()) / 1000) : 0;
    const label = !last ? '等待脚本实际匹配' :
      count ? `最近命中 ${count} 个 · ${seconds}s 前${this.#context.direct && !Number.isSafeInteger(last.media_time_us) ? ' · 暂未对齐' : ''}` :
        `最近扫描无命中 · ${seconds}s 前`;
    if (status.textContent !== label) status.textContent = label;
  }

  #paint() {
    this.#syncStatus();
    const layer = this.#layer;
    if (!layer) return;
    const decision = diagnosticMatch(this.#records, this.#current, this.#context?.direct, performance.now());
    const snapshot = decision?.snapshot;
    if (!snapshot || snapshot.width !== this.#frameWidth ||
        snapshot.height !== this.#frameHeight || !snapshot.boxes.length) {
      layer.toggleAttribute('hidden', true);
      clearTimeout(this.#expiry);
      this.#expiry = 0;
      this.#drawn = null;
      return;
    }
    const recent = decision.recent;
    if (this.#drawn === snapshot && this.#drawnRecent === recent && !layer.hasAttribute('hidden')) return;
    this.#drawn = snapshot;
    this.#drawnRecent = recent;
    layer.classList.toggle('recent', recent);
    clearTimeout(this.#expiry);
    this.#expiry = recent ? setTimeout(() => this.#paint(), Math.ceil(decision.remaining) + 1) : 0;
    let count = 0;
    for (const box of snapshot.boxes.slice(0, MAX_BOXES)) {
      if (![box.x, box.y, box.width, box.height, box.confidence].every(Number.isFinite) ||
          box.x < 0 || box.y < 0 || box.width <= 0 || box.height <= 0 ||
          box.x + box.width > this.#frameWidth || box.y + box.height > this.#frameHeight) continue;
      let item = this.#groups[count++];
      if (!item) {
        const group = document.createElementNS(SVG_NS, 'g');
        const rect = document.createElementNS(SVG_NS, 'rect');
        const text = document.createElementNS(SVG_NS, 'text');
        group.append(rect, text);
        layer.append(group);
        item = {group, rect, text};
        this.#groups.push(item);
      }
      item.group.style.display = '';
      for (const name of ['x', 'y', 'width', 'height']) setAttr(item.rect, name, box[name]);
      setAttr(item.text, 'x', box.x + 2);
      setAttr(item.text, 'y', box.y);
      const label = (recent ? '上次 ' : '') +
        (Math.max(0, Math.min(1, box.confidence)) * 100).toFixed(1) + '%';
      if (item.text.textContent !== label) item.text.textContent = label;
    }
    for (let i = count; i < this.#groups.length; i++) this.#groups[i].group.style.display = 'none';
    layer.toggleAttribute('hidden', count === 0);
  }

  stop() {
    if (!this.#context && !this.#controller && !this.#layer && !this.#retry) return;
    clearTimeout(this.#retry);
    clearTimeout(this.#expiry);
    this.#expiry = 0;
    this.#retry = 0;
    const controller = this.#controller;
    this.#controller = null;
    controller?.abort();
    this.#unwatchVideo();
    if (this.#layer) {
      this.#layer.setAttribute('hidden', '');
      this.#layer.replaceChildren();
    }
    if (this.#context?.status) this.#context.status.hidden = true;
    this.#context = null;
    this.#key = '';
    this.#surface = null;
    this.#layer = null;
    this.#groups = [];
    this.#records.clear();
    this.#current = null;
    this.#drawn = null;
    this.#lastResult = null;
  }
}
