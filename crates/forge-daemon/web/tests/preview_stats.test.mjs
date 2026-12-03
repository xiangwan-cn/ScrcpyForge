import assert from 'node:assert/strict';
import test from 'node:test';
import {PreviewRateWindow} from '../preview_stats.js';

test('a reused media element contributes only new frame counts', () => {
  const window = new PreviewRateWindow();
  assert.equal(window.sample(1000, 0, 600, 30).fps, 0);
  const stats = window.sample(1500, 500000, 620, 35);
  assert.equal(stats.fps, 30);
  assert.equal(stats.droppedFps, 10);
  assert.equal(stats.mbps, 8);
});

test('counter reset starts a clean measurement', () => {
  const window = new PreviewRateWindow();
  window.sample(0, 0, 700, 50);
  assert.equal(window.sample(500, 10000, 2, 0).fps, 0);
  assert.equal(window.sample(1000, 20000, 22, 5).fps, 30);
});

test('steady state and stalled playback count elapsed time', () => {
  const window = new PreviewRateWindow();
  for (let i = 0; i <= 20; i++) {
    const rates = window.sample(i * 500, i * 500000, i * 20, i * 2);
    if (i > 0) assert.equal(rates.fps, 36);
  }
  for (let i = 21; i <= 32; i++) {
    const rates = window.sample(i * 500, 10000000, 400, 40);
    if (i >= 30) assert.deepEqual(rates, {fps: 0, mbps: 0, droppedFps: 0});
  }
});
