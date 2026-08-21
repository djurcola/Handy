// Standalone assert check (no JS unit-test runner in this repo). Run with:
//   node --experimental-strip-types src/overlay/recordingOverlayLifecycle.test.ts
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import {
  clearMatchingReviewRequestSlots,
  createAsyncDisposalGate,
  createBoundedRetryRunner,
  createOverlayOperationGuard,
  settleTrainingReviewTimeout,
  type OverlayOperationToken,
} from "./recordingOverlayLifecycle.ts";

let resolveSetup!: (cleanup: () => void) => void;
const setupGate = createAsyncDisposalGate();
let returnedCleanupCalls = 0;
const setupResult = new Promise<() => void>((resolve) => {
  resolveSetup = resolve;
});
const adoptedSetup = setupResult.then((cleanup) => {
  setupGate.adopt(cleanup);
});

// Unmounting before async listener setup resolves must still invoke the
// cleanup returned by that setup as soon as it becomes available.
setupGate.dispose();
resolveSetup(() => {
  returnedCleanupCalls += 1;
});
await adoptedSetup;
assert.equal(returnedCleanupCalls, 1);

let lateListenerCleanupCalls = 0;
setupGate.retain(() => {
  lateListenerCleanupCalls += 1;
});
assert.equal(lateListenerCleanupCalls, 1);
setupGate.dispose();
assert.equal(lateListenerCleanupCalls, 1);

const liveGate = createAsyncDisposalGate();
let retainedCleanupCalls = 0;
liveGate.retain(() => {
  retainedCleanupCalls += 1;
});
liveGate.dispose();
liveGate.dispose();
assert.equal(retainedCleanupCalls, 1);

const guard = createOverlayOperationGuard();
const firstOperation = guard.begin(42);
assert.ok(firstOperation);
assert.equal(guard.isCurrent(firstOperation, 42), true);

// Generation invalidation must reject an old operation even when a replacement
// review happens to reuse the same history entry id.
guard.invalidate();
assert.equal(guard.isCurrent(firstOperation, 42), false);
const replacementOperation = guard.begin(42);
assert.ok(replacementOperation);
assert.equal(guard.isCurrent(replacementOperation, 42), true);
assert.equal(guard.isCurrent(replacementOperation, 7), false);

// Disposal rejects all completions and prevents new operations.
guard.dispose();
assert.equal(guard.isCurrent(replacementOperation, 42), false);
assert.equal(guard.begin(42), null);

const dismissalOperation: OverlayOperationToken = {
  generation: 4,
  entryId: 42,
};
const actionSlot: { current: OverlayOperationToken | null } = {
  current: dismissalOperation,
};
const editSlot: { current: OverlayOperationToken | null } = { current: null };
const timeoutSlot: { current: OverlayOperationToken | null } = {
  current: null,
};
assert.equal(
  clearMatchingReviewRequestSlots(
    [actionSlot, editSlot, timeoutSlot],
    dismissalOperation,
    () => true,
  ),
  true,
);
assert.equal(actionSlot.current, null);
assert.equal(
  [actionSlot, editSlot, timeoutSlot].every((slot) => slot.current === null),
  true,
);

// A timeout dismissal failure must clear the timeout lock just like an action
// failure, making a bounded retry or replacement lifecycle reachable.
timeoutSlot.current = dismissalOperation;
assert.equal(
  clearMatchingReviewRequestSlots(
    [actionSlot, editSlot, timeoutSlot],
    dismissalOperation,
    () => true,
  ),
  true,
);
assert.equal(timeoutSlot.current, null);

const replacementToken: OverlayOperationToken = {
  generation: 5,
  entryId: 42,
};
actionSlot.current = replacementToken;
assert.equal(
  clearMatchingReviewRequestSlots(
    [actionSlot, editSlot, timeoutSlot],
    dismissalOperation,
    () => false,
  ),
  false,
);
assert.equal(actionSlot.current, replacementToken);

let dismissalCount = 0;
let unhandledRejection = false;
const onUnhandledRejection = () => {
  unhandledRejection = true;
};
process.on("unhandledRejection", onUnhandledRejection);
await settleTrainingReviewTimeout(
  async () => {
    throw new Error("timeout persistence failed");
  },
  async () => {
    dismissalCount += 1;
  },
);
await Promise.resolve();
process.off("unhandledRejection", onUnhandledRejection);
assert.equal(dismissalCount, 1);
assert.equal(unhandledRejection, false);

