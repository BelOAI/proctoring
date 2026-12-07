/** Refresh a caller-controlled review workspace while capture and uploads progress. */
export function watchReviewWorkspace<T>(
  load: () => Promise<T>,
  onUpdate: (workspace: T) => void,
  onError?: (error: unknown) => void,
  intervalMs = 5000,
): () => void {
  if (!Number.isInteger(intervalMs) || intervalMs < 1000 || intervalMs > 60_000) {
    throw new RangeError("Review refresh interval must be between 1000 and 60000 milliseconds");
  }
  let stopped = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const refresh = async () => {
    try {
      const workspace = await load();
      if (!stopped) onUpdate(workspace);
    } catch (error) {
      if (!stopped) onError?.(error);
    } finally {
      if (!stopped) timer = setTimeout(() => void refresh(), intervalMs);
    }
  };
  void refresh();
  return () => {
    stopped = true;
    if (timer) clearTimeout(timer);
  };
}
