// Standalone assert check (no JS unit-test runner in this repo). Run with:
//   bun src/overlay/trainingReview.test.ts
import assert from "node:assert";
import { explicitlyConfirmReview } from "./trainingReview.ts";

let receivedId: number | undefined;
await explicitlyConfirmReview(42, async (id) => {
  receivedId = id;
  return { status: "ok", data: null };
});
assert.equal(receivedId, 42);

await assert.rejects(
  () =>
    explicitlyConfirmReview(7, async () => ({
      status: "error",
      error: "candidate is no longer pending review",
    })),
  /candidate is no longer pending review/,
);

console.log("trainingReview: all assertions passed");
