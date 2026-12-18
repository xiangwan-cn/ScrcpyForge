import test from 'node:test';
import assert from 'node:assert/strict';
import {
  filteredTemplates, formatCaptureSize, templateFolders,
} from '../store.js';

test('templateFolders groups templates by first-level directory', () => {
  const templates = [
    {path: 'ui/confirm.png'},
    {path: 'ui/sub/cancel.png'},
    {path: 'battle/start.png'},
    {path: 'root.png'},
  ];
  assert.deepEqual(templateFolders(templates), [
    ['battle', 1],
    ['ui', 2],
  ]);
});

test('filteredTemplates applies folder and case-insensitive search', () => {
  const state = {
    tplFolder: 'ui',
    searchTemplates: 'CONF',
    templates: [
      {path: 'ui/confirm.png'},
      {path: 'ui/cancel.png'},
      {path: 'battle/confirm.png'},
    ],
  };
  assert.deepEqual(filteredTemplates(state), [{path: 'ui/confirm.png'}]);
});

test('formatCaptureSize formats native, short_edge, and long_edge declarations', () => {
  assert.equal(formatCaptureSize(null), '跟随采集档位');
  assert.equal(formatCaptureSize('native'), '原机分辨率');
  assert.equal(formatCaptureSize('short_edge=720'), '短边 720P');
  assert.equal(formatCaptureSize('long_edge=1280'), '长边 1280P');
});
