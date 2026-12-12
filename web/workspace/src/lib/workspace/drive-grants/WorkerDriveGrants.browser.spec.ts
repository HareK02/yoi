// @vitest-environment happy-dom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import { tick } from "svelte";
import WorkerDriveGrants from "./WorkerDriveGrants.svelte";
import {
  createDriveGrant,
  listDriveGrants,
  parseDriveGrantListResponse,
  revokeDriveGrant,
} from "./api.ts";
import type { DriveGrantResponse } from "#lib/generated/drive-api.ts";

const workers = [
  {
    runtime_id: "runtime-a",
    worker_id: "worker",
    display_name: "Alpha",
    label: "Alpha",
  },
  {
    runtime_id: "runtime-b",
    worker_id: "worker",
    display_name: "Beta",
    label: "Beta",
  },
];
function grant(
  overrides: Partial<DriveGrantResponse> = {},
): DriveGrantResponse {
  return {
    grant_id: "1",
    workspace_id: "space",
    runtime_id: "runtime-a",
    worker_id: "worker",
    access: "read_only",
    revoked: false,
    created_by: "owner",
    created_at: "now",
    revoked_by: null,
    revoked_at: null,
    ...overrides,
  };
}
const page = (
  grants: DriveGrantResponse[] = [],
  next_after: string | null = null,
) => Response.json({ grants, next_after });
function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}
async function select(index = 0) {
  await fireEvent.change(screen.getByRole("combobox", { name: "Worker" }), {
    target: {
      value: JSON.stringify([
        workers[index].runtime_id,
        workers[index].worker_id,
      ]),
    },
  });
}
const props = { workspaceId: "space", workers, canManage: true };
const mark = () => screen.findByRole("button", { name: "Mark legacy grant 1 revoked" });
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

test("non-owner has no legacy audit surface or requests", async () => {
  const fetch = vi.fn();
  vi.stubGlobal("fetch", fetch);
  render(WorkerDriveGrants, { ...props, canManage: false });
  await tick();
  expect(
    screen.queryByRole("region", { name: "Legacy Worker Drive grant history" }),
  ).toBeNull();
  expect(fetch).not.toHaveBeenCalled();
});

test.each([[], [grant()], [grant({ revoked: true })]].map((grants) => ({ grants })))(
  "legacy rows never expose issuance or claim effective access: $grants",
  async ({ grants }) => {
    const fetch = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) => page(grants));
    vi.stubGlobal("fetch", fetch);
    render(WorkerDriveGrants, props);
    await select();
    await waitFor(() => expect(screen.queryByText("Loading all grant pages…")).toBeNull());
    expect(screen.getByText(/these grants no longer authorize Drive access/))
      .toBeTruthy();
    expect(screen.queryByRole("button", { name: /Add Drive|Create Drive/ }))
      .toBeNull();
    expect(screen.queryByRole("combobox", { name: "Access" })).toBeNull();
    if (grants.length) {
      expect(await screen.findByText(/No effective access/)).toBeTruthy();
      expect(screen.getByText(/common execution grant/)).toBeTruthy();
      if (grants[0].revoked) {
        expect(screen.queryByRole("button", { name: /Mark legacy/ }))
          .toBeNull();
      }
    } else {expect(
        await screen.findByText(/This does not describe current access/),
      ).toBeTruthy();}
    expect(fetch.mock.calls.every((call) => !call[1]?.method)).toBe(true);
  },
);

test("catalog readiness gates selection and removed Workers cannot retain audit controls", async () => {
  const fetch = vi.fn(async () => page([grant()]));
  vi.stubGlobal("fetch", fetch);
  const view = render(WorkerDriveGrants, { ...props, workersReady: false });
  expect(screen.queryByRole("combobox")).toBeNull();
  expect(fetch).not.toHaveBeenCalled();
  await view.rerender({ workersReady: true });
  await select();
  await mark();
  await view.rerender({ workers: [workers[1]] });
  expect(screen.queryByRole("button", { name: /Mark legacy/ })).toBeNull();
  expect(
    (screen.getByRole("combobox", { name: "Worker" }) as HTMLSelectElement)
      .value,
  ).toBe("");
});

