export type ReviewConfirmationResult =
  | { status: "ok" }
  | { status: "error"; error: unknown };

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
