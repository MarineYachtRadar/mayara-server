// Run: node --test dev/keyboard.test.mjs

import { test } from "node:test";
import assert from "node:assert/strict";
import { KeyMover, PictureKeys, SliderKeys, elementTakesKey } from "../web/gui/keyboard.js";

const ACTIONS = [
  "enter",
  "space",
  "drop",
  "nextMarker",
  "escape",
  "rangeIn",
  "rangeOut",
  "enlarge",
  "shrink",
  "help",
  "recentre",
];

// PictureKeys with every action logged and frames run by hand
function picture({ blocked = false } = {}) {
  const block = (now) => (blocked = now);
  const log = [];
  const frames = [];
  const actions = Object.fromEntries(ACTIONS.map((name) => [name, () => log.push(name)]));
  actions.move = (x, y) => log.push([Math.sign(x), Math.sign(y)]);
  actions.pan = (x, y) => log.push(["pan", Math.sign(x), Math.sign(y)]);
  actions.blocked = () => blocked;
  const keys = new PictureKeys(actions, (callback) => frames.push(callback));
  return { keys, log, block, frame: (now) => frames.shift()?.(now) };
}

function key(name, more = {}) {
  return { key: name, prevented: false, preventDefault() { this.prevented = true; }, ...more };
}

test("One press is one step, however long the frame after it takes", () => {
  const mover = new KeyMover();
  const step = mover.press("ArrowRight", 1000);
  assert.ok(step.x > 0 && step.y === 0);
  assert.deepEqual(mover.step(1200), { x: 0, y: 0 });
  mover.release("ArrowRight");
  assert.deepEqual(mover.step(5000), { x: 0, y: 0 });
});

test("A held key moves on, faster the longer it is held", () => {
  const mover = new KeyMover();
  mover.press("ArrowUp", 0);
  mover.step(500);
  const early = mover.step(600).y;
  mover.step(1500);
  const late = mover.step(1600).y;
  assert.ok(early < 0);
  assert.ok(late < early);
});

test("Two held keys move diagonally, opposite ones cancel out", () => {
  const mover = new KeyMover();
  mover.press("ArrowUp", 0);
  mover.press("ArrowRight", 0);
  const diagonal = mover.step(1000);
  assert.ok(diagonal.x > 0);
  assert.equal(diagonal.y, -diagonal.x);
  mover.press("ArrowDown", 1000);
  mover.release("ArrowUp");
  mover.release("ArrowRight");
  mover.press("ArrowUp", 1000);
  assert.equal(mover.step(2000).y, 0);
});

test("Each key does what the list says", () => {
  const expected = {
    Enter: "enter",
    " ": "space",
    Delete: "drop",
    Backspace: "drop",
    m: "nextMarker",
    M: "nextMarker",
    Escape: "escape",
    "+": "rangeIn",
    "=": "rangeIn",
    PageUp: "rangeIn",
    "-": "rangeOut",
    PageDown: "rangeOut",
    i: "enlarge",
    o: "shrink",
    "?": "help",
    Home: "recentre",
  };
  for (const [name, action] of Object.entries(expected)) {
    const { keys, log } = picture();
    const event = key(name);
    keys.keyDown(event, null, 0);
    assert.deepEqual(log, [action], name);
    assert.ok(event.prevented, name);
  }
});

test("A key held down acts once, except for the arrows", () => {
  const { keys, log, frame } = picture();
  keys.keyDown(key("+"), null, 0);
  keys.keyDown(key("+", { repeat: true }), null, 500);
  assert.deepEqual(log, ["rangeIn"]);

  keys.keyDown(key("ArrowLeft"), null, 1000);
  frame(2000);
  assert.deepEqual(log, ["rangeIn", [-1, 0], [-1, 0]]);
});

test("Movement ends with the key, and when the window loses the keyboard", () => {
  for (const end of [(keys) => keys.keyUp(key("ArrowLeft")), (keys) => keys.release()]) {
    const { keys, log, frame } = picture();
    keys.keyDown(key("ArrowLeft"), null, 0);
    end(keys);
    frame(1000);
    frame(2000);
    assert.equal(log.length, 1);
  }
});

test("Browser combinations are left alone", () => {
  const { keys, log } = picture();
  const events = [
    key("ArrowLeft", { altKey: true }),
    key("+", { ctrlKey: true }),
    key("m", { metaKey: true }),
    key("a"),
  ];
  for (const event of events) keys.keyDown(event, null, 0);
  assert.deepEqual(log, []);
  assert.ok(events.every((event) => !event.prevented));
});

