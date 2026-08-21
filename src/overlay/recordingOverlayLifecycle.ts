export type Cleanup = () => void;

export interface AsyncDisposalGate {
  /** Retain a cleanup, or run it immediately after disposal. */
  retain(cleanup: Cleanup): void;
  /** Adopt the cleanup returned by an asynchronous setup operation. */
  adopt(cleanup: Cleanup): void;
  dispose(): void;
  isDisposed(): boolean;
}

/**
 * Own cleanups from asynchronous setup without leaving a race between setup
 * resolution and effect cleanup. Late listeners are disposed as soon as their
 * unlisten function becomes available.
 */
export function createAsyncDisposalGate(): AsyncDisposalGate {
  let disposed = false;
  const cleanups = new Set<Cleanup>();

  const runCleanup = (cleanup: Cleanup) => {
    try {
      cleanup();
    } catch {
      // Cleanup is best effort; one failed unlisten must not strand the rest.
    }
  };

  const retain = (cleanup: Cleanup) => {
    if (disposed) {
      runCleanup(cleanup);
      return;
    }
    cleanups.add(cleanup);
  };

  return {
    retain,
    adopt: retain,
    dispose: () => {
      if (disposed) return;
      disposed = true;
      const pendingCleanups = [...cleanups];
      cleanups.clear();
      pendingCleanups.forEach(runCleanup);
    },
    isDisposed: () => disposed,
  };
}

export interface OverlayOperationToken {
  readonly generation: number;
  readonly entryId: number;
}

export interface OverlayOperationSlot {
  current: OverlayOperationToken | null;
}

/** Clear only request locks belonging to the still-current review operation. */
export function clearMatchingReviewRequestSlots(
  slots: readonly OverlayOperationSlot[],
  operation: OverlayOperationToken,
  isCurrent: () => boolean,
): boolean {
  if (!isCurrent()) return false;

  let cleared = false;
  for (const slot of slots) {
    const candidate = slot.current;
    if (
      candidate?.generation === operation.generation &&
      candidate.entryId === operation.entryId
    ) {
      slot.current = null;
      cleared = true;
    }
  }
  return cleared;
}

export interface OverlayOperationGuard {
  currentGeneration(): number;
  invalidate(): number;
  isCurrentGeneration(generation: number): boolean;
  begin(entryId: number): OverlayOperationToken | null;
  isCurrent(token: OverlayOperationToken, entryId: number): boolean;
  dispose(): void;
  isDisposed(): boolean;
}

/**
 * Invalidate asynchronous review work whenever the overlay record changes or
 * the overlay is destroyed. Entry identity alone is insufficient because a
 * replacement payload can reuse an entry id.
 */
export function createOverlayOperationGuard(): OverlayOperationGuard {
  let generation = 0;
  let disposed = false;

  return {
    currentGeneration: () => generation,
    invalidate: () => {
      if (!disposed) generation += 1;
      return generation;
    },
    isCurrentGeneration: (candidateGeneration) =>
      !disposed && candidateGeneration === generation,
    begin: (entryId) => (disposed ? null : { generation, entryId }),
    isCurrent: (token, entryId) =>
      !disposed && token.generation === generation && token.entryId === entryId,
    dispose: () => {
      if (disposed) return;
      disposed = true;
      generation += 1;
    },
    isDisposed: () => disposed,
  };
}

export type BoundedRetryOutcome = "succeeded" | "failed" | "cancelled";

export interface BoundedRetryOptions {
  attempt(): Promise<boolean>;
  isCurrent(): boolean;
  maxAttempts: number;
  delayMs?: number;
  wait?: (delayMs: number) => Promise<void>;
  onAttemptError?: (error: unknown) => void;
  onTerminalFailure?: () => void;
}

export interface BoundedRetryRunner {
  run(options: BoundedRetryOptions): Promise<BoundedRetryOutcome>;
  invalidate(): void;
  isRunning(): boolean;
}

const waitForRetry = (delayMs: number) =>
  new Promise<void>((resolve) => {
    globalThis.setTimeout(resolve, delayMs);
  });

/**
 * Run one semantic overlay command with a small bounded retry budget. The
 * caller's lifecycle predicate is checked around every await so replacement or
 * disposal makes stale work inert. Concurrent calls share the active run rather
 * than issuing duplicate native commands.
 */
export function createBoundedRetryRunner(): BoundedRetryRunner {
  let generation = 0;
  let inFlight: Promise<BoundedRetryOutcome> | null = null;

  const run = (options: BoundedRetryOptions) => {
    if (inFlight) return inFlight;

    const runGeneration = generation;
    const isCurrent = () => runGeneration === generation && options.isCurrent();
    const execute = async (): Promise<BoundedRetryOutcome> => {
      const requestedAttempts = Number.isFinite(options.maxAttempts)
        ? Math.floor(options.maxAttempts)
        : 1;
      const maxAttempts = Math.min(5, Math.max(1, requestedAttempts));
      const wait = options.wait ?? waitForRetry;
      const delayMs = Math.max(0, options.delayMs ?? 0);

      for (
        let attemptNumber = 1;
        attemptNumber <= maxAttempts;
        attemptNumber += 1
      ) {
        if (!isCurrent()) return "cancelled";

        let succeeded = false;
        try {
          succeeded = await options.attempt();
        } catch (error) {
          try {
            options.onAttemptError?.(error);
          } catch {
            // Diagnostics must not turn a handled command failure into a rejection.
          }
        }

        if (!isCurrent()) return "cancelled";
        if (succeeded) return "succeeded";
        if (attemptNumber === maxAttempts) {
          try {
            options.onTerminalFailure?.();
          } catch {
            // Terminal UI cleanup is best effort and the outcome remains failed.
          }
          return "failed";
        }

        try {
          await wait(delayMs);
        } catch (error) {
          try {
            options.onAttemptError?.(error);
          } catch {
            // Preserve the bounded failure outcome.
          }
          if (!isCurrent()) return "cancelled";
          try {
            options.onTerminalFailure?.();
          } catch {
            // Preserve the bounded failure outcome.
          }
          return "failed";
        }
      }

      return "failed";
    };

    const activeRun = execute();
    inFlight = activeRun;
    void activeRun.then(
      () => {
        if (inFlight === activeRun) inFlight = null;
      },
      () => {
        if (inFlight === activeRun) inFlight = null;
      },
    );
    return activeRun;
  };

  return {
    run,
    invalidate: () => {
      generation += 1;
      inFlight = null;
    },
    isRunning: () => inFlight !== null,
  };
}

/**
 * Persist timeout provenance when possible, then always ask the native owner to
 * dismiss the matching review. The explicit catch prevents a rejected timeout
 * command from creating the old `.finally()`-only unhandled rejection path.
 */
export async function settleTrainingReviewTimeout(
  markTimeout: () => Promise<unknown>,
  dismiss: () => Promise<void>,
  onTimeoutError?: (error: unknown) => void,
): Promise<void> {
  try {
    await markTimeout();
  } catch (error) {
    onTimeoutError?.(error);
  }
  await dismiss();
}
