// @vitest-environment happy-dom
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
} from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import { setImmediate } from "node:timers";
import WorkdirCapacity from "./WorkdirCapacity.svelte";
import type { CapacityReadResult } from "./capacity-view.ts";
import { failureNotice } from "#lib/workspace/failure/model.ts";

afterEach(cleanup);
const snapshot = {
  path: ".",
  observedAt: 1796529600000,
  total: 1024n ** 4n,
  free: 500n,
  available: 0n,
};
function deferred() {
  let resolve!: (value: CapacityReadResult) => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<CapacityReadResult>((yes, no) => {
    resolve = yes;
    reject = no;
  });
  return { promise, resolve, reject };
}
const drain = () => new Promise<void>((resolve) => setImmediate(resolve));

for (
  const availability of [
    "unsupported",
    "denied",
    "disconnected",
    "failure",
  ] as const
) {
  test(`${availability} is distinct from zero bytes, offers only manual retry and preserves list scope`, async () => {
    const read = vi.fn(async (): Promise<CapacityReadResult> => ({
      failure: {
        availability,
        notice: failureNotice({ kind: "http", status: 503 }),
      },
    }));
    const ui = render(WorkdirCapacity, { targetKey: "workdir-a", read });
    await ui.findByRole("alert");
    expect(ui.queryByText("0 B")).toBeNull();
    expect(read).toHaveBeenCalledTimes(1);
    const states = {
      unsupported: "not supported",
      denied: "Permission denied",
      disconnected: "provider disconnected",
      failure: "could not be observed",
    };
    expect(ui.getByRole("status").textContent).toContain(states[availability]);
    await fireEvent.click(ui.getByRole("button", { name: "Refresh capacity" }));
    await waitFor(() => expect(read).toHaveBeenCalledTimes(2));
  });
}

test("initial read, loading deduplication, successful zero and failed refresh retain timestamped stale values", async () => {
  const initial = deferred();
  const refresh = deferred();
  const read = vi.fn().mockReturnValueOnce(initial.promise).mockReturnValueOnce(
    refresh.promise,
  );
  const ui = render(WorkdirCapacity, { targetKey: "a", read });
  const reading = await ui.findByRole("button", { name: "Reading capacity…" });
  expect((reading as HTMLButtonElement).disabled).toBe(true);
  expect(ui.getByRole("status").textContent).toContain(
    "Reading filesystem capacity",
  );
  await fireEvent.click(reading);
  expect(read).toHaveBeenCalledTimes(1);
  await act(async () => {
    initial.resolve({ snapshot });
  });
  await ui.findByText("1 TiB");
  expect(ui.getByText("0 B")).toBeTruthy();
  expect(ui.getByRole("status").textContent).toContain("capacity observed");
  await fireEvent.click(ui.getByRole("button", { name: "Refresh capacity" }));
  expect(ui.getByRole("status").textContent).toContain(
    "Previous observation remains",
  );
  expect(ui.getByText("1 TiB")).toBeTruthy();
  await act(async () => {
    refresh.reject(new TypeError("private transport detail"));
  });
  await ui.findByRole("alert");
  expect(ui.getByRole("status").textContent).toContain("not a current reading");
  expect(ui.container.querySelector("time")?.dateTime).toBe(
    new Date(snapshot.observedAt).toISOString(),
  );
  expect(ui.queryByText(/private transport detail/)).toBeNull();
  expect(read).toHaveBeenCalledTimes(2);
});

for (const oldOutcome of ["success", "failure", "rejection"] as const) {
  test(`A→B→A ignores delayed ${oldOutcome}, including when newer A is loading`, async () => {
    const a1 = deferred();
    const b = deferred();
    const a2 = deferred();
    const readA1 = vi.fn(() => a1.promise);
    const readB = vi.fn(() => b.promise);
    const readA2 = vi.fn(() => a2.promise);
    const ui = render(WorkdirCapacity, { targetKey: "a", read: readA1 });
    await waitFor(() => expect(readA1).toHaveBeenCalledTimes(1));
    await ui.rerender({ targetKey: "b", read: readB });
    await waitFor(() => expect(readB).toHaveBeenCalledTimes(1));
    await ui.rerender({ targetKey: "a", read: readA2 });
    await waitFor(() => expect(readA2).toHaveBeenCalledTimes(1));
    await act(async () => {
      if (oldOutcome === "success") {
        a1.resolve({ snapshot: { ...snapshot, total: 99n } });
      } else if (oldOutcome === "failure") {
        a1.resolve({
          failure: {
            availability: "denied",
            notice: failureNotice({ kind: "http", status: 503 }),
          },
        });
      } else a1.reject(new Error("old private error"));
      b.resolve({ snapshot: { ...snapshot, total: 88n } });
      await drain();
    });
    expect(ui.queryByText("99 B")).toBeNull();
    expect(ui.queryByText("88 B")).toBeNull();
    expect(ui.queryByRole("alert")).toBeNull();
    expect(
      (ui.getByRole("button", {
        name: "Reading capacity…",
      }) as HTMLButtonElement).disabled,
    ).toBe(true);
    await act(async () => {
      a2.resolve({ snapshot });
    });
    await ui.findByText("1 TiB");
  });
}

test("refresh cannot roll back a newer observation, and unmount ignores late results", async () => {
  const read = vi.fn().mockResolvedValueOnce({ snapshot })
    .mockResolvedValueOnce({
      snapshot: {
        ...snapshot,
        observedAt: snapshot.observedAt - 1000,
        total: 42n,
      },
    });
  const ui = render(WorkdirCapacity, { targetKey: "a", read });
  await ui.findByText("1 TiB");
  await fireEvent.click(ui.getByRole("button", { name: "Refresh capacity" }));
  await ui.findByRole("alert");
  expect(ui.getByText("1 TiB")).toBeTruthy();
  expect(ui.queryByText("42 B")).toBeNull();
  const pending = deferred();
  await ui.rerender({
    targetKey: "reconnected-a",
    read: () => pending.promise,
  });
  expect(ui.queryByText("1 TiB")).toBeNull();
  ui.unmount();
  await act(async () => {
    pending.reject(new Error("after deletion"));
    await drain();
  });
});
