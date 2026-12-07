// @vitest-environment happy-dom
import { cleanup, fireEvent, render } from "@testing-library/svelte";
import { afterEach, expect, test } from "vitest";
import CapacitySnapshot from "./CapacitySnapshot.svelte";

afterEach(cleanup);
const observation = {
  path: ".",
  observedAt: 1796529600000,
  total: 18446744073709551615n,
  free: 9007199254740993n,
  available: 0n,
};

test("snapshot labels filesystem values, UTC observation and exact large counts without a usage bar", async () => {
  const ui = render(CapacitySnapshot, observation);
  expect(ui.getByText("16 EiB")).toBeTruthy();
  expect(ui.getByText("0 B")).toBeTruthy();
  const time = ui.container.querySelector("time")!;
  expect(time.dateTime).toBe(new Date(observation.observedAt).toISOString());
  expect(time.textContent).toBe(time.dateTime);
  expect(ui.getByText("Logical directory")).toBeTruthy();
  expect(ui.container.querySelector("progress")).toBeNull();
  await fireEvent.click(ui.getByText("Free space, inodes and exact values"));
  expect(ui.getByText("18446744073709551615")).toBeTruthy();
  expect(ui.getByText("9007199254740993 (8 PiB)")).toBeTruthy();
  expect(ui.getByText("Not provided by this filesystem")).toBeTruthy();
  expect(ui.getByText(/difference is not Workdir usage/)).toBeTruthy();
});

test("zero total capacity is successful data, and zero inode count is not unsupported", () => {
  const ui = render(CapacitySnapshot, {
    ...observation,
    total: 0n,
    free: 0n,
    available: 0n,
    inodeTotal: 0n,
    inodeFree: 0n,
  });
  expect(ui.getAllByText("0 B")).toHaveLength(2);
  expect(ui.getByText("Free inodes").nextElementSibling?.textContent).toContain(
    "No free inodes observed",
  );
  expect(ui.getByText("Free inodes").nextElementSibling?.textContent).toMatch(
    /^0/,
  );
  expect(ui.queryByText("Not provided by this filesystem")).toBeNull();
});
