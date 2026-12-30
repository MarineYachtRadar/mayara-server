// Run: node --test dev/open-edit.test.mjs

import { test } from "node:test";
import assert from "node:assert/strict";
import { OpenEdit } from "../web/gui/open-edit.js";

// Editors that log what happens to them and close as those in the GUI do
function editors() {
  const log = [];
  const openEdit = new OpenEdit();
  const open = (name) => {
    const cancel = () => {
      log.push(`cancel ${name}`);
      openEdit.closed(cancel);
    };
    const save = () => {
      log.push(`save ${name}`);
      openEdit.closed(cancel);
    };
    openEdit.open(save, cancel);
  };
  return { log, openEdit, open };
}

test("Opening a second editor cancels the first, so Save is for the second", () => {
  const { log, openEdit, open } = editors();
  open("zone");
  open("sector");
  assert.ok(openEdit.save());
  assert.deepEqual(log, ["cancel zone", "save sector"]);
});

test("A closed editor is neither saved nor cancelled again", () => {
  const { log, openEdit, open } = editors();
  assert.ok(!openEdit.save());
  open("zone");
  assert.ok(openEdit.cancel());
  assert.ok(!openEdit.save());
  assert.ok(!openEdit.cancel());
  assert.deepEqual(log, ["cancel zone"]);
});
