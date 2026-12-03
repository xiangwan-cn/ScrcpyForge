// Rates from cumulative browser/media counters, using actual elapsed time.
// A fresh player may reuse a video element whose counters are not zero.
export class PreviewRateWindow {
  #samples = [];

  sample(time, bytes, total, dropped = 0) {
    const previous = this.#samples.at(-1);
    // Media elements can reset their counters after a new source or seek.
    // Never charge the lifetime count of a reused player to this window.
    if (previous && (time <= previous.time || bytes < previous.bytes ||
        total < previous.total || dropped < previous.dropped)) {
      this.#samples = [];
    }
    const latest = {time, bytes, total, dropped};
    this.#samples.push(latest);
    const cutoff = time - 5000;
    while (this.#samples.length > 2 && this.#samples[1].time <= cutoff) {
      this.#samples.shift();
    }
    const first = this.#samples[0];
    const seconds = (time - first.time) / 1000;
    if (seconds <= 0) return {fps: 0, mbps: 0, droppedFps: 0};
    const lost = Math.max(0, dropped - first.dropped);
    return {
      fps: Math.max(0, total - first.total - lost) / seconds,
      mbps: (bytes - first.bytes) * 8 / seconds / 1_000_000,
      droppedFps: lost / seconds,
    };
  }
}
