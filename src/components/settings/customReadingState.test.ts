// Standalone assert check (no JS unit-test runner in this repo). Run with:
//   bun src/components/settings/customReadingState.test.ts
import assert from "node:assert/strict";
import {
  createCustomReadingStateReconciler,
  shouldReplaceCustomReadingDraft,
  type CustomReadingStateResult,
} from "./customReadingState.ts";

const initialState = {
  sentences: ["First sentence.", "Second sentence."],
  current_index: 0,
  captured_count: 0,
  session_active: true,
};
const authoritativeState = {
  ...initialState,
  current_index: 1,
  captured_count: 1,
};

let releaseInitial: ((result: CustomReadingStateResult) => void) | undefined;
let calls = 0;
const appliedStates: (typeof initialState)[] = [];
const reconciler = createCustomReadingStateReconciler(
  async () => {
    calls += 1;
    if (calls === 1) {
      return new Promise<CustomReadingStateResult>((resolve) => {
        releaseInitial = resolve;
      });
    }
    return { status: "ok", data: authoritativeState };
  },
  (state) => appliedStates.push(state),
);

const initialRefresh = reconciler.refresh();
// A transient event can contain stale/synthesized progress. Event handling
// requests a refresh but does not pass this payload into displayed state.
const transientCaptureEvent = {
  outcome: "completed" as const,
  current_index: 2,
  captured_count: 2,
};
assert.notEqual(
  transientCaptureEvent.current_index,
  authoritativeState.current_index,
);
const eventRefresh = reconciler.refresh();
releaseInitial?.({ status: "ok", data: initialState });
await Promise.all([initialRefresh, eventRefresh]);

assert.equal(calls, 2);
assert.deepEqual(appliedStates[appliedStates.length - 1], authoritativeState);

const failedCaptureEvent = {
  outcome: "failed" as const,
  current_index: 2,
  captured_count: 2,
};
const failedCaptureState = {
  ...authoritativeState,
  current_index: 1,
  captured_count: 1,
  session_active: true,
};
const failedCaptureReconciler = createCustomReadingStateReconciler(
  async () => ({ status: "ok", data: failedCaptureState }),
  (state) => appliedStates.push(state),
);
assert.equal(failedCaptureEvent.outcome, "failed");
await failedCaptureReconciler.refresh();
assert.deepEqual(appliedStates[appliedStates.length - 1], failedCaptureState);
assert.equal(appliedStates[appliedStates.length - 1]?.current_index, 1);
assert.equal(appliedStates[appliedStates.length - 1]?.captured_count, 1);

let releaseUnmounted: ((result: CustomReadingStateResult) => void) | undefined;
const unmountedStates: (typeof initialState)[] = [];
const unmountedReconciler = createCustomReadingStateReconciler(
  () =>
    new Promise<CustomReadingStateResult>((resolve) => {
      releaseUnmounted = resolve;
    }),
  (state) => unmountedStates.push(state),
);
const unmountedRefresh = unmountedReconciler.refresh();
unmountedReconciler.dispose();
releaseUnmounted?.({ status: "ok", data: authoritativeState });
await unmountedRefresh;
assert.deepEqual(unmountedStates, []);

assert.equal(
  shouldReplaceCustomReadingDraft(false, authoritativeState),
  true,
  "clean drafts follow authoritative backend sentences",
);
assert.equal(
  shouldReplaceCustomReadingDraft(true, {
    ...authoritativeState,
    session_active: false,
  }),
  false,
  "inactive unsaved drafts survive focus/visibility reconciliation",
);
assert.equal(
  shouldReplaceCustomReadingDraft(true, authoritativeState),
  true,
  "an active session replaces a stale draft with its locked sentence list",
);

console.log("customReadingState: all assertions passed");