const immediateWait = async () => {};
const retryAfterFailure = createBoundedRetryRunner();
let retryAttempts = 0;
const retrySuccess = await retryAfterFailure.run({
  maxAttempts: 2,
  delayMs: 1,
  wait: immediateWait,
  isCurrent: () => true,
  attempt: async () => {
    retryAttempts += 1;
    return retryAttempts === 2;
  },
});
assert.equal(retrySuccess, "succeeded");
assert.equal(retryAttempts, 2);

const terminalRetry = createBoundedRetryRunner();
let terminalAttempts = 0;
let terminalCleanupCalls = 0;
const terminalResult = await terminalRetry.run({
  maxAttempts: 2,
  delayMs: 1,
  wait: immediateWait,
  isCurrent: () => true,
  attempt: async () => {
    terminalAttempts += 1;
    return false;
  },
  onTerminalFailure: () => {
    terminalCleanupCalls += 1;
  },
});
assert.equal(terminalResult, "failed");
assert.equal(terminalAttempts, 2);
assert.equal(terminalCleanupCalls, 1);

const replacementRetry = createBoundedRetryRunner();
let replacementCurrent = true;
let replacementAttempts = 0;
const replacementResult = await replacementRetry.run({
  maxAttempts: 3,
  delayMs: 1,
  wait: immediateWait,
  isCurrent: () => replacementCurrent,
  attempt: async () => {
    replacementAttempts += 1;
    replacementCurrent = false;
    return false;
  },
});
assert.equal(replacementResult, "cancelled");
assert.equal(replacementAttempts, 1);

const disposedRetry = createBoundedRetryRunner();
let disposedAttempts = 0;
assert.equal(
  await disposedRetry.run({
    maxAttempts: 2,
    delayMs: 1,
    wait: immediateWait,
    isCurrent: () => false,
    attempt: async () => {
      disposedAttempts += 1;
      return true;
    },
  }),
  "cancelled",
);
assert.equal(disposedAttempts, 0);

const concurrentRetry = createBoundedRetryRunner();
let releaseAttempt!: (succeeded: boolean) => void;
let concurrentAttempts = 0;
const firstRun = concurrentRetry.run({
  maxAttempts: 1,
  isCurrent: () => true,
  attempt: () => {
    concurrentAttempts += 1;
    return new Promise<boolean>((resolve) => {
      releaseAttempt = resolve;
    });
  },
});
const duplicateRun = concurrentRetry.run({
  maxAttempts: 1,
  isCurrent: () => true,
  attempt: async () => {
    concurrentAttempts += 1;
    return true;
  },
});
assert.equal(firstRun, duplicateRun);
assert.equal(concurrentAttempts, 1);
releaseAttempt(true);
assert.equal(await firstRun, "succeeded");
assert.equal(concurrentAttempts, 1);

// Replacement invalidation makes the stale run inert without making the new
// entry wait for the stale native command to settle.
const replacementRunner = createBoundedRetryRunner();
let releaseStaleAttempt!: (succeeded: boolean) => void;
const staleRun = replacementRunner.run({
  maxAttempts: 2,
  isCurrent: () => true,
  attempt: () =>
    new Promise<boolean>((resolve) => {
      releaseStaleAttempt = resolve;
    }),
});
replacementRunner.invalidate();
let newEntryAttempts = 0;
const newEntryRun = replacementRunner.run({
  maxAttempts: 1,
  isCurrent: () => true,
  attempt: async () => {
    newEntryAttempts += 1;
    return true;
  },
});
assert.equal(await newEntryRun, "succeeded");
assert.equal(newEntryAttempts, 1);
releaseStaleAttempt(false);
assert.equal(await staleRun, "cancelled");

for (const fileName of readdirSync(new URL(".", import.meta.url))) {
  if (!/\.(?:ts|tsx)$/.test(fileName) || fileName.includes(".test.")) continue;
  const source = readFileSync(new URL(fileName, import.meta.url), "utf8");
  for (const nativeApi of [
    "getCurrent" + "WebviewWindow",
    "set" + "Focusable",
    "set" + "Focus",
    "set" + "IgnoreCursorEvents",
  ]) {
    assert.equal(
      source.includes(nativeApi),
      false,
      `${fileName} must not own overlay native API ${nativeApi}`,
    );
  }
  assert.equal(
    new RegExp("\\.(?:show|hide)\\s*\\(").test(source),
    false,
    `${fileName} must not own overlay native show/hide`,
  );
}

console.log("recordingOverlayLifecycle: all assertions passed");