test("all pages must complete; history matches Workspace, Runtime and Worker including revoked records", async () => {
  const second = deferred<Response>();
  const fetch = vi.fn().mockResolvedValueOnce(
    page([grant({ runtime_id: "runtime-b" })], "1"),
  ).mockReturnValueOnce(second.promise);
  vi.stubGlobal("fetch", fetch);
  render(WorkerDriveGrants, props);
  await select();
  await waitFor(() => expect(fetch).toHaveBeenCalledTimes(2));
  expect(fetch.mock.calls[1][0]).toBe(
    "/api/w/space/drive/grants?limit=200&after=1",
  );
  expect(screen.queryByText(/No legacy Drive grant records/)).toBeNull();
  second.resolve(
    page([
      grant({ grant_id: "2" }),
      grant({ grant_id: "3", worker_id: "another" }),
      grant({ grant_id: "4", revoked: true }),
    ]),
  );
  expect(
    await screen.findByRole("button", { name: "Mark legacy grant 2 revoked" }),
  ).toBeTruthy();
  expect(screen.getAllByRole("button", { name: /Mark legacy/ })).toHaveLength(
    1,
  );
  expect(screen.getByText(/Grant 4 · Marked revoked/)).toBeTruthy();
  expect(screen.queryByText(/Grant 1 ·/)).toBeNull();
});

test.each(["read_only", "read_write"] as const)(
  "marking historical %s revoked uses authenticated audit API without claiming current revocation",
  async (access) => {
    const row = grant({ access });
    const revoked = grant({
      access,
      revoked: true,
      revoked_at: "now",
      revoked_by: "owner",
    });
    const fetch = vi.fn().mockResolvedValueOnce(page([row]))
      .mockResolvedValueOnce(Response.json(revoked)).mockResolvedValueOnce(
        page([revoked]),
      );
    vi.stubGlobal("fetch", fetch);
    render(WorkerDriveGrants, props);
    await select();
    await fireEvent.click(await mark());
    expect(
      await screen.findByText(
        "Legacy record marked revoked. Current Drive access is unchanged.",
      ),
    ).toBeTruthy();
    await screen.findByText(/Grant 1 · Marked revoked/);
    expect(fetch.mock.calls[1][0]).toBe("/api/w/space/drive/grants/1");
    expect(fetch.mock.calls[1][1]).toMatchObject({
      method: "DELETE",
      credentials: "same-origin",
    });
    expect(screen.queryByRole("button", { name: /Mark legacy/ })).toBeNull();
  },
);

test.each(["typed unknown", "transport loss", "malformed success"])(
  "%s blocks blind audit retry until explicit refresh",
  async (kind) => {
    const fetch = vi.fn().mockResolvedValueOnce(page([grant()]));
    if (kind === "transport loss") {
      fetch.mockRejectedValueOnce(new Error("lost"));
    } else {fetch.mockResolvedValueOnce(
        kind === "typed unknown"
          ? Response.json({
            code: "outcome_unknown",
            classification: "unknown",
            message: "unknown",
          }, { status: 503 })
          : Response.json({}),
      );}
    fetch.mockResolvedValueOnce(page([grant({ revoked: true })]));
    vi.stubGlobal("fetch", fetch);
    render(WorkerDriveGrants, props);
    await select();
    await fireEvent.click(await mark());
    expect((await screen.findByRole("alert")).textContent).toContain(
      "outcome unknown",
    );
    expect(screen.queryByRole("button", { name: /Mark legacy/ })).toBeNull();
    expect(screen.queryByText(/Legacy record marked revoked/)).toBeNull();
    expect(fetch).toHaveBeenCalledTimes(2);
    await fireEvent.click(
      screen.getByRole("button", { name: "Refresh grants" }),
    );
    await screen.findByText(/Grant 1 · Marked revoked/);
    expect(fetch.mock.calls.filter((call) => call[1]?.method === "DELETE"))
      .toHaveLength(1);
  },
);

test("typed audit denial is not unknown or success", async () => {
  vi.stubGlobal(
    "fetch",
    vi.fn().mockResolvedValueOnce(page([grant()])).mockResolvedValueOnce(
      Response.json({
        code: "denied",
        classification: "not_committed",
        message: "Drive access denied",
      }, { status: 403 }),
    ),
  );
  render(WorkerDriveGrants, props);
  await select();
  await fireEvent.click(await mark());
  expect((await screen.findByRole("alert")).textContent).toBe(
    "Drive access denied",
  );
  expect(screen.queryByText(/Legacy record marked revoked/)).toBeNull();
});

test.each(["Worker", "Workspace", "permission", "removed Worker"])(
  "late audit mutation cannot affect changed %s scope",
  async (change) => {
    const pending = deferred<Response>();
    vi.stubGlobal(
      "fetch",
      vi.fn().mockResolvedValueOnce(page([grant()])).mockReturnValueOnce(
        pending.promise,
      ).mockResolvedValue(page()),
    );
    const view = render(WorkerDriveGrants, props);
    await select();
    await fireEvent.click(await mark());
    if (change === "Worker") await select(1);
    if (change === "Workspace") await view.rerender({ workspaceId: "other" });
    if (change === "permission") await view.rerender({ canManage: false });
    if (change === "removed Worker") {
      await view.rerender({
        workers: [workers[1]],
      });
    }
    pending.resolve(Response.json(grant({ revoked: true })));
    await pending.promise;
    await tick();
    await tick();
    expect(screen.queryByText(/Legacy record marked revoked/)).toBeNull();
    expect(screen.queryByRole("button", { name: /Mark legacy/ })).toBeNull();
  },
);

