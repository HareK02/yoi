import { afterEach, expect, test, vi } from "vitest";
import {
  clearConsoleAttachmentCache,
  CONSOLE_ATTACHMENT_CACHE_LIMITS as limits,
  consoleAttachmentCacheSnapshot as snapshot,
  ConsoleAttachmentFetchError,
  loadConsoleAttachment as load,
} from "./attachment-loader.ts";

const response = (bytes = 3) =>
  new Response(new Uint8Array(bytes), {
    headers: { "content-type": "image/png" },
  });
function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => resolve = done);
  return { promise, resolve };
}
function fetcher(bytes = 3) {
  return vi.fn<typeof fetch>().mockImplementation(async () => response(bytes));
}

afterEach(() => {
  clearConsoleAttachmentCache();
  vi.useRealTimers();
});

test("lazy requests share a fetch and Blob, then reuse success", async () => {
  const gate = deferred<Response>();
  const fetch = vi.fn<typeof globalThis.fetch>().mockReturnValue(gate.promise);
  expect(fetch).not.toHaveBeenCalled();
  const a = load("/a", { fetcher: fetch });
  const b = load("/a", { fetcher: fetch });
  expect(snapshot().inFlight).toBe(1);
  gate.resolve(response());
  const blob = await a;
  expect(await b).toBe(blob);
  expect(await load("/a", { fetcher: fetch })).toBe(blob);
  expect(fetch).toHaveBeenCalledExactlyOnceWith("/a", {
    credentials: "same-origin",
    signal: expect.any(AbortSignal),
  });
  expect(snapshot()).toEqual({ entries: 1, bytes: 3, inFlight: 0 });
});

test("entry budget evicts least recently used success but does not destroy returned Blobs", async () => {
  const fetch = fetcher();
  const oldest = await load("/0", { fetcher: fetch });
  for (let i = 1; i < limits.entries; i++) {
    await load(`/${i}`, { fetcher: fetch });
  }
  expect(await load("/0", { fetcher: fetch })).toBe(oldest);
  await load("/next", { fetcher: fetch });
  expect(snapshot()).toEqual({
    entries: limits.entries,
    bytes: limits.entries * 3,
    inFlight: 0,
  });
  expect(await load("/0", { fetcher: fetch })).toBe(oldest);
  expect(fetch).toHaveBeenCalledTimes(limits.entries + 1);
  await load("/1", { fetcher: fetch });
  expect(fetch).toHaveBeenCalledTimes(limits.entries + 2);
  expect(await oldest.arrayBuffer()).toHaveProperty("byteLength", 3);
});

test("content bytes evict before the entry limit and oversized images are displayable but not cached", async () => {
  const fetch = fetcher(10 * 1024 * 1024);
  for (let i = 0; i < 5; i++) await load(`/large/${i}`, { fetcher: fetch });
  expect(snapshot()).toEqual({
    entries: 3,
    bytes: 30 * 1024 * 1024,
    inFlight: 0,
  });
  const oversized = await load("/oversized", {
    fetcher: fetcher(limits.bytes + 1),
  });
  expect(oversized.size).toBe(limits.bytes + 1);
  expect(snapshot().bytes).toBe(30 * 1024 * 1024);
  expect(snapshot().entries).toBe(3);
});

test("idle expiry runs without another request, while a cache hit renews only that image", async () => {
  vi.useFakeTimers();
  const fetch = fetcher();
  await load("/old", { fetcher: fetch });
  await vi.advanceTimersByTimeAsync(limits.idleMs / 2);
  await load("/fresh", { fetcher: fetch });
  await load("/old", { fetcher: fetch });
  await vi.advanceTimersByTimeAsync(limits.idleMs / 2);
  expect(snapshot().entries).toBe(2);
  // loadやsnapshotによるpruneではなくtimer自身の解放を確認する。
  await vi.advanceTimersByTimeAsync(limits.idleMs / 2);
  expect(vi.getTimerCount()).toBe(0);
  expect(snapshot()).toEqual({ entries: 0, bytes: 0, inFlight: 0 });
});

test("one consumer abort does not cancel another display's shared request", async () => {
  const gate = deferred<Response>();
  const fetch = vi.fn<typeof globalThis.fetch>().mockReturnValue(gate.promise);
  const controller = new AbortController();
  const a = load("/shared", { fetcher: fetch, signal: controller.signal });
  const b = load("/shared", { fetcher: fetch });
  const cancelled = expect(a).rejects.toMatchObject({ name: "AbortError" });
  controller.abort();
  await cancelled;
  expect(fetch.mock.calls[0][1]?.signal?.aborted).toBe(false);
  gate.resolve(response());
  expect((await b).size).toBe(3);
  expect(snapshot()).toEqual({ entries: 1, bytes: 3, inFlight: 0 });
});

