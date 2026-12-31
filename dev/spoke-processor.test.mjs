// Run: node --test dev/spoke-processor.test.mjs

import { test } from "node:test";
import assert from "node:assert/strict";
import {
  SpokeProcessorFactory,
  SpokeProcessingMode,
} from "../web/gui/spoke_processor.js";

const LEGEND = { lowReturn: 1, mediumReturn: 2, strongReturn: 3, specialStart: 16 };
const SPOKES = 2048;

function fillAfterGap(sparseSpokes) {
  const buffer = new Uint8Array(SPOKES);
  const fill = SpokeProcessorFactory.create(
    SpokeProcessingMode.FILL,
    SPOKES,
    LEGEND,
    sparseSpokes
  );
  fill.processSpoke(buffer, { angle: 100, data: new Uint8Array([1]) }, SPOKES, 1);
  fill.processSpoke(buffer, { angle: 108, data: new Uint8Array([2]) }, SPOKES, 1);
  return Array.from(buffer.subarray(101, 109));
}

test("Fill repeats a spoke over the angles a sparse radar skipped", () => {
  assert.deepEqual(fillAfterGap(true), Array(8).fill(2));
});

test("Fill keeps the last sweep where a radar that sends every spoke lost some", () => {
  assert.deepEqual(fillAfterGap(false), [0, 0, 0, 0, 0, 0, 0, 2]);
});

// A radar that reports 8192 angles and sends every 4th to 14th, as a
// DRS4D-NXT does. The PPI's part in it, resizing the buffer once the spokes
// are counted, is played by spoke().
const REPORTED = 8192;
const STEPS = [4, 14, 9, 7, 13, 5, 11];

class SparseDisplay {
  constructor(mode) {
    this.rows = REPORTED;
    this.buffer = new Uint8Array(REPORTED);
    this.processor = SpokeProcessorFactory.create(mode, REPORTED, LEGEND, true);
    this.processor.setCalibrationCallback((rows) => (this.resizeTo = rows));
  }

  spoke(angle, value) {
    this.processor.updateRotationTracking(angle, this.rows);
    this.processor.processSpoke(
      this.buffer,
      { angle, data: new Uint8Array([value]) },
      this.rows,
      1
    );
    if (this.resizeTo) {
      this.rows = this.resizeTo;
      this.buffer = new Uint8Array(this.rows);
      this.resizeTo = null;
    }
  }

  sweep(value, start = 0) {
    let step = start;
    for (let angle = start; angle < REPORTED; angle += STEPS[step++ % STEPS.length]) {
      this.spoke(angle, value);
    }
  }

  rowsHolding(value) {
    return this.buffer.filter((v) => v === value).length;
  }
}

for (const mode of [SpokeProcessingMode.REDUCE, SpokeProcessingMode.SMOOTH]) {
  test(`${mode} draws while it counts the spokes`, () => {
    const display = new SparseDisplay(mode);
    display.sweep(9);
    // The last spoke's own angles up to north are filled by the next sweep.
    assert.ok(display.rowsHolding(0) < Math.max(...STEPS));
  });

  test(`${mode} leaves no old echo after the echo is gone`, () => {
    const display = new SparseDisplay(mode);
    for (let sweep = 0; sweep < 8; sweep++) display.sweep(9, sweep);
    assert.ok(display.rows < REPORTED / 4, `still ${display.rows} rows`);
    assert.equal(display.rowsHolding(0), 0);

    display.sweep(0);
    display.spoke(0, 0); // up to here from the last spoke of the sweep
    assert.equal(display.rowsHolding(0), display.rows);
  });
}

test("Reduce does not paint one spoke over a jump in the sweep", () => {
  const display = new SparseDisplay(SpokeProcessingMode.REDUCE);
  for (let sweep = 0; sweep < 4; sweep++) display.sweep(0, sweep);
  display.spoke(1000, 5);
  display.spoke(1000 + REPORTED / 2, 6);
  assert.equal(display.rowsHolding(6), 1);
});

test("Smooth drops an echo that stands alone and keeps a shared one", () => {
  const display = new SparseDisplay(SpokeProcessingMode.SMOOTH);
  for (let sweep = 0; sweep < 4; sweep++) display.sweep(0, sweep);
  const write = (row, value) =>
    display.spoke(Math.ceil((row * REPORTED) / display.rows), value);
  write(100, 2);
  assert.equal(display.buffer[100], 0);

  for (let row = 200; row < 210; row++) write(row, 8);
  assert.ok(display.buffer[206] > 8);
});

