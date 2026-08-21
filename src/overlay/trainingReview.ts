export type ReviewConfirmationResult =
  | { status: "ok" }
  | { status: "error"; error: unknown };

type ReviewTimeoutPayload = {
  history_entry_id: number;
  review_generation: number;
};

/** Forward both backend-issued review identity fields without substituting a
 * frontend lifecycle counter for the native generation. */
export function markReviewTimeout<TResult>(
  review: ReviewTimeoutPayload,
  mark: (entryId: number, reviewGeneration: number) => Promise<TResult>,
): Promise<TResult> {
  return mark(review.history_entry_id, review.review_generation);
}

/**
 * Confirm the immutable direct model output only when the backend accepts the
 * pending-review transition. Callers dismiss their UI only after this resolves.
 */
export async function explicitlyConfirmReview(
  historyEntryId: number,
  confirm: (id: number) => Promise<ReviewConfirmationResult>,
): Promise<void> {
  const result = await confirm(historyEntryId);
  if (result.status === "error") {
    throw new Error(String(result.error));
  }
}