test.each(["abort", "clear"] as const)(
  "%s prevents old completion from repopulating or removing a new request",
  async (action) => {
    const old = deferred<Response>();
    const fresh = deferred<Response>();
    const fetch = vi.fn<typeof globalThis.fetch>()
      .mockReturnValueOnce(old.promise).mockReturnValueOnce(fresh.promise);
    const controller = new AbortController();
    const a = load("/same", { fetcher: fetch, signal: controller.signal });
    const cancelled = expect(a).rejects.toMatchObject({ name: "AbortError" });
    if (action === "abort") controller.abort();
    else clearConsoleAttachmentCache();
    await cancelled;
    expect(fetch.mock.calls[0][1]?.signal?.aborted).toBe(true);
    const b = load("/same", { fetcher: fetch });
    // abortを無視するtransportとbodyの遅延完了を再現する。
    const oldResponse = response(7);
    const readBody = vi.spyOn(oldResponse, "blob");
    old.resolve(oldResponse);
    await vi.waitFor(() =>
      expect(readBody.mock.settledResults[0]?.type).toBe("fulfilled")
    );
    expect(snapshot()).toEqual({ entries: 0, bytes: 0, inFlight: 1 });
    const duplicate = load("/same", { fetcher: fetch });
    fresh.resolve(response(5));
    const blob = await b;
    expect(await duplicate).toBe(blob);
    expect(await load("/same", { fetcher: fetch })).toBe(blob);
    expect(fetch).toHaveBeenCalledTimes(2);
    expect(snapshot()).toEqual({ entries: 1, bytes: 5, inFlight: 0 });
  },
);

test.each(["abort", "clear"] as const)(
  "%s during body read releases waiters and ignores late body",
  async (action) => {
    const body = deferred<Blob>();
    const oldResponse = response();
    const readBody = vi.spyOn(oldResponse, "blob").mockReturnValue(
      body.promise,
    );
    const fetch = vi.fn<typeof globalThis.fetch>().mockResolvedValueOnce(
      oldResponse,
    )
      .mockImplementation(async () => response(5));
    const controller = new AbortController();
    const a = load("/body", { fetcher: fetch, signal: controller.signal });
    const cancelled = expect(a).rejects.toMatchObject({ name: "AbortError" });
    await vi.waitFor(() => expect(readBody).toHaveBeenCalledOnce());
    if (action === "abort") controller.abort();
    else clearConsoleAttachmentCache();
    await cancelled;
    const fresh = await load("/body", { fetcher: fetch });
    body.resolve(new Blob([new Uint8Array(7)]));
    await vi.waitFor(() =>
      expect(readBody.mock.settledResults[0]?.type).toBe("fulfilled")
    );
    expect(await load("/body", { fetcher: fetch })).toBe(fresh);
    expect(snapshot()).toEqual({ entries: 1, bytes: 5, inFlight: 0 });
  },
);

test("clear cancels every shared waiter, removes successes, and abort before load never fetches", async () => {
  const gate = deferred<Response>();
  const fetch = vi.fn<typeof globalThis.fetch>().mockReturnValue(gate.promise);
  await load("/cached", { fetcher: fetcher() });
  const a = expect(load("/pending", { fetcher: fetch })).rejects.toMatchObject({
    name: "AbortError",
  });
  const b = expect(load("/pending", { fetcher: fetch })).rejects.toMatchObject({
    name: "AbortError",
  });
  clearConsoleAttachmentCache();
  await Promise.all([a, b]);
  gate.resolve(response());
  const signal = AbortSignal.abort();
  await expect(load("/aborted", { fetcher: fetch, signal })).rejects
    .toMatchObject({ name: "AbortError" });
  expect(fetch).toHaveBeenCalledTimes(1);
  expect(snapshot()).toEqual({ entries: 0, bytes: 0, inFlight: 0 });
});

test.each([[401, "unauthorized"], [403, "unauthorized"], [404, "missing"], [
  410,
  "expired",
], [500, "failed"]])(
  "HTTP %s is local, classified as %s and not cached; retry and other images work",
  async (status, kind) => {
    const fetch = vi.fn<typeof globalThis.fetch>()
      .mockResolvedValueOnce(new Response(null, { status: status as number }))
      .mockImplementation(async () => response());
    await expect(load("/bad", { fetcher: fetch })).rejects.toMatchObject({
      kind,
    });
    expect(snapshot()).toEqual({ entries: 0, bytes: 0, inFlight: 0 });
    expect((await load("/other", { fetcher: fetch })).size).toBe(3);
    expect((await load("/bad", { fetcher: fetch })).size).toBe(3);
    expect(fetch).toHaveBeenCalledTimes(3);
  },
);

test.each(["transport", "body"])(
  "%s failure releases the request for retry",
  async (phase) => {
    const fetch = vi.fn<typeof globalThis.fetch>().mockImplementation(
      async () => {
        if (phase === "transport") throw new TypeError("offline");
        const result = response();
        vi.spyOn(result, "blob").mockRejectedValue(
          new TypeError("body interrupted"),
        );
        return result;
      },
    );
    await expect(load("/failure", { fetcher: fetch })).rejects.toBeInstanceOf(
      ConsoleAttachmentFetchError,
    );
    expect(snapshot()).toEqual({ entries: 0, bytes: 0, inFlight: 0 });
    expect((await load("/failure", { fetcher: fetcher() })).size).toBe(3);
  },
);

test("full Session URL isolates both cached and pending identical attachment IDs", async () => {
  const fetch = fetcher();
  const prefix = "/api/w/workspace/runtimes/runtime/workers/worker/sessions/";
  const a = await load(`${prefix}one/attachments/same`, { fetcher: fetch });
  const b = await load(`${prefix}two/attachments/same`, { fetcher: fetch });
  expect(a).not.toBe(b);
  expect(fetch).toHaveBeenCalledTimes(2);
});
