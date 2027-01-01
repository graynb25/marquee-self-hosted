import type { JellyfinQuickConnectPoll, JellyfinQuickConnectStart } from "./api";

export interface QuickConnectServer {
  start(): Promise<JellyfinQuickConnectStart>;
  poll(handle: string): Promise<JellyfinQuickConnectPoll>;
  cancel(handle: string): Promise<void>;
}

export type QuickConnectResult =
  | Exclude<JellyfinQuickConnectPoll, { status: "waiting" }>
  | { status: "abandoned" };

export async function quickConnect(
  server: QuickConnectServer,
  pause: (signal: AbortSignal) => Promise<void>,
  onWaiting: (started: JellyfinQuickConnectStart) => void,
  signal: AbortSignal,
): Promise<QuickConnectResult> {
  const started = await server.start();
  const cancel = (): void => void server.cancel(started.handle).catch(() => undefined);
  if (signal.aborted) {
    cancel();
    return { status: "abandoned" };
  }

  signal.addEventListener("abort", cancel);
  try {
    onWaiting(started);
    while (!signal.aborted) {
      await pause(signal);
      if (signal.aborted) break;
      const answer = await server.poll(started.handle);
      if (answer.status !== "waiting") return answer;
    }
    return { status: "abandoned" };
  } catch (error) {
    if (!signal.aborted) cancel();
    throw error;
  } finally {
    signal.removeEventListener("abort", cancel);
  }
}

export function pauseOrTabReturn(signal: AbortSignal): Promise<void> {
  return new Promise((resolve) => {
    const listeners = new AbortController();
    const finish = (): void => {
      clearTimeout(timer);
      listeners.abort();
      resolve();
    };
    const onVisibilityChange = (): void => {
      if (document.visibilityState === "visible") finish();
    };
    const timer = setTimeout(finish, 2000);
    const options = { signal: listeners.signal };
    document.addEventListener("visibilitychange", onVisibilityChange, options);
    signal.addEventListener("abort", finish, options);
  });
}