test("late list response cannot replace selected Worker history", async () => {
  const pending = deferred<Response>();
  vi.stubGlobal(
    "fetch",
    vi.fn().mockReturnValueOnce(pending.promise).mockResolvedValueOnce(
      page([grant({ runtime_id: "runtime-b", grant_id: "2" })]),
    ),
  );
  render(WorkerDriveGrants, props);
  await select();
  await select(1);
  await screen.findByRole("button", { name: "Mark legacy grant 2 revoked" });
  pending.resolve(page([grant()]));
  await pending.promise;
  await tick();
  await tick();
  expect(screen.queryByRole("button", { name: "Mark legacy grant 1 revoked" }))
    .toBeNull();
});

test.each(["renamed", "readiness refresh"])(
  "catalog %s cannot abandon or duplicate in-flight audit mutation",
  async (change) => {
    const pending = deferred<Response>();
    const fetch = vi.fn().mockResolvedValueOnce(page([grant()]))
      .mockReturnValueOnce(pending.promise).mockResolvedValueOnce(
        page([grant({ revoked: true })]),
      );
    vi.stubGlobal("fetch", fetch);
    const view = render(WorkerDriveGrants, props);
    await select();
    const button = await mark();
    await fireEvent.click(button);
    await fireEvent.click(button);
    if (change === "renamed") {
      await view.rerender({
        workers: workers.map((worker) => ({
          ...worker,
          display_name: "renamed",
        })),
      });
    } else {
      await view.rerender({ workersReady: false });
      await view.rerender({ workersReady: true });
    }
    expect((await mark() as HTMLButtonElement).disabled).toBe(true);
    expect(fetch.mock.calls.filter((call) => call[1]?.method === "DELETE"))
      .toHaveLength(1);
    pending.resolve(Response.json(grant({ revoked: true })));
    expect(
      await screen.findByText(
        "Legacy record marked revoked. Current Drive access is unchanged.",
      ),
    ).toBeTruthy();
  },
);

test("complete long Worker identifiers remain in disclosure without issuance controls", async () => {
  const item = {
    ...workers[0],
    runtime_id: `runtime-${"r".repeat(140)}`,
    worker_id: `worker-${"w".repeat(140)}`,
    display_name: "Long Worker name ".repeat(12),
  };
  vi.stubGlobal("fetch", vi.fn(async () => page()));
  render(WorkerDriveGrants, { ...props, workers: [item] });
  await fireEvent.change(screen.getByRole("combobox", { name: "Worker" }), {
    target: { value: JSON.stringify([item.runtime_id, item.worker_id]) },
  });
  await screen.findByText(/No legacy Drive grant records/);
  const identity = screen.getByText("Worker identity").closest("details");
  expect(screen.getByText(item.runtime_id).closest("details")).toBe(identity);
  expect(screen.getByText(item.worker_id).closest("details")).toBe(identity);
});

test("parser rejects malformed access, missing revocation state and noncanonical cursors", () => {
  for (
    const value of [
      { grants: [grant({ access: "admin" as never })], next_after: null },
      { grants: [{ ...grant(), revoked: undefined }], next_after: null },
      { grants: [], next_after: "01" },
    ]
  ) expect(() => parseDriveGrantListResponse(value)).toThrow();
});

test("foreign Workspace pages and cyclic cursors cannot become complete history", async () => {
  for (
    const result of [page([grant({ workspace_id: "other" })]), page([], "1")]
  ) {
    vi.stubGlobal("fetch", vi.fn(async () => result));
    await expect(listDriveGrants("space")).rejects.toThrow();
  }
});

test("legacy issuance rejection stays typed and never becomes an unknown outcome", async () => {
  vi.stubGlobal(
    "fetch",
    vi.fn(async () =>
      Response.json({
        code: "invalid",
        classification: "not_committed",
        message: "Use common execution permissions",
      }, { status: 400 })
    ),
  );
  await expect(
    createDriveGrant("space", {
      runtime_id: "runtime-a",
      worker_id: "worker",
      access: "read_only",
    }),
  ).rejects.toMatchObject({ outcome: "not_committed" });
});

test("audit revoke response with wrong Worker identity is unknown", async () => {
  vi.stubGlobal(
    "fetch",
    vi.fn(async () => Response.json(grant({ runtime_id: "runtime-b", revoked: true }))),
  );
  await expect(revokeDriveGrant("space", grant())).rejects.toMatchObject({
    outcome: "unknown",
  });
});
