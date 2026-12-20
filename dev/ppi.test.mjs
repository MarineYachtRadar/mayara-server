// Run with `node --test dev/*.test.mjs` from the repository root. Covers the
// part of web/gui/ppi.js that needs no canvas: who may resize the spoke buffer.
import assert from "node:assert/strict";
import test from "node:test";

import { PPI } from "../web/gui/ppi.js";

const REPORTED = 8192;
const STEP = 8;
const LEGEND = { lowReturn: 1, mediumReturn: 2, strongReturn: 3, specialStart: 16 };

const timers = () => new Promise((resolve) => setTimeout(resolve, 0));

// A display in `mode` that has just counted the spokes of a radar that sends
// every 8th angle, so that the resize is due but has not run yet.
function countedDisplay(mode) {
  const ppi = new PPI(null, null, null);
  ppi.legend = LEGEND;
  ppi.setProcessingMode(mode);
  ppi.powerMode = "transmit";
  ppi.setSpokes(REPORTED, 1, true);
  ppi.waitForRotation = false;
  countSpokes(ppi, STEP);
  return ppi;
}

// Send every `step`th angle until the display has counted them.
function countSpokes(ppi, step) {
  for (let sweep = 0; !ppi.spokeProcessor.isCalibrated(); sweep++) {
    assert.ok(sweep < 4, "the spokes are never counted");
    for (let angle = 0; angle < REPORTED; angle += step) {
      ppi.drawSpoke({ angle, range: 1852, data: new Uint8Array([5]) });
      if (ppi.spokeProcessor.isCalibrated()) break;
    }
  }
}

test("The buffer shrinks to the spokes the radar sends", async () => {
  const ppi = countedDisplay("smooth");
  await timers();
  assert.equal(ppi.spokesPerRevolution, REPORTED / STEP);
  assert.equal(ppi.data.length, REPORTED / STEP);
});

for (const mode of ["clean", "fill", "reduce"]) {
  test(`A resize still due does not shrink the buffer of ${mode}`, async () => {
    const ppi = countedDisplay("smooth");
    ppi.setProcessingMode(mode);
    await timers();
    assert.equal(ppi.spokesPerRevolution, REPORTED);
    assert.equal(ppi.data.length, REPORTED);
  });
}

test("A new image resolution has the spokes counted again", async () => {
  const ppi = countedDisplay("smooth");
  ppi.setImageResolution(0);
  await timers();
  assert.equal(ppi.spokesPerRevolution, REPORTED / STEP);

  ppi.setImageResolution(2);
  countSpokes(ppi, STEP / 4);
  await timers();

  assert.equal(ppi.spokesPerRevolution, (REPORTED / STEP) * 4);
  assert.equal(ppi.data.length, (REPORTED / STEP) * 4);
});

test("A resolution confirmed by the radar is no second change", () => {
  const ppi = countedDisplay("smooth");
  ppi.setImageResolution(0);
  ppi.setImageResolution("2");
  const processor = ppi.spokeProcessor;

  ppi.setImageResolution(2);

  assert.equal(ppi.spokeProcessor, processor);
});
