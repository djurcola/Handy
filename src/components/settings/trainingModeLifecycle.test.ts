// Standalone assert check (no JS unit-test runner in this repo). Run with:
//   node --experimental-strip-types src/components/settings/trainingModeLifecycle.test.ts
import assert from "node:assert/strict";
import { invokeWhenMounted } from "./customReadingState.ts";

let mounted = false;
let commandCalls = 0;
const skipped = await invokeWhenMounted(
  () => mounted,
  async () => {
    commandCalls += 1;
    return "must not start";
  },
);
assert.equal(skipped, undefined);
assert.equal(commandCalls, 0);

mounted = true;
const started = await invokeWhenMounted(
  () => mounted,
  async () => {
    commandCalls += 1;
    return "started";
  },
);
assert.equal(started, "started");
assert.equal(commandCalls, 1);

console.log("trainingModeLifecycle: all assertions passed");
