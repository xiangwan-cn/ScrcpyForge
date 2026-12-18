import test from 'node:test';
import assert from 'node:assert/strict';
import {excludedTransportsLabel} from '../views.js';

test('excluded ADB transports produce one compact diagnostic, not device tiles', () => {
  assert.equal(excludedTransportsLabel({
    offline: 1, unauthorized: 2, unsupported: 1, checking: 0, unknown: 0,
  }), '其他 ADB 连接：待授权 2 · 离线 1 · 不支持 1');
  assert.equal(excludedTransportsLabel({
    offline: 0, unauthorized: 0, unsupported: 0, checking: 0, unknown: 0,
  }), '');
  assert.equal(excludedTransportsLabel({offline: -1, unauthorized: '3', checking: 1.5}), '');
});
