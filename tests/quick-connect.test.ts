import { getEventListeners } from "node:events";
import test from "node:test";
import assert from "node:assert/strict";

import { pauseOrTabReturn, quickConnect, type QuickConnectServer } from "../src/lib/quick-connect.ts";

type Poll = Awaited<ReturnType<QuickConnectServer["poll"]>>;
type Start = Awaited<ReturnType<QuickConnectServer["start"]>>;

const started = { handle: "h1", code: "123456", approveUrl: "https://jf/" } as Start;
const approved = { status: "approved", server: { name: "Living Room" } } as Poll;
const waiting: Poll = { status: "waiting" };

function attempt(answers: Poll[], overrides: Partial<QuickConnectServer> = {}) {
  const controller = new AbortController();
  const shown: string[] = [];
  const canceled: string[] = [];
  let polls = 0;
  const server: QuickConnectServer = {
    start: async () => started,
    poll: async () => answers[polls++] ?? waiting,
    cancel: async (handle) => void canceled.push(handle),
    ...overrides,
  };
  const run = (pause: () => Promise<void> = async () => {}) =>
    quickConnect(server, pause, ({ code }) => shown.push(code), controller.signal);
  return { controller, shown, canceled, run, polls: () => polls };
}

test("polls until Jellyfin approves", async () => {
  const { run, shown, canceled, polls } = attempt([waiting, waiting, approved]);
  assert.deepEqual(await run(), approved);
  assert.deepEqual([shown, canceled, polls()], [["123456"], [], 3]);
});

test("reports an expired code", async () => {
  assert.deepEqual(await attempt([{ status: "expired" }]).run(), { status: "expired" });
});

test("leaving before the server answers shows no code and cancels it", async () => {
  let answer: (value: Start) => void = () => {};
  const start = () => new Promise<Start>((resolve) => (answer = resolve));
  const { controller, run, shown, canceled, polls } = attempt([approved], { start });
  const result = run();
  controller.abort();
  answer(started);
  assert.deepEqual(await result, { status: "abandoned" });
  assert.deepEqual([shown, canceled, polls()], [[], ["h1"], 0]);
});

test("leaving while waiting stops polling and cancels the code", async () => {
  const { controller, run, canceled, polls } = attempt([waiting]);
  let pauses = 0;
  const result = await run(async () => {
    if (++pauses === 2) controller.abort();
  });
  assert.deepEqual(result, { status: "abandoned" });
  assert.deepEqual([canceled, polls()], [["h1"], 1]);
});

test("leaving during a poll cancels at once, and an approval is still reported", async () => {
  const controller = new AbortController();
  const canceled: string[] = [];
  const server = {
    start: async () => started,
    poll: async (): Promise<Poll> => {
      controller.abort();
      assert.deepEqual(canceled, ["h1"]);
      return approved;
    },
    cancel: async (handle: string) => void canceled.push(handle),
  };
  const result = await quickConnect(server, async () => {}, () => {}, controller.signal);
  assert.deepEqual([result, canceled], [approved, ["h1"]]);
});

test("leaving during a poll that is still waiting stops without another pause", async () => {
  const controller = new AbortController();
  let pauses = 0;
  const server = {
    start: async () => started,
    poll: async () => (controller.abort(), waiting),
    cancel: async () => {},
  };
  const pause = async () => void pauses++;
  const result = await quickConnect(server, pause, () => {}, controller.signal);
  assert.deepEqual([result, pauses], [{ status: "abandoned" }, 1]);
});

test("a failed poll cancels the code and is passed on", async () => {
  const poll = () => Promise.reject(new Error("offline"));
  const { run, canceled } = attempt([], { poll });
  await assert.rejects(run(), /offline/);
  assert.deepEqual(canceled, ["h1"]);
});

test("a pause ends after its time, when the tab returns, or when leaving", async (context) => {
  context.mock.timers.enable({ apis: ["setTimeout"] });
  const tab = Object.assign(new EventTarget(), { visibilityState: "visible" });
  Object.defineProperty(globalThis, "document", { value: tab, configurable: true });
  const leave = new AbortController();
  const endings = [
    () => context.mock.timers.tick(2000),
    () => tab.dispatchEvent(new Event("visibilitychange")),
    () => leave.abort(),
  ];
  for (const end of endings) {
    const pause = pauseOrTabReturn(leave.signal);
    end();
    await pause;
  }
  assert.equal(getEventListeners(leave.signal, "abort").length, 0);
  assert.equal(getEventListeners(tab, "visibilitychange").length, 0);
});

test("a failed start is passed on", async () => {
  const start = () => Promise.reject(new Error("unreachable"));
  await assert.rejects(attempt([], { start }).run(), /unreachable/);
});
