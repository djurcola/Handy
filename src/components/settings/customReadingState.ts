import type { CustomReadingSessionState } from "@/bindings";

export type CustomReadingStateResult =
  | { status: "ok"; data: CustomReadingSessionState }
  | { status: "error"; error: string };

export interface CustomReadingStateReconciler {
  refresh(): Promise<void>;
  dispose(): void;
}

/** Invoke a backend command only while its owning component is mounted. */
export async function invokeWhenMounted<T>(
  isMounted: () => boolean,
  command: () => Promise<T>,
): Promise<T | undefined> {
  if (!isMounted()) return undefined;
  return command();
}

/** Preserve an inactive, unsaved sentence-list draft when focus/visibility
 * reconciliation reads the last persisted backend list. Active sessions lock
 * the editor, so their authoritative list can always replace a stale draft. */
export function shouldReplaceCustomReadingDraft(
  draftDirty: boolean,
  state: CustomReadingSessionState,
): boolean {
  return !draftDirty || state.session_active;
}

/**
 * Serialize backend state queries while coalescing requests made during an
 * in-flight query. The backend response, rather than an event payload, is the
 * only state passed to the displayed-session callback.
 */
export function createCustomReadingStateReconciler(
  getState: () => Promise<CustomReadingStateResult>,
  applyState: (state: CustomReadingSessionState) => void,
): CustomReadingStateReconciler {
  let disposed = false;
  let refreshRequested = false;
  let activeRefresh: Promise<void> | null = null;

  const refresh = (): Promise<void> => {
    if (disposed) return Promise.resolve();

    if (activeRefresh) {
      refreshRequested = true;
      return activeRefresh;
    }

    const run = async () => {
      do {
        refreshRequested = false;
        try {
          const result = await getState();
          if (!disposed && result.status === "ok") {
            applyState(result.data);
          }
        } catch {
          // Keep the last authoritative state visible if a refresh fails.
        }
      } while (!disposed && refreshRequested);
    };

    const promise = run().finally(() => {
      if (activeRefresh === promise) activeRefresh = null;
    });
    activeRefresh = promise;
    return promise;
  };

  return {
    refresh,
    dispose: () => {
      disposed = true;
      refreshRequested = false;
    },
  };
}
