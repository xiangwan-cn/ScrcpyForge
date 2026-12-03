// Bounded, lazy template thumbnails, authorized through the same API client.
// Blob URLs are released when the page or search result is left.
import {api, templatePath} from './api.js';

export class Gallery {
  #observer = null;
  #loader = null;
  #entries = new Map();
  #waiting = new Set();
  #visible = new Set();
  #active = 0;

  constructor(state, render, onError) {
    this.s = state;
    this.render = render;
    this.onError = onError;
  }

  async refresh() {
    if (!this.s.authorized || !this.s.connected || document.hidden) return;
    this.#loader?.abort();
    const loader = new AbortController();
    this.#loader = loader;
    this.s.templateLoading = true;
    this.clearImages();
    this.render(true);
    try {
      const {data} = await api.get('/web/templates', {signal: loader.signal});
      if (this.#loader !== loader) return;
      this.s.templates = data.templates || [];
      this.s.templateTruncated = !!data.truncated;
    } catch (error) {
      if (!loader.signal.aborted) this.onError('模板列表读取失败', error);
    } finally {
      if (this.#loader === loader) {
        this.#loader = null;
        this.s.templateLoading = false;
        this.render(true);
      }
    }
  }

  #show(path, url, failed = false) {
    for (const img of document.querySelectorAll('[data-template-thumb]')) {
      if (img.dataset.templateThumb !== path) continue;
      const placeholder = img.parentElement.querySelector('[data-thumb-placeholder]');
      if (url) { img.src = url; img.hidden = false; placeholder.hidden = true; }
      else if (failed) placeholder.textContent = '无法读取图片';
    }
  }

  mount() {
    this.#observer?.disconnect();
    if (document.hidden || this.s.view !== 'templates') { this.clearImages(); return; }
    const nodes = [...document.querySelectorAll('[data-template-thumb]')];
    this.#visible = new Set(nodes.map(img => img.dataset.templateThumb));
    for (const [key, entry] of this.#entries) {
      if (!this.#visible.has(key)) {
        entry.controller?.abort();
        if (entry.url) URL.revokeObjectURL(entry.url);
        this.#entries.delete(key);
      }
    }
    this.#waiting = new Set([...this.#waiting].filter(path => this.#visible.has(path)));
    this.#observer = new IntersectionObserver(items => {
      for (const item of items) {
        if (!item.isIntersecting) continue;
        const path = item.target.querySelector('[data-template-thumb]').dataset.templateThumb;
        this.#observer?.unobserve(item.target);
        if (!this.#entries.has(path)) this.#waiting.add(path);
      }
      this.#pump();
    }, {rootMargin: '80px'});
    for (const node of nodes) {
      const key = node.dataset.templateThumb, entry = this.#entries.get(key);
      if (entry?.url || entry?.failed) this.#show(key, entry.url, entry.failed);
      else if (!entry) this.#observer.observe(node.parentElement);
    }
    this.#pump();
  }

  #pump() {
    while (this.#active < 3 && this.#waiting.size) {
      const path = this.#waiting.values().next().value;
      this.#waiting.delete(path);
      if (!this.#visible.has(path) || this.#entries.has(path)) continue;
      const controller = new AbortController(), entry = {controller};
      this.#entries.set(path, entry);
      this.#active++;
      api.get(templatePath(path), {format: 'blob', signal: controller.signal}).then(({data}) => {
        if (this.#entries.get(path) !== entry || controller.signal.aborted) return;
        entry.url = URL.createObjectURL(data);
        this.#show(path, entry.url);
      }).catch(() => {
        if (this.#entries.get(path) === entry && !controller.signal.aborted) {
          entry.failed = true;
          this.#show(path, null, true);
        }
      }).finally(() => {
        this.#active--;
        this.#pump();
      });
    }
  }

  clearImages() {
    this.#observer?.disconnect();
    this.#waiting.clear();
    this.#visible.clear();
    for (const entry of this.#entries.values()) {
      entry.controller?.abort();
      if (entry.url) URL.revokeObjectURL(entry.url);
    }
    this.#entries.clear();
  }

  hide() {
    this.#loader?.abort();
    this.#loader = null;
    this.s.templateLoading = false;
    this.clearImages();
  }
}
