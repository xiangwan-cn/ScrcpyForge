import test from 'node:test';
import assert from 'node:assert/strict';
import {displayedMatch, diagnosticMatch} from '../match_overlay.js';

test('direct diagnostics follow the actual displayed media timestamp', () => {
  const first = {frame_seq: 1};
  const next = {frame_seq: 2};
  const records = new Map([[25000, first], [50000, next]]);
  assert.equal(displayedMatch(records, 25000, true), first);
  assert.equal(displayedMatch(records, 24999, true), first);
  assert.equal(displayedMatch(records, 30000, true), null);
  assert.equal(displayedMatch(records, 50000, true), next);
  assert.equal(displayedMatch(records, 75000, true), null);
});

test('unknown and ambiguous timestamps are never guessed', () => {
  const records = new Map([[10000, {}], [11000, {}]]);
  assert.equal(displayedMatch(records, 10500, true), null);
  assert.equal(displayedMatch(records, null, true), null);
});

test('JPEG uses the exact original frame sequence', () => {
  const frame = {frame_seq: 12};
  const records = new Map([['12', frame]]);
  assert.equal(displayedMatch(records, '12', false), frame);
  assert.equal(displayedMatch(records, '13', false), null);
});

test('a sparse positive scan is briefly visible and explicitly historical', () => {
  const found = {boxes: [{}], age_ms: 10, receivedAt: 1000};
  const records = new Map([[100000, found]]);
  assert.equal(diagnosticMatch(records, 100000, true, 1000).recent, false);
  assert.equal(diagnosticMatch(records, 125000, true, 1100).recent, true);
  assert.equal(diagnosticMatch(records, 90000, true, 1100), null);
  assert.equal(diagnosticMatch(records, 1500000, true, 1100), null);
  assert.equal(diagnosticMatch(records, 150000, true, 2210), null);
});

test('a later real miss clears previous diagnostics; a future miss does not clear early', () => {
  const found = {boxes: [{}], receivedAt: 1000};
  const missed = {boxes: [], receivedAt: 1100};
  const records = new Map([[100000, found], [200000, missed]]);
  assert.equal(diagnosticMatch(records, 150000, true, 1150).recent, true);
  assert.equal(diagnosticMatch(records, 200000, true, 1150), null);
  assert.equal(diagnosticMatch(records, 225000, true, 1150), null);
});

test('old snapshots received from another viewer do not restart the hold window', () => {
  const found = {boxes: [{}], age_ms: 5000, receivedAt: 1000};
  assert.equal(diagnosticMatch(new Map([['12', found]]), '13', false, 1000), null);
});
