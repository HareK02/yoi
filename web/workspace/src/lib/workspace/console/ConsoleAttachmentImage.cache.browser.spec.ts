// @vitest-environment happy-dom

import { cleanup, fireEvent, render, waitFor } from "@testing-library/svelte";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import ConsoleAttachmentImage from "./ConsoleAttachmentImage.svelte";
import {
  clearConsoleAttachmentCache,
  CONSOLE_ATTACHMENT_CACHE_LIMITS as limits,
  consoleAttachmentCacheSnapshot as snapshot,
  loadConsoleAttachment,
} from "./attachment-loader.ts";

// 本番component→loaderを接続する。代替はHTTP・viewport通知・ObjectURLのブラウザ境界。
const attachment = {
  attachment_id: "same",
  media_type: "image/png",
  byte_len: 3,
};
const response = () => new Response(new Uint8Array([1, 2, 3]));
let fetcher: ReturnType<typeof vi.fn<typeof fetch>>;
let created: string[];
let revoked: string[];

beforeEach(() => {
  fetcher = vi.fn<typeof fetch>().mockImplementation(async () => response());
  vi.stubGlobal("fetch", fetcher);
  vi.stubGlobal(
    "IntersectionObserver",
    class {
      constructor(private callback: IntersectionObserverCallback) {}
      observe() {
        queueMicrotask(() =>
          this.callback(
            [{ isIntersecting: true } as IntersectionObserverEntry],
            this as unknown as IntersectionObserver,
          )
        );
      }
      disconnect() {}
    },
  );
  created = [];
  revoked = [];
  vi.spyOn(URL, "createObjectURL").mockImplementation(() => {
    const url = `blob:owned-${created.length}`;
    created.push(url);
    return url;
  });
  vi.spyOn(URL, "revokeObjectURL").mockImplementation((url) =>
    revoked.push(url)
  );
});

afterEach(() => {
  cleanup();
  clearConsoleAttachmentCache();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

test("two displays own independent ObjectURLs through cache eviction, clear and sibling disposal", async () => {
  const a = render(ConsoleAttachmentImage, { attachment, url: "/shared" });
  const b = render(ConsoleAttachmentImage, { attachment, url: "/shared" });
  await waitFor(() => expect(created).toHaveLength(2));
  expect(fetcher).toHaveBeenCalledTimes(1);
  expect(snapshot().entries).toBe(1);
  for (let i = 0; i < limits.entries; i++) {
    await loadConsoleAttachment(`/evict/${i}`);
  }
  expect(snapshot().entries).toBe(limits.entries);
  expect(revoked).toEqual([]);
  await fireEvent.click(
    b.getAllByRole("button", { name: "Enlarge tool output image" })[1],
  );
  expect((b.getByRole("dialog") as HTMLDialogElement).open).toBe(true);
  clearConsoleAttachmentCache();
  a.unmount();
  expect(revoked).toEqual([created[0]]);
  expect((b.getByRole("dialog") as HTMLDialogElement).open).toBe(true);
  expect(b.getByAltText("Tool output attachment").getAttribute("src")).toBe(
    created[1],
  );
  b.unmount();
  expect(revoked).toEqual(created);
  const c = render(ConsoleAttachmentImage, { attachment, url: "/shared" });
  await c.findByAltText("Tool output attachment");
  expect(fetcher).toHaveBeenCalledTimes(limits.entries + 2);
});

test("disposal cancels only its waiter; final disposal aborts fetch and late success stays uncached", async () => {
  let resolve!: (value: Response) => void;
  fetcher.mockImplementationOnce(() => new Promise((done) => resolve = done));
  const a = render(ConsoleAttachmentImage, { attachment, url: "/shared" });
  const b = render(ConsoleAttachmentImage, { attachment, url: "/shared" });
  await waitFor(() => expect(fetcher).toHaveBeenCalledTimes(1));
  const signal = fetcher.mock.calls[0][1]!.signal!;
  a.unmount();
  expect(signal.aborted).toBe(false);
  expect(snapshot().inFlight).toBe(1);
  b.unmount();
  expect(signal.aborted).toBe(true);
  expect(snapshot().inFlight).toBe(0);
  resolve(response());
  // Wait through the actual response body and loader continuation, not a fixed sleep.
  await loadConsoleAttachment("/flush");
  expect(created).toHaveLength(0);
  expect(snapshot()).toEqual({ entries: 1, bytes: 3, inFlight: 0 });
});

test("Session switch cancels stale work and denied responses stay local and retryable", async () => {
  let resolve!: (value: Response) => void;
  fetcher.mockImplementationOnce(() => new Promise((done) => resolve = done))
    .mockResolvedValueOnce(new Response(null, { status: 403 }));
  const view = render(ConsoleAttachmentImage, {
    attachment,
    url: "/sessions/old/attachments/same",
  });
  await waitFor(() => expect(fetcher).toHaveBeenCalledTimes(1));
  const oldSignal = fetcher.mock.calls[0][1]!.signal!;
  await view.rerender({ attachment, url: "/sessions/new/attachments/same" });
  await view.findByText("Image access was denied");
  expect(oldSignal.aborted).toBe(true);
  expect(snapshot().entries).toBe(0);
  resolve(response());
  await fireEvent.click(view.getByRole("button", { name: "Retry" }));
  await view.findByAltText("Tool output attachment");
  expect(created).toHaveLength(1);
  expect(fetcher).toHaveBeenCalledTimes(3);
  expect(snapshot()).toEqual({ entries: 1, bytes: 3, inFlight: 0 });
  await view.rerender({ attachment, url: null });
  expect(revoked).toEqual(created);
  expect(view.getByText("Image Session is unavailable")).toBeTruthy();
});
