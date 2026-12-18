// Same-origin API only. The bearer token lives in this page's memory; it is
// never part of a URL, persistent browser storage, or a preview image source.
export class ApiError extends Error {
  constructor(status, message, code, requestId) {
    super(message);
    this.status = status;
    this.code = code;
    this.requestId = requestId;
  }
}

export class ApiClient {
  #token = '';

  setToken(token) { this.#token = token; }
  get hasToken() { return this.#token !== ''; }

  #headers(etag, json) {
    const headers = new Headers();
    if (this.#token) headers.set('Authorization', 'Bearer ' + this.#token);
    if (etag) headers.set('If-None-Match', etag);
    if (json !== undefined) headers.set('Content-Type', 'application/json');
    return headers;
  }

  async #failure(response) {
    let error;
    try { error = (await response.json()).error; } catch { /* non-JSON error */ }
    return new ApiError(
      response.status,
      error?.message || `HTTP ${response.status}`,
      error?.code,
      error?.request_id || response.headers.get('x-request-id'),
    );
  }

  async request(path, {
    method = 'GET', json, etag, signal, format = 'json', timeout = 15000,
  } = {}) {
    const controller = new AbortController();
    const abort = () => controller.abort(signal?.reason);
    if (signal?.aborted) abort();
    else signal?.addEventListener('abort', abort, {once: true});
    const timer = setTimeout(() => controller.abort(new DOMException('请求超时', 'TimeoutError')), timeout);
    try {
      const response = await fetch('/api/v2' + path, {
        method, headers: this.#headers(etag, json),
        body: json === undefined ? undefined : JSON.stringify(json),
        signal: controller.signal, cache: 'no-store', credentials: 'omit', redirect: 'error',
      });
      if (response.status === 304) return {status: 304, headers: response.headers};
      if (!response.ok) throw await this.#failure(response);
      let data = null;
      if (response.status !== 204) {
        if (format === 'blob') data = await response.blob();
        else {
          const value = await response.text();
          if (value.trim()) data = JSON.parse(value);
        }
      }
      return {status: response.status, headers: response.headers, data};
    } finally {
      clearTimeout(timer);
      signal?.removeEventListener('abort', abort);
    }
  }

  get(path, options) { return this.request(path, options); }
  post(path, json, options) { return this.request(path, {...options, method: 'POST', json}); }
  put(path, json, options) { return this.request(path, {...options, method: 'PUT', json}); }
  delete(path, options) { return this.request(path, {...options, method: 'DELETE'}); }

  async openStream(path, signal) {
    const response = await fetch('/api/v2' + path, {
      headers: this.#headers(), signal, cache: 'no-store', credentials: 'omit', redirect: 'error',
    });
    if (!response.ok) throw await this.#failure(response);
    if (!response.body) throw new Error('浏览器不支持流式响应');
    return response;
  }

  async events(signal, callback, path = '/web/events') {
    const response = await this.openStream(path, signal);
    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let buffer = '';
    try {
      while (!signal.aborted) {
        const {value, done} = await reader.read();
        if (done) return;
        buffer += decoder.decode(value, {stream: true});
        let index;
        while ((index = buffer.indexOf('\n')) >= 0) {
          const line = buffer.slice(0, index);
          buffer = buffer.slice(index + 1);
          if (line) {
            try { callback(JSON.parse(line)); }
            catch (error) { console.debug('Ignored invalid event', error); }
          }
        }
        if (buffer.length > 128 * 1024) throw new Error('事件流过长');
      }
    } finally {
      await reader.cancel().catch(() => {});
      reader.releaseLock();
    }
  }

  // Best effort on unload; the daemon also expires abandoned frozen frames.
  releaseSnapshot(id) {
    if (!id) return;
    fetch('/api/v2/web/snapshots/' + encodeURIComponent(id), {
      method: 'DELETE', headers: this.#headers(), cache: 'no-store',
      credentials: 'omit', redirect: 'error', keepalive: true,
    }).catch(() => {});
  }
}

export const api = new ApiClient();
export const devicePath = (id) => '/sessions/' + encodeURIComponent(id);
export const webDevicePath = (id) => '/web/devices/' + encodeURIComponent(id);
export const templatePath = (path) => '/web/templates/image?path=' + encodeURIComponent(path);

export function errorMessage(error) {
  if (error?.status === 401) return '令牌无效或未登录，请重新登录。';
  if (error?.code === 'input_not_dispatched') return '当前控制队列繁忙或操作已过期，本次指令未发送。请等待当前手势结束后重试。';
  if (error?.code === 'lan_auth_rate_limited') return '令牌尝试次数过多，请稍后再试。';
  if (error?.status === 403) return '当前访问地址或操作未获授权。';
  if (error?.name === 'TimeoutError') return '请求超时，操作结果请以刷新后的设备状态为准。';
  return error?.message || '未知错误';
}