test("Smooth does not take the copies that fill a gap for neighbours", () => {
  const display = new SparseDisplay(SpokeProcessingMode.SMOOTH);
  for (let sweep = 0; sweep < 4; sweep++) display.sweep(0, sweep);
  const angleOf = (row) => Math.ceil((row * REPORTED) / display.rows);
  display.spoke(angleOf(99), 0);
  display.spoke(angleOf(102), 8);
  // Weakened for standing alone, and the same in the rows passed over
  assert.deepEqual(Array.from(display.buffer.subarray(99, 104)), [0, 6, 6, 6, 0]);
});

test("Smooth does not take a spoke repeated in north-up for its neighbour", () => {
  const display = new SparseDisplay(SpokeProcessingMode.SMOOTH);
  for (let sweep = 0; sweep < 4; sweep++) display.sweep(0, sweep);
  const angleOf = (row) => Math.ceil((row * REPORTED) / display.rows);
  const spoke = { angle: angleOf(100), data: new Uint8Array([8]) };
  for (const row of [100, 101, 102]) {
    display.processor.processSpoke(display.buffer, spoke, display.rows, 1, angleOf(row));
  }
  assert.deepEqual(Array.from(display.buffer.subarray(100, 104)), [6, 6, 6, 0]);
});

test("Smooth waits a revolution after the rows are rearranged", () => {
  const display = new SparseDisplay(SpokeProcessingMode.SMOOTH);
  for (let sweep = 0; sweep < 4; sweep++) display.sweep(0, sweep);
  const angleOf = (row) => Math.ceil((row * REPORTED) / display.rows);
  display.spoke(angleOf(99), 0);
  display.spoke(angleOf(102), 8);
  // A switch to north-up turns the picture and forgets which rows are copies
  display.processor.resetWriteTracking();
  display.spoke(angleOf(103), 8);
  assert.equal(display.buffer[103], 8, "drawn as it arrives");

  display.sweep(0, 1);
  display.sweep(0, 2);
  display.spoke(angleOf(99), 0);
  display.spoke(angleOf(102), 8);
  assert.equal(display.buffer[102], 6, "judged again");
});

// The legend of a DRS4D-NXT: Doppler from 174, trails from 222.
const NXT_LEGEND = {
  lowReturn: 19,
  mediumReturn: 57,
  strongReturn: 114,
  specialStart: 173,
  historyStart: 222,
};
const DOPPLER = 180;
const TRAIL = 230;

// The rows after several revolutions of Smooth, each sweep sending `values`
// around angle 100 and nothing elsewhere.
function smoothed(values, legend = NXT_LEGEND) {
  const buffer = new Uint8Array(SPOKES);
  const smooth = SpokeProcessorFactory.create(
    SpokeProcessingMode.SMOOTH,
    SPOKES,
    legend,
    false
  );
  for (let sweep = 0; sweep < 8; sweep++) {
    for (let angle = 0; angle < SPOKES; angle++) {
      smooth.updateRotationTracking(angle, SPOKES);
      const data = new Uint8Array([values[angle - 100] ?? 0]);
      smooth.processSpoke(buffer, { angle, data }, SPOKES, 1);
    }
  }
  return Array.from(buffer.subarray(100, 100 + values.length));
}

test("Smooth keeps Doppler and trail colors", () => {
  assert.deepEqual(smoothed([DOPPLER]), [DOPPLER]);
  assert.deepEqual(smoothed([TRAIL]), [TRAIL]);
  const solid = [150, 150, DOPPLER, TRAIL, 150, 150];
  assert.deepEqual(smoothed(solid).slice(2, 4), [DOPPLER, TRAIL]);
});

test("Smooth takes Doppler as a solid neighbor and a trail as none", () => {
  const [, besideDoppler] = smoothed([DOPPLER, 100, DOPPLER]);
  const [, besideTrail] = smoothed([TRAIL, 100, TRAIL]);
  assert.equal(besideDoppler, 120);
  assert.equal(besideTrail, 40);
});

test("Smooth takes a fixed echo as a neighbor of its own strength", () => {
  // Eight shades from 173, for the strengths up to 172
  const legend = { ...NXT_LEGEND, staticBackground: { first: 173, count: 8 } };
  const beside = (value) => smoothed([value, 100, value], legend)[1];
  assert.equal(beside(173), beside(22), "the weakest");
  assert.equal(beside(180), beside(172), "the strongest");
  assert.notEqual(beside(173), beside(180));
  assert.deepEqual(smoothed([173, 100, 180], legend)[0], 173, "keeps its shade");
});