test("Keys do nothing to the picture under a menu or dialog", () => {
  const { keys, log } = picture({ blocked: true });
  keys.keyDown(key("ArrowLeft"), null, 0);
  keys.keyDown(key("Enter"), null, 0);
  assert.deepEqual(log, []);
});

test("A field, slider or list keeps its keys; a button only those that press it", () => {
  const field = { tagName: "INPUT", type: "text" };
  const slider = { tagName: "INPUT", type: "range" };
  const list = { tagName: "SELECT" };
  for (const element of [field, slider, list]) {
    assert.ok(elementTakesKey(element, "ArrowLeft"));
    assert.ok(elementTakesKey(element, "i"));
  }
  for (const element of [{ tagName: "BUTTON" }, { tagName: "INPUT", type: "checkbox" }]) {
    assert.ok(elementTakesKey(element, "Enter"));
    assert.ok(elementTakesKey(element, " "));
    assert.ok(!elementTakesKey(element, "ArrowLeft"));
  }
  assert.ok(!elementTakesKey({ tagName: "BODY" }, "Enter"));
});

test("Moving the cursor takes the keyboard off a button clicked before", () => {
  const { keys } = picture();
  let blurred = false;
  keys.keyDown(key("ArrowLeft"), { tagName: "BUTTON", blur: () => (blurred = true) }, 0);
  assert.ok(blurred);
});

test("A held key stops moving when a dialog opens over the picture", () => {
  const { keys, log, block, frame } = picture();
  keys.keyDown(key("ArrowRight"), null, 0);
  block(true);
  frame(300);
  block(false);
  frame(600);
  assert.equal(log.length, 1);
});

test("A focused field, slider or button gets its keys instead of the picture", () => {
  const cases = [
    [{ tagName: "INPUT", type: "text" }, "i"],
    [{ tagName: "INPUT", type: "range" }, "ArrowLeft"],
    [{ tagName: "BUTTON" }, "Enter"],
  ];
  for (const [element, name] of cases) {
    const { keys, log } = picture();
    let blurred = false;
    const event = key(name);
    keys.keyDown(event, { ...element, blur: () => (blurred = true) }, 0);
    assert.deepEqual([log, event.prevented, blurred], [[], false, false], name);

    keys.keyDown(event, { tagName: "BODY" }, 0);
    assert.equal(log.length, 1, name);
  }
});

// A slider that just got the keyboard, and what its keys lead to
function slider(value) {
  const log = [];
  const element = {
    tagName: "INPUT",
    type: "range",
    value,
    dispatchEvent: (event) => log.push([event.type, element.value]),
  };
  const keys = new SliderKeys(() => log.push("close"));
  keys.focus(element);
  return { element, log, press: (name) => keys.keyDown(key(name, { target: element })) };
}

test("Enter keeps a slider's value and Escape sends the old one", () => {
  const kept = slider("40");
  kept.element.value = "55";
  kept.press("Enter");
  assert.deepEqual(kept.log, ["close"]);

  const undone = slider("40");
  undone.element.value = "55";
  undone.press("Escape");
  assert.deepEqual(undone.log, [["change", "40"], "close"]);
});

test("Escape on a slider that did not move sends nothing", () => {
  const { log, press } = slider("40");
  press("ArrowUp");
  press("Escape");
  assert.deepEqual(log, ["close"]);
});

test("Escape does not send a manual value to a slider switched to automatic", () => {
  const { element, log, press } = slider("40");
  const toggle = { checked: false };
  element.parentNode = { querySelector: () => toggle };
  press("ArrowUp");
  element.value = "41";

  toggle.checked = true;
  element.value = "0";
  press("ArrowUp");
  element.value = "1";
  press("Escape");
  assert.deepEqual(log, [["change", "0"], "close"]);
});

test("Shift with an arrow pans, and letting go of Shift ends it", () => {
  const { keys, log, frame } = picture();
  keys.keyDown(key("ArrowLeft", { shiftKey: true }), null, 0);
  frame(1000);
  keys.keyUp(key("Shift"));
  keys.keyDown(key("ArrowLeft", { repeat: true }), null, 1050);
  frame(2000);
  assert.deepEqual(log, [
    ["pan", -1, 0],
    ["pan", -1, 0],
  ]);
});
