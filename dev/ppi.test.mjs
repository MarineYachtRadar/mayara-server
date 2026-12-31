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

// A 900 m range on a 1000 x 1000 canvas: two metres to the pixel, with the
// boat at (500, 500).
function pictureOf900m({ heading = 0 } = {}) {
  const ppi = new PPI(null, null, null);
  ppi.range = 900;
  ppi.width = ppi.height = 1000;
  ppi.center_x = ppi.center_y = 500;
  ppi.beam_length = 450;
  ppi.trueHeading = heading;
  return ppi;
}

function near(actual, expected, tolerance = 0.01) {
  assert.ok(Math.abs(actual - expected) <= tolerance, `${actual}, not ${expected}`);
}

test("The cursor appears where the mouse was, and then moves", () => {
  const ppi = pictureOf900m();
  ppi.moveCursor(3, 0, { x: 500, y: 400 });
  near(ppi.cursorPlace().distance, 200);
  near(ppi.cursorPlace().bearing, 0);
  ppi.moveCursor(0, -50);
  near(ppi.cursorPlace().distance, 300);
});

test("The cursor cannot leave the canvas", () => {
  const ppi = pictureOf900m();
  ppi.moveCursor(0, 0);
  ppi.moveCursor(0, -5000);
  near(ppi.cursorPlace().distance, 1000);
});

test("The cursor finds the nearest target within reach, but no lost one", () => {
  const ppi = pictureOf900m({ heading: Math.PI / 2 });
  const at = (distance, status = "tracking") => ({
    status,
    position: { bearing: Math.PI / 2, distance },
  });
  ppi.targets.set(1, at(210));
  ppi.targets.set(2, at(204));
  ppi.targets.set(3, at(200, "lost"));
  ppi.moveCursor(0, 0, { x: 500, y: 400 });
  near(ppi.cursorPlace().bearing, Math.PI / 2);
  assert.equal(ppi.targetAtCursor(), 2);
  ppi.moveCursor(0, -100);
  assert.equal(ppi.targetAtCursor(), null);
});

test("Without a heading the cursor's bearing is not called true", () => {
  const ppi = pictureOf900m({ heading: null });
  ppi.moveCursor(0, 0, { x: 600, y: 500 });
  assert.equal(ppi.cursorPlace().isTrue, false);
  near(ppi.cursorPlace().bearing, Math.PI / 2);
  assert.equal(ppi.targetAtCursor(), null);
});

test("Up lengthens the VRM being adjusted and right turns its EBL clockwise", () => {
  const ppi = pictureOf900m();
  ppi.setVrmEblMarkers([{ enabled: true, bearing: 0, distance: 100 }]);
  ppi.adjustVrmEbl(0);
  ppi.nudgeVrmEbl(3, -10);
  near(ppi.vrmEbl[0].distance, 120);
  near(ppi.vrmEbl[0].bearing, (0.5 * Math.PI) / 180, 1e-6);
  ppi.nudgeVrmEbl(0, 5000);
  assert.equal(ppi.vrmEbl[0].distance, 0);
});

test("A selected target that is gone is no longer selected", () => {
  const ppi = pictureOf900m();
  ppi.updateTarget(7, { status: "tracking", position: { bearing: 0, distance: 100 } });
  ppi.selectTarget(7);
  assert.equal(ppi.getTrackedTargets().arpa[0].selected, true);
  ppi.removeTarget(7);
  assert.equal(ppi.selectedTarget, null);
});

test("The arrow keys move the corner of a guard zone, and Space takes the other", () => {
  const ppi = pictureOf900m();
  ppi.guardZones[0] = { startAngle: 0, endAngle: 1, startDistance: 200, endDistance: 400 };
  const saved = [];
  ppi.setEditingZone(0, (index, zone) => saved.push([index, zone.startDistance, zone.endDistance]));
  assert.ok(ppi.editingShape);

  ppi.nudgeEditedCorner(3, -10);
  near(ppi.guardZones[0].startAngle, (0.5 * Math.PI) / 180, 1e-6);
  ppi.switchEditedCorner();
  ppi.nudgeEditedCorner(0, -10);

  assert.deepEqual(saved, [
    [0, 220, 400],
    [0, 220, 420],
  ]);
  assert.equal(ppi.guardZones[0].endAngle, 1);
});

test("The edges of a guard zone cannot cross", () => {
  const ppi = pictureOf900m();
  const zone = { startAngle: 0, endAngle: 1, startDistance: 200, endDistance: 400 };
  ppi.guardZones[0] = zone;
  ppi.setEditingZone(0);
  ppi.nudgeEditedCorner(0, -5000);
  assert.equal(zone.startDistance, 350);
  ppi.nudgeEditedCorner(0, 5000);
  assert.equal(zone.startDistance, 0);
  ppi.switchEditedCorner();
  ppi.nudgeEditedCorner(0, 5000);
  assert.equal(zone.endDistance, 50);
});

test("A guard zone never set before gets a depth from the first key", () => {
  const ppi = pictureOf900m();
  const zone = { startAngle: 0, endAngle: 0, startDistance: 0, endDistance: 0 };
  ppi.guardZones[0] = zone;
  ppi.setEditingZone(0);
  ppi.nudgeEditedCorner(0, -10);
  assert.deepEqual([zone.startDistance, zone.endDistance], [0, 50]);
});

test("The arrow keys turn the sides of a no-transmit sector", () => {
  const ppi = pictureOf900m();
  const sector = { startAngle: 0, endAngle: 1 };
  ppi.noTransmitSectors[2] = sector;
  let ended = null;
  ppi.setEditingSector(2, (index) => (ended = index));
  ppi.nudgeEditedCorner(-3, -10);
  near(sector.startAngle, (-0.5 * Math.PI) / 180, 1e-6);
  assert.equal(ended, 2);
});

test("Panning keeps the cursor on its spot and the boat on the canvas", () => {
  const ppi = pictureOf900m();
  ppi.moveCursor(0, 0, { x: 500, y: 400 });
  ppi.panView(100, 0);
  assert.equal(ppi.center_x, 400);
  near(ppi.cursorPlace().distance, 200);
  ppi.panView(5000, -5000);
  assert.deepEqual([ppi.center_x, ppi.center_y], [0, 1000]);
  assert.deepEqual(ppi.pan, { x: -500, y: 500 });
});

test("Panning goes on from where a smaller window put the boat", (t) => {
  const size = { width: "1000px", height: "1000px" };
  globalThis.getComputedStyle = () => ({ getPropertyValue: (name) => size[name] });
  t.after(() => delete globalThis.getComputedStyle);
  const ppi = pictureOf900m();
  ppi.overlay_dom = { parentNode: {} };
  ppi.redrawCanvas();
  ppi.panView(500, 0);
  assert.equal(ppi.center_x, 0);

  size.width = "200px";
  ppi.redrawCanvas();
  assert.equal(ppi.center_x, 0);
  size.width = "1000px";
  ppi.redrawCanvas();
  assert.equal(ppi.center_x, 0, "a window made larger again shows the same as before");

  size.width = "200px";
  ppi.redrawCanvas();
  ppi.panView(-3, 0);
  assert.equal(ppi.center_x, 3);
});
