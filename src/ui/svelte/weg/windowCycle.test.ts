import assert from "node:assert/strict";
import { test } from "node:test";
import { pickNextWindowToFocus, shouldCycleWindowsOnClick } from "./windowCycle.ts";

test("shouldCycleWindowsOnClick defaults to Click when undefined", () => {
  assert.equal(shouldCycleWindowsOnClick(false, undefined), true);
  assert.equal(shouldCycleWindowsOnClick(true, undefined), false);
});

test("shouldCycleWindowsOnClick handles Click and CtrlClick modes", () => {
  assert.equal(shouldCycleWindowsOnClick(false, "Click" as any), true);
  assert.equal(shouldCycleWindowsOnClick(true, "Click" as any), false);
  assert.equal(shouldCycleWindowsOnClick(false, "CtrlClick" as any), false);
  assert.equal(shouldCycleWindowsOnClick(true, "CtrlClick" as any), true);
});

test("pickNextWindowToFocus handles empty and single window arrays", () => {
  assert.equal(pickNextWindowToFocus([], null), null);
  const single = [{ id: "w1", lastForegroundAt: 100 }];
  assert.equal(pickNextWindowToFocus(single, null), single[0]);
  assert.equal(pickNextWindowToFocus(single, "w1"), single[0]);
});

test("pickNextWindowToFocus picks most recently foregrounded when app is unfocused", () => {
  const windows = [
    { id: "w1", lastForegroundAt: 100 },
    { id: "w2", lastForegroundAt: 500 },
    { id: "w3", lastForegroundAt: 300 },
  ];
  assert.equal(pickNextWindowToFocus(windows, "other")?.id, "w2");
  assert.equal(pickNextWindowToFocus(windows, null)?.id, "w2");
});

test("pickNextWindowToFocus cycles forward with wrap-around when focused", () => {
  const windows = [
    { id: "w1", lastForegroundAt: 100 },
    { id: "w2", lastForegroundAt: 500 },
    { id: "w3", lastForegroundAt: 300 },
  ];
  assert.equal(pickNextWindowToFocus(windows, "w1")?.id, "w2");
  assert.equal(pickNextWindowToFocus(windows, "w2")?.id, "w3");
  assert.equal(pickNextWindowToFocus(windows, "w3")?.id, "w1");
});

test("pickNextWindowToFocus uses rapidLastCycledId when OS focus lags, ignoring stale closed windows", () => {
  const windows = [
    { id: "w1", lastForegroundAt: 100 },
    { id: "w2", lastForegroundAt: 500 },
    { id: "w3", lastForegroundAt: 300 },
  ];
  assert.equal(pickNextWindowToFocus(windows, "other", "w1")?.id, "w2");
  assert.equal(pickNextWindowToFocus(windows, "other", "closed")?.id, "w2");
});
