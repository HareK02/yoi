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
import WorkdirCapacitySection from "./WorkdirCapacitySection.svelte";
import type { WorkingDirectorySummary } from "#lib/generated/workdir-api.ts";
import type { CapacityReadResult } from "./capacity-view.ts";

afterEach(cleanup);
const workdir = (id: string): WorkingDirectorySummary => ({
  working_directory_id: id,
  display_name: id,
  source: { kind: "repository", repository_key: "main" },
  materializer_kind: "runtime_git_clone",
  status: "active",
});
const workdirs = [workdir("a"), workdir("b")];
const snapshot = {
  path: ".",
  observedAt: 1796529600000,
  total: 4096n,
  free: 10n,
  available: 0n,
};
const drain = () => new Promise<void>((resolve) => setImmediate(resolve));

test("selecting performs one initial read, failed capacity never mutates inventory, and inventory refresh invalidates previous observations", async () => {
  let finish!: (value: CapacityReadResult) => void;
  const pending = new Promise<CapacityReadResult>((resolve) =>
    finish = resolve
  );
  const readCapacity = vi.fn().mockReturnValueOnce(pending).mockResolvedValue({
    snapshot,
  });
  const props = { workspaceId: "w", runtimeId: "r", workdirs, readCapacity };
  const ui = render(WorkdirCapacitySection, props);
  expect(ui.getByRole("status").textContent).toContain("not yet observed");
  expect(readCapacity).not.toHaveBeenCalled();
  const selection = ui.getByRole("combobox", { name: "Workdir to observe" });
  await fireEvent.change(selection, { target: { value: "a" } });
  await waitFor(() => expect(readCapacity).toHaveBeenCalledTimes(1));
  expect(readCapacity).toHaveBeenLastCalledWith("w", "a");
  await fireEvent.change(selection, { target: { value: "b" } });
  await ui.findByText("4 KiB");
  expect(readCapacity).toHaveBeenLastCalledWith("w", "b");
  await act(async () => {
    finish({ snapshot: { ...snapshot, total: 33n } });
    await drain();
  });
  expect(ui.queryByText("33 B")).toBeNull();
  expect(workdirs.map((row) => row.working_directory_id)).toEqual(["a", "b"]);
  await ui.rerender({ ...props, workdirs: [...workdirs] });
  await waitFor(() => expect(readCapacity).toHaveBeenCalledTimes(3));
  await ui.rerender({ ...props, workdirs: [workdir("a")] });
  expect(ui.queryByText("4 KiB")).toBeNull();
  expect(ui.getByRole("status").textContent).toContain("not yet observed");
});

test("route changes clear selected Workdir and delayed results, including deletion/reconnection of same opaque ID", async () => {
  let finish!: (value: CapacityReadResult) => void;
  const readCapacity = vi.fn(() =>
    new Promise<CapacityReadResult>((resolve) => finish = resolve)
  );
  const props = { workspaceId: "w", runtimeId: "r", workdirs, readCapacity };
  const ui = render(WorkdirCapacitySection, props);
  await fireEvent.change(ui.getByRole("combobox"), { target: { value: "a" } });
  await waitFor(() => expect(readCapacity).toHaveBeenCalledTimes(1));
  await ui.rerender({ ...props, workspaceId: "other" });
  expect((ui.getByRole("combobox") as HTMLSelectElement).value).toBe("");
  await act(async () => {
    finish({ snapshot });
    await drain();
  });
  expect(ui.queryByText("4 KiB")).toBeNull();
  await ui.rerender({ ...props, workdirs: [] });
  await ui.rerender({ ...props, workdirs: [workdir("a")] });
  expect(ui.getByRole("status").textContent).toContain("not yet observed");
  expect(readCapacity).toHaveBeenCalledTimes(1);
  expect(ui.getByText(/does not reserve capacity/)).toBeTruthy();
  expect(ui.getByText(/not a Workspace total/)).toBeTruthy();
});
