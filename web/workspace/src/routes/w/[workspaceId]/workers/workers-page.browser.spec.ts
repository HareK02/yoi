// @vitest-environment happy-dom
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import { writable } from "svelte/store";
import type { ComponentProps } from "svelte";
import type { SubscriptionFrame } from "#lib/generated/protocol.ts";
import type {
  RuntimeCleanupPlanResponse,
  Worker,
} from "#lib/workspace/sidebar/types.ts";
import {
  disposeWorkspaceWorkersStore,
  refreshWorkspaceWorkers,
  type WorkspaceWorkersState,
} from "#lib/workspace/sidebar/worker-subscription.ts";
import WorkspaceAlerts from "#lib/workspace/alerts/WorkspaceAlerts.svelte";
import {
  clearWorkspaceAlerts,
  pushWorkspaceAlert,
  workspaceAlerts,
} from "#lib/workspace/alerts/store.ts";
import { canDeleteSidebarWorker } from "#lib/workspace/sidebar/worker-actions.ts";
import {
  cleanupConflict,
  deletionCases,
  deletionResponse,
  removalConflictProblem,
  removalLookupProblem,
  removalStoreProblem,
  removalWorkerId,
} from "#lib/workspace/failure/runtime-control.test-fixtures.ts";
import { parseWorkerListResponse } from "#lib/workspace/api/workers.ts";
import WorkersPage from "./PageContent.svelte";

const shared = vi.hoisted(() => ({
  stores: new Map(),
  refresh: vi.fn(async (_workspaceId: string) => {}),
  workerFrames: new Map<string, (frame: SubscriptionFrame) => void>(),
}));
vi.mock("#lib/workspace/sidebar/worker-subscription.ts", async (importOriginal) => {
  const actual = await importOriginal<typeof import("#lib/workspace/sidebar/worker-subscription.ts")>();
  return {
    ...actual,
    workspaceWorkersStore: (id: string) => shared.stores.get(id) ?? actual.workspaceWorkersStore(id),
    refreshWorkspaceWorkers: (id: string) => shared.stores.has(id)
      ? shared.refresh(id)
      : actual.refreshWorkspaceWorkers(id),
  };
});

vi.mock("#lib/workspace/multiplexer.ts", () => ({
  workspaceMultiplexer: (id: string) => ({
    subscribe: (_selector: unknown, listener: { onFrame(frame: SubscriptionFrame): void }) => {
      shared.workerFrames.set(id, listener.onFrame);
      return { close: () => shared.workerFrames.delete(id) };
    },
  }),
}));

type Data = ComponentProps<typeof WorkersPage>["data"];
function worker(overrides: Partial<Worker> = {}): Worker {
  return {
    runtime_id: "runtime-a",
    worker_id: "worker-a",
    resource_key: "W-1",
    host_id: "host-a",
    display_name: "Catalog worker",
    label: "worker-a",
    profile: "builtin:coder",
    tags: [],
    workspace: { visibility: "workspace", identity: "workspace-a" },
    availability: "observed",
    lifecycle: "stopped",
    state: "stopped",
    pinned: true,
    retention_state: "pinned",
    implementation: { kind: "runtime", display_hint: "Runtime Worker" },
    workdir_attachments: [],
    diagnostics: [],
    ...{ restore_observation_token: "observation-1" },
    ...overrides,
  };
}
function plan(scenario = "plan-1"): RuntimeCleanupPlanResponse {
  return {
    workspace_id: "page-test",
    generated_at: "2026-10-06T00:00:00Z",
    runtime_id: "runtime-a",
    digest: `digest-${scenario}`,
    diagnostics: [],
    workdirs: [],
    workers: [{
      target_id: `target-${scenario}`,
      action: "worker_delete",
      worker_id: "W-1",
      runtime_worker_id: "worker-a",
      runtime_id: "runtime-a",
      reason: "stopped",
      pinned: false,
      retention_state: "normal",
      linked_workdir_ids: [],
      running_linked: false,
      removal_operation_id: null,
    }],
  };
}
function catalog(id = "page-test") {
  const state = writable<WorkspaceWorkersState>({
    loading: true,
    workers: [],
    catalogWorkers: null,
    catalogRequest: null,
    catalogRefreshing: true,
  });
  shared.stores.set(id, state);
  return state;
}
function data(id = "page-test", item = worker()): Data {
  return {
    workspaceId: id,
    workers: { items: [item] },
    workersError: null,
    cleanupPlans: { "runtime-a": plan() },
    cleanupPlanErrors: {},
  } as unknown as Data;
}
function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}
function publish(store: ReturnType<typeof catalog>, items: Worker[]) {
  store.update((previous) => ({
    loading: false,
    workers: [],
    catalogWorkers: items,
    catalogRequest: new AbortController().signal,
    catalogRefreshing: false,
  }));
}
afterEach(() => {
  cleanup();
  shared.stores.clear();
  vi.clearAllMocks();
  vi.unstubAllGlobals();
  clearWorkspaceAlerts();
});

test("catalog updates preserve retention and workdirs, and stale page data never replaces a ready catalog", async () => {
  const store = catalog();
  vi.stubGlobal("fetch", vi.fn(async () => Response.json(plan())));
  const view = render(WorkersPage, {
    data: data(),
  });
  const attachment: NonNullable<Worker["workdir_attachments"]>[number] = {
    alias: "source",
    effective_permissions: { read: true, write: false, command: false },
    working_directory: {
      working_directory_id: "dir-a",
      display_name: "Retained Workdir",
      status: "active",
      materializer_kind: "client_hosted_external",
      source: {
        kind: "external_grant",
        grant_id: "grant-a",
        grant_permissions: { read: true, write: false, command: false },
      },
    },
  };
  publish(store, [
    worker({
      display_name: "Live catalog",
      retention_state: "retained",
      workdir_attachments: [attachment],
    }),
  ]);
  expect(await screen.findByText("Live catalog")).toBeTruthy();
  expect(screen.getByText("retained")).toBeTruthy();
  expect(screen.getByText(/Retained Workdir/)).toBeTruthy();
  expect(screen.getByRole("button", { name: "Unpin Live catalog" }))
    .toBeTruthy();
  expect(
    screen.getByRole("link", { name: "Live catalog" }).getAttribute("href"),
  ).toBe("/w/page-test/workers/W-1-live-catalog");
  await view.rerender({
    data: data("page-test", worker({ display_name: "Stale loader worker" })),
  });
  expect(screen.getByText("Live catalog")).toBeTruthy();
  expect(screen.queryByText("Stale loader worker")).toBeNull();
});

test("incomplete Workdir observation is not an empty connection and retains verified links", async () => {
  const store = catalog();
  vi.stubGlobal("fetch", vi.fn(async () => Response.json(plan())));
  render(WorkersPage, { data: data() });
  const warning = {
    severity: "warning",
    code: "worker_workdir_observation_incomplete",
    message: "Workdir information could not be fully verified.",
  } as const;
  const snapshot = parseWorkerListResponse({
    workspace_id: "page-test",
    limit: 10,
    source: "fixture",
    items: [
      worker({ display_name: "Complete empty", workdir_attachments: undefined }),
      worker({
        worker_id: "other",
        resource_key: "W-2",
        display_name: "Unverified",
        workdir_attachments: undefined,
        diagnostics: [warning],
      }),
      worker({
        worker_id: "partial",
        resource_key: "W-3",
        display_name: "Partial",
        diagnostics: [warning],
        workdir_attachments: [{
          alias: "source",
          effective_permissions: { read: true, write: false, command: false },
          working_directory: {
            working_directory_id: "dir-visible",
            display_name: "Verified Workdir",
            status: "active",
            materializer_kind: "client_hosted_external",
            source: {
              kind: "external_grant",
              grant_id: "grant-visible",
              grant_permissions: { read: true, write: false, command: false },
            },
          },
        }],
      }),
    ],
  });
  publish(store, snapshot.items);
  const cell = async (name: RegExp) => (await screen.findByRole("row", { name }))
    .querySelectorAll("td")[5].textContent?.trim();
  expect(await cell(/Complete empty/)).toBe("—");
  expect(await cell(/Unverified/)).toBe(warning.message);
  const partial = await cell(/Partial/);
  expect(partial).toContain("source: Verified Workdir");
  expect(partial).toContain(warning.message);
});

test("catalog change invalidates Delete immediately and an older cleanup response cannot restore a stale action", async () => {
  const store = catalog();
  const older = deferred<Response>();
  const newer = deferred<Response>();
  const request = vi.fn().mockReturnValueOnce(older.promise)
    .mockReturnValueOnce(newer.promise);
  vi.stubGlobal("fetch", request);
  render(WorkersPage, { data: data() });
  publish(store, [worker({ pinned: false })]);
  await waitFor(() => expect(request).toHaveBeenCalledTimes(1));
  expect(screen.queryByRole("button", { name: "Delete Catalog worker" }))
    .toBeNull();
  publish(store, [worker({ pinned: false, state: "idle" })]);
  await waitFor(() => expect(request).toHaveBeenCalledTimes(2));
  newer.resolve(Response.json({ ...plan("new"), workers: [] }));
  older.resolve(Response.json(plan("old")));
  await new Promise((done) => setTimeout(done, 0));
  expect(screen.queryByRole("button", { name: "Delete Catalog worker" }))
    .toBeNull();
  expect(
    request.mock.calls.every(([url]) =>
      !String(url).endsWith("/cleanup-executions")
    ),
  ).toBe(true);
});

test("refresh start invalidates an installed Delete candidate without requesting cleanup from the old catalog", async () => {
  const store = catalog();
  const request = vi.fn(async () => Response.json(plan()));
  vi.stubGlobal("fetch", request);
  render(WorkersPage, { data: data() });
  publish(store, [worker({ pinned: false })]);
  expect(await screen.findByRole("button", { name: "Delete Catalog worker" }))
    .toBeTruthy();
  expect(request).toHaveBeenCalledTimes(1);

  // The flag itself invalidates plans, independently of the catalog request identity.
  store.update((previous) => ({ ...previous, catalogRefreshing: true }));
  await waitFor(() =>
    expect(screen.queryByRole("button", { name: "Delete Catalog worker" }))
      .toBeNull()
  );
  store.update((previous) => ({ ...previous }));
  await new Promise((done) => setTimeout(done, 0));
  expect(request).toHaveBeenCalledTimes(1);
  expect(screen.queryByRole("button", { name: "Delete Catalog worker" }))
    .toBeNull();

  // No catalog or request change on completion: the transition still reloads.
  store.update((previous) => ({ ...previous, catalogRefreshing: false }));
  expect(await screen.findByRole("button", { name: "Delete Catalog worker" }))
    .toBeTruthy();
  expect(request).toHaveBeenCalledTimes(2);
});

test.each(["during refresh", "after completion"] as const)(
  "a previous cleanup GET arriving %s cannot reinstall a stale candidate; completion reschedules cleanup",
  async (settlement) => {
    const store = catalog();
    const older = deferred<Response>();
    const newer = deferred<Response>();
    const request = vi.fn().mockReturnValueOnce(older.promise)
      .mockReturnValueOnce(newer.promise);
    vi.stubGlobal("fetch", request);
    render(WorkersPage, { data: data() });
    publish(store, [worker({ pinned: false })]);
    await waitFor(() => expect(request).toHaveBeenCalledTimes(1));

    store.update((previous) => ({
      ...previous,
      catalogRefreshing: true,
      catalogRequest: new AbortController().signal,
      catalogWorkers: [
        worker({ pinned: false, display_name: "Overlay worker" }),
      ],
    }));
    expect(await screen.findByText("Overlay worker")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Delete Overlay worker" }))
      .toBeNull();
    expect(request).toHaveBeenCalledTimes(1);
    if (settlement === "during refresh") {
      older.resolve(Response.json(plan("stale")));
      await new Promise((done) => setTimeout(done, 0));
      expect(screen.queryByRole("button", { name: "Delete Overlay worker" }))
        .toBeNull();
    }

    // Successful catalog GET retains exactly the same catalog and catalog request identity.
    store.update((previous) => ({ ...previous, catalogRefreshing: false }));
    await waitFor(() => expect(request).toHaveBeenCalledTimes(2));
    if (settlement === "after completion") {
      older.resolve(Response.json(plan("stale")));
      await new Promise((done) => setTimeout(done, 0));
      expect(screen.queryByRole("button", { name: "Delete Overlay worker" }))
        .toBeNull();
    }
    newer.resolve(Response.json({ ...plan("fresh"), workers: [] }));
    await new Promise((done) => setTimeout(done, 0));
    expect(screen.queryByRole("button", { name: "Delete Overlay worker" }))
      .toBeNull();
    expect(request).toHaveBeenCalledTimes(2);
    expect(
      request.mock.calls.every(([url]) =>
        String(url).endsWith("/cleanup-plan")
      ),
    ).toBe(true);
  },
);

test("restore follow-up cannot request cleanup while the authoritative catalog refresh remains unresolved", async () => {
  const store = catalog();
  const request = vi.fn(async (input: RequestInfo | URL) =>
    String(input).endsWith("/restore")
      ? restoreResponse("accepted")
      : Response.json(plan())
  );
  vi.stubGlobal("fetch", request);
  render(WorkersPage, { data: data() });
  publish(store, [worker({ pinned: false })]);
  expect(await screen.findByRole("button", { name: "Delete Catalog worker" }))
    .toBeTruthy();
  shared.refresh.mockImplementationOnce(async () => {
    store.update((previous) => ({
      ...previous,
      catalogRefreshing: true,
      catalogRequest: new AbortController().signal,
    }));
  });
  await fireEvent.click(
    screen.getByRole("button", { name: "Restore Catalog worker" }),
  );
  await waitFor(() =>
    expect(
      (screen.getByRole("button", {
        name: "Pin Catalog worker",
      }) as HTMLButtonElement).disabled,
    ).toBe(false)
  );
  expect(screen.queryByRole("button", { name: "Delete Catalog worker" }))
    .toBeNull();
  expect(
    request.mock.calls.filter(([url]) => String(url).endsWith("/cleanup-plan")),
  ).toHaveLength(1);
});

test.each(["switch", "dispose"] as const)(
  "late pin response has no UI, alert, refresh, or cleanup effects after %s",
  async (mode) => {
    catalog();
    catalog("next-workspace");
    const pending = deferred<Response>();
    const request = vi.fn((_input: RequestInfo | URL) => pending.promise);
    vi.stubGlobal("fetch", request);
    let alerts: unknown[] = [];
    const unsubscribe = workspaceAlerts.subscribe((value) => {
      alerts = value;
    });
    const view = render(WorkersPage, {
      data: data(),
    });
    await fireEvent.click(
      screen.getByRole("button", { name: "Unpin Catalog worker" }),
    );
    expect(String(request.mock.calls[0][0])).toContain("/api/w/page-test/");
    if (mode === "switch") {
      await view.rerender({
        data: data("next-workspace", worker({ display_name: "Next worker" })),
      });
    } else view.unmount();
    pending.resolve(
      Response.json({ message: "old pin failure" }, { status: 409 }),
    );
    await pending.promise;
    await new Promise((done) => setTimeout(done, 0));
    expect(shared.refresh).not.toHaveBeenCalled();
    expect(request).toHaveBeenCalledTimes(1);
    expect(alerts).toEqual([]);
    if (mode === "switch") {
      expect(screen.getByRole("button", { name: "Unpin Next worker" }))
        .toBeTruthy();
    }
    unsubscribe();
  },
);

test("a received pin result stays visible when the shared catalog reports its own refresh failure", async () => {
  const workspaceId = "page-test";
  const item = worker({ pinned: false, retention_state: "normal" });
  let catalogState: "before" | "unavailable" | "recovered" = "before";
  const request = vi.fn(async (url: RequestInfo | URL, _init?: RequestInit) => {
    const path = String(url);
    if (path.endsWith("/pin")) {
      catalogState = "unavailable";
      return Response.json({
        workspace_id: workspaceId,
        runtime_id: item.runtime_id,
        worker_id: item.worker_id,
        pinned: true,
        retention_state: "pinned",
      });
    }
    if (path.endsWith("/workers")) {
      if (catalogState === "unavailable") return new Response(null, { status: 503 });
      return Response.json({
        workspace_id: workspaceId,
        source: "fixture",
        limit: 100,
        items: [catalogState === "before" ? item : { ...item, pinned: true, retention_state: "pinned" }],
      });
    }
    if (path.endsWith("/cleanup-plan")) return Response.json(plan());
    if (path.endsWith("/working-directories")) return Response.json({
      workspace_id: workspaceId,
      items: [],
      diagnostics: [],
    });
    throw new Error(`Unexpected fixture request: ${path}`);
  });
  vi.stubGlobal("fetch", request);
  render(WorkspaceAlerts);
  const view = render(WorkersPage, { data: data(workspaceId, item) });
  try {
    await screen.findByRole("button", { name: "Delete Catalog worker" });
    await fireEvent.click(screen.getByRole("button", { name: "Pin Catalog worker" }));
    await screen.findByText("Worker catalog unavailable");
    expect(screen.getByText("Worker pinned")).toBeTruthy();
    expect(screen.queryByText("Worker pin failed")).toBeNull();
    expect(screen.queryByRole("button", { name: "Delete Catalog worker" })).toBeNull();
    expect(request.mock.calls.filter(([url]) => String(url).endsWith("/cleanup-plan"))).toHaveLength(1);

    catalogState = "recovered";
    await refreshWorkspaceWorkers(workspaceId);
    await screen.findByRole("button", { name: "Unpin Catalog worker" });
    expect(screen.queryByText("Worker catalog unavailable")).toBeNull();
    expect(screen.getByText("Worker pinned")).toBeTruthy();
    expect(request.mock.calls.filter(([, init]) => init?.method === "PUT")).toHaveLength(1);
  } finally {
    view.unmount();
    disposeWorkspaceWorkersStore(workspaceId);
  }
});

test("pin notices survive a same-Workspace update and do not leak on Workspace switch or disposal", async () => {
  catalog();
  catalog("next-workspace");
  vi.stubGlobal("fetch", vi.fn(async (url: RequestInfo | URL) => Response.json({
    workspace_id: String(url).split("/")[3], runtime_id: "runtime-a", worker_id: "worker-a", pinned: false, retention_state: "normal",
  })));
  pushWorkspaceAlert("info", "Unrelated notice");
  render(WorkspaceAlerts);
  const view = render(WorkersPage, { data: data() });
  await fireEvent.click(screen.getByRole("button", { name: "Unpin Catalog worker" }));
  await screen.findByText("Worker unpinned");
  await view.rerender({ data: data() });
  expect(screen.getByText("Worker unpinned")).toBeTruthy();

  await view.rerender({ data: data("next-workspace") });
  expect(screen.queryByText("Worker unpinned")).toBeNull();
  expect(screen.getByText("Unrelated notice")).toBeTruthy();
  await fireEvent.click(screen.getByRole("button", { name: "Unpin Catalog worker" }));
  await screen.findByText("Worker unpinned");
  view.unmount();
  await waitFor(() => expect(screen.queryByText("Worker unpinned")).toBeNull());
  expect(screen.getByText("Unrelated notice")).toBeTruthy();
});

test("superseding a pin catalog GET with a subscription refresh still reports the accepted plan's failure", async () => {
  const workspaceId = "page-test";
  const item = worker({ pinned: false, retention_state: "normal" });
  const replacementCatalog = deferred<Response>();
  let workerReads = 0;
  let planReads = 0;
  const firstPinCatalogAborted = vi.fn();
  const request = vi.fn(async (url: RequestInfo | URL, init?: RequestInit) => {
    const path = String(url);
    if (path.endsWith("/pin")) return Response.json({
      workspace_id: workspaceId, runtime_id: "runtime-a", worker_id: "worker-a", pinned: true, retention_state: "pinned",
    });
    if (path.endsWith("/workers")) {
      if (++workerReads === 1) return Response.json({ workspace_id: workspaceId, source: "fixture", limit: 100, items: [item] });
      if (workerReads === 2) {
        return await new Promise<Response>((_resolve, reject) => {
          init?.signal?.addEventListener("abort", () => {
            firstPinCatalogAborted();
            reject(new DOMException("aborted", "AbortError"));
          }, { once: true });
        });
      }
      return replacementCatalog.promise;
    }
    if (path.endsWith("/cleanup-plan")) return ++planReads === 1 ? Response.json(plan()) : new Response(null, { status: 503 });
    if (path.endsWith("/working-directories")) return Response.json({ workspace_id: workspaceId, items: [], diagnostics: [] });
    throw new Error(`Unexpected fixture request: ${path}`);
  });
  vi.stubGlobal("fetch", request);
  render(WorkspaceAlerts);
  const view = render(WorkersPage, { data: data(workspaceId, item) });
  try {
    await screen.findByRole("button", { name: "Delete Catalog worker" });
    const pin = screen.getByRole<HTMLButtonElement>("button", { name: "Pin Catalog worker" });
    await fireEvent.click(pin);
    await waitFor(() => expect(workerReads).toBe(2));
    shared.workerFrames.get(workspaceId)!({
      protocol_version: 2, frame: "response", message: { result: "subscribed", payload: {
        request_id: "fixture-subscribe", subscription_id: "fixture-workers", selector: { topic: "workspace_workers" },
        snapshot: { topic: "workers", data: { workers: [] } },
      } },
    });
    expect(firstPinCatalogAborted).toHaveBeenCalledOnce();
    await waitFor(() => expect(pin.disabled).toBe(false));
    expect(planReads).toBe(1);
    replacementCatalog.resolve(Response.json({
      workspace_id: workspaceId, source: "fixture", limit: 100, items: [{ ...item, pinned: true, retention_state: "pinned" }],
    }));
    await screen.findByText("Cleanup plan refresh failed");
    expect(screen.getByText("Worker pinned")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Delete Catalog worker" })).toBeNull();
    expect(workerReads).toBe(3);
    expect(planReads).toBe(2);
    expect(request.mock.calls.filter(([, init]) => init?.method === "PUT")).toHaveLength(1);
  } finally {
    view.unmount();
    disposeWorkspaceWorkersStore(workspaceId);
  }
});

test("superseding a deletion catalog GET with a subscription refresh still reports the accepted plan's failure", async () => {
  const workspaceId = "page-test";
  const item = worker({ pinned: false, retention_state: "normal" });
  const remaining = worker({ worker_id: "worker-b", resource_key: "W-2", display_name: "Remaining worker" });
  const replacementCatalog = deferred<Response>();
  let workerReads = 0;
  let planReads = 0;
  const firstActionCatalogAborted = vi.fn();
  const request = vi.fn(async (url: RequestInfo | URL, init?: RequestInit) => {
    const path = String(url);
    if (path.endsWith("/cleanup-executions")) return Response.json({
      workspace_id: workspaceId, runtime_id: "runtime-a", executed_at: plan().generated_at,
      results: [{ target_id: plan().workers[0].target_id, action: "worker_delete", status: "deleted", message: "" }],
      plan_after: plan(), diagnostics: [],
    });
    if (path.endsWith("/workers")) {
      if (++workerReads === 1) return Response.json({ workspace_id: workspaceId, source: "fixture", limit: 100, items: [item, remaining] });
      if (workerReads === 2) {
        return await new Promise<Response>((_resolve, reject) => {
          init?.signal?.addEventListener("abort", () => {
            firstActionCatalogAborted();
            reject(new DOMException("aborted", "AbortError"));
          }, { once: true });
        });
      }
      return replacementCatalog.promise;
    }
    if (path.endsWith("/cleanup-plan")) return ++planReads === 1 ? Response.json(plan()) : new Response(null, { status: 503 });
    if (path.endsWith("/working-directories")) return Response.json({ workspace_id: workspaceId, items: [], diagnostics: [] });
    throw new Error(`Unexpected fixture request: ${path}`);
  });
  vi.stubGlobal("fetch", request);
  render(WorkspaceAlerts);
  const view = render(WorkersPage, { data: data(workspaceId, item) });
  try {
    await screen.findByRole("button", { name: "Delete Catalog worker" });
    const action = screen.getByRole<HTMLButtonElement>("button", { name: "Pin Catalog worker" });
    await fireEvent.click(screen.getByRole("button", { name: "Delete Catalog worker" }));
    await fireEvent.click(screen.getByRole("button", { name: "Delete Worker" }));
    await waitFor(() => expect(workerReads).toBe(2));
    shared.workerFrames.get(workspaceId)!({
      protocol_version: 2, frame: "response", message: { result: "subscribed", payload: {
        request_id: "fixture-subscribe", subscription_id: "fixture-workers", selector: { topic: "workspace_workers" },
        snapshot: { topic: "workers", data: { workers: [] } },
      } },
    });
    expect(firstActionCatalogAborted).toHaveBeenCalledOnce();
    await waitFor(() => expect(action.disabled).toBe(false));
    expect(planReads).toBe(1);
    replacementCatalog.resolve(Response.json({
      workspace_id: workspaceId, source: "fixture", limit: 100, items: [remaining],
    }));
    await screen.findByText("Cleanup plan refresh failed");
    expect(screen.getByText("Worker deleted")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Delete Catalog worker" })).toBeNull();
    expect(workerReads).toBe(3);
    expect(planReads).toBe(2);
    expect(request.mock.calls.filter(([, init]) => init?.method === "POST")).toHaveLength(1);
  } finally {
    view.unmount();
    disposeWorkspaceWorkersStore(workspaceId);
  }
});

function denied(): Response {
  return Response.json({
    error: "Forbidden",
    message: "private-canary",
    diagnostics: [{ code: "host_authorization_denied", severity: "error", message: "private-canary" }],
  }, { status: 403 });
}

test("a formal catalog denial hides cached Workers and pin notices until an authorized observation", async () => {
  const workspaceId = "page-test";
  const item = worker({ pinned: false, retention_state: "normal" });
  let observation: "initial" | "denied" | "unavailable" | "recovered" = "initial";
  const request = vi.fn(async (url: RequestInfo | URL, _init?: RequestInit) => {
    const path = String(url);
    if (path.endsWith("/pin")) {
      observation = "denied";
      return Response.json({ workspace_id: workspaceId, runtime_id: "runtime-a", worker_id: "worker-a", pinned: true, retention_state: "pinned" });
    }
    if (path.endsWith("/workers")) {
      if (observation === "denied") return denied();
      if (observation === "unavailable") return new Response(null, { status: 503 });
      return Response.json({ workspace_id: workspaceId, source: "fixture", limit: 100,
        items: [observation === "initial" ? item : { ...item, pinned: true, retention_state: "pinned" }],
      });
    }
    if (path.endsWith("/cleanup-plan")) return Response.json(plan());
    if (path.endsWith("/working-directories")) return Response.json({ workspace_id: workspaceId, items: [], diagnostics: [] });
    throw new Error(`Unexpected fixture request: ${path}`);
  });
  vi.stubGlobal("fetch", request);
  render(WorkspaceAlerts);
  const view = render(WorkersPage, { data: data(workspaceId, item) });
  try {
    await screen.findByRole("button", { name: "Delete Catalog worker" });
    await fireEvent.click(screen.getByRole("button", { name: "Pin Catalog worker" }));
    await screen.findByText(/HTTP 403: Permission denied/);
    expect(screen.queryByText("Worker pinned")).toBeNull();
    expect(screen.queryByText("Catalog worker")).toBeNull();
    expect(screen.queryByRole("button", { name: "Pin Catalog worker" })).toBeNull();
    expect(screen.queryByText("Worker pin change rejected")).toBeNull();
    expect(screen.queryByText(/private-canary/)).toBeNull();
    expect(request.mock.calls.filter(([url]) => String(url).endsWith("/cleanup-plan"))).toHaveLength(1);

    observation = "unavailable";
    await refreshWorkspaceWorkers(workspaceId);
    await screen.findByText(/HTTP 503/);
    expect(screen.queryByText("Catalog worker")).toBeNull();
    observation = "recovered";
    await refreshWorkspaceWorkers(workspaceId);
    await screen.findByRole("button", { name: "Unpin Catalog worker" });
    expect(screen.queryByText("Worker pinned")).toBeNull();
    expect(screen.queryByText("Worker catalog unavailable")).toBeNull();
    expect(request.mock.calls.filter(([, init]) => init?.method === "PUT")).toHaveLength(1);
  } finally {
    view.unmount();
    disposeWorkspaceWorkersStore(workspaceId);
  }
});

test.each([403, 503])("a confirmed deletion is hidden only on access denial or route exit (list HTTP %s)", async (status) => {
  const workspaceId = "page-test";
  const item = worker({ pinned: false, retention_state: "normal" });
  catalog("next-workspace");
  let postCount = 0;
  const request = vi.fn(async (url: RequestInfo | URL) => {
    const path = String(url);
    if (path.endsWith("/cleanup-executions")) {
      postCount++;
      return Response.json({ workspace_id: workspaceId, runtime_id: "runtime-a", executed_at: plan().generated_at,
        results: [{ target_id: plan().workers[0].target_id, action: "worker_delete", status: "deleted", message: "" }],
        plan_after: plan(), diagnostics: [],
      });
    }
    if (path.endsWith("/workers")) {
      if (postCount) return status === 403 ? denied() : new Response(null, { status });
      return Response.json({ workspace_id: workspaceId, source: "fixture", limit: 100, items: [item] });
    }
    if (path.endsWith("/cleanup-plan")) return Response.json(plan());
    if (path.endsWith("/working-directories")) return Response.json({ workspace_id: workspaceId, items: [], diagnostics: [] });
    throw new Error(`Unexpected fixture request: ${path}`);
  });
  vi.stubGlobal("fetch", request);
  pushWorkspaceAlert("info", "Unrelated notice");
  render(WorkspaceAlerts);
  const view = render(WorkersPage, { data: data(workspaceId, item) });
  try {
    await fireEvent.click(await screen.findByRole("button", { name: "Delete Catalog worker" }));
    await fireEvent.click(screen.getByRole("button", { name: "Delete Worker" }));
    await screen.findByText("Worker catalog unavailable");
    expect(Boolean(screen.queryByText("Worker deleted"))).toBe(status === 503);
    expect(screen.getByText("Unrelated notice")).toBeTruthy();
    await view.rerender({ data: data("next-workspace") });
    expect(screen.queryByText("Worker deleted")).toBeNull();
    expect(screen.getByText("Unrelated notice")).toBeTruthy();
    expect(postCount).toBe(1);
  } finally {
    view.unmount();
    disposeWorkspaceWorkersStore(workspaceId);
  }
});

test("unconfirmed and rejected pin commands identify their distinct visible Workers", async () => {
  const store = catalog();
  const first = worker();
  const second = worker({ worker_id: "worker-b", resource_key: "W-2", display_name: "Second Worker" });
  const request = vi.fn(async (url: RequestInfo | URL, _init?: RequestInit) => {
    const path = String(url);
    if (path.endsWith("/worker-a/pin")) throw new Error("private-canary");
    if (path.endsWith("/worker-b/pin")) return denied();
    return Response.json(plan());
  });
  vi.stubGlobal("fetch", request);
  render(WorkspaceAlerts);
  render(WorkersPage, { data: data() });
  publish(store, [first, second]);
  await fireEvent.click(await screen.findByRole("button", { name: "Unpin Catalog worker" }));
  await screen.findByText("Worker pin change unconfirmed");
  await fireEvent.click(screen.getByRole("button", { name: "Unpin Second Worker" }));
  await screen.findByText("Worker pin change rejected");
  expect(screen.getByText(/^W-1: Reload Workers/)).toBeTruthy();
  expect(screen.getByText(/^W-2: Worker pin request failed.*Permission denied/)).toBeTruthy();
  expect(screen.queryByText(/private-canary/)).toBeNull();
  expect(request.mock.calls.filter(([, init]) => init?.method === "DELETE")).toHaveLength(2);
  expect(shared.refresh).not.toHaveBeenCalled();
});

test.each([503, "transport", "different Worker", "unclassified 403", 403] as const)(
  "pin change with %s never reports success or refreshes automatically",
  async (failure) => {
    const store = catalog();
    const request = vi.fn(async (url: RequestInfo | URL, _init?: RequestInit) => {
      if (!String(url).endsWith("/pin")) return Response.json(plan());
      if (failure === "transport") throw new Error("private-canary");
      if (failure === 403) return denied();
      if (failure === "unclassified 403") {
        return Response.json({ error: "Forbidden", message: "private-canary", diagnostics: [] }, { status: 403 });
      }
      if (typeof failure === "number") return new Response(null, { status: failure });
      return Response.json({
        workspace_id: "page-test",
        runtime_id: "runtime-a",
        worker_id: "different-worker",
        pinned: false,
        retention_state: "normal",
      });
    });
    vi.stubGlobal("fetch", request);
    render(WorkspaceAlerts);
    render(WorkersPage, { data: data() });
    publish(store, [worker()]);
    await fireEvent.click(await screen.findByRole("button", { name: "Unpin Catalog worker" }));
    await screen.findByText(failure === 403 ? "Worker pin change rejected" : "Worker pin change unconfirmed");
    expect(screen.queryByText("Worker unpinned")).toBeNull();
    expect(screen.queryByText(/private-canary/)).toBeNull();
    expect(shared.refresh).not.toHaveBeenCalled();
    expect(request.mock.calls.filter(([, init]) => init?.method === "DELETE")).toHaveLength(1);
  },
);

test.each([true, false])("shows the removal refusal without reissuing the pin change (initially pinned: %s)", async (pinned) => {
  const store = catalog();
  const request = vi.fn(async (url: RequestInfo | URL, _init?: RequestInit) => {
    if (!String(url).endsWith("/pin")) return Response.json(plan());
    return Response.json({
      error: "Conflict",
      message: "fixture private body",
      diagnostics: [{
        code: "workspace_worker_retention_removal_conflict",
        message: "fixture private detail",
        severity: "error",
      }],
    }, { status: 409 });
  });
  vi.stubGlobal("fetch", request);
  render(WorkspaceAlerts);
  render(WorkersPage, { data: data() });
  publish(store, [worker({ pinned, retention_state: pinned ? "pinned" : "normal" })]);
  await fireEvent.click(await screen.findByRole("button", { name: pinned ? "Unpin Catalog worker" : "Pin Catalog worker" }));
  await screen.findByText("Worker pin change rejected");
  expect(screen.getByText(/^W-1: .*Pin state was not changed because Worker removal blocks the update/)).toBeTruthy();
  expect(screen.queryByText("Worker pin change unconfirmed")).toBeNull();
  expect(screen.queryByText(/fixture private/)).toBeNull();
  expect(shared.refresh).not.toHaveBeenCalled();
  expect(request.mock.calls.filter(([url]) => String(url).endsWith("/pin")).map(([, init]) => init?.method))
    .toEqual([pinned ? "DELETE" : "PUT"]);
});

test("unpin remains confirmed when the subsequent cleanup plan fails", async () => {
  const store = catalog();
  const before = worker();
  const after = worker({ pinned: false, retention_state: "normal" });
  const cleanup = deferred<Response>();
  const request = vi.fn(async (url: RequestInfo | URL, _init?: RequestInit) => {
    if (String(url).endsWith("/pin")) {
      return Response.json({ workspace_id: "page-test", runtime_id: "runtime-a", worker_id: "worker-a", pinned: false, retention_state: "normal" });
    }
    return shared.refresh.mock.calls.length === 0 ? Response.json(plan()) : cleanup.promise;
  });
  shared.refresh.mockImplementationOnce(async () => publish(store, [after]));
  vi.stubGlobal("fetch", request);
  render(WorkspaceAlerts);
  render(WorkersPage, { data: data() });
  publish(store, [before]);
  await fireEvent.click(await screen.findByRole("button", { name: "Unpin Catalog worker" }));
  await screen.findByText("Worker unpinned");
  cleanup.resolve(new Response(null, { status: 503 }));
  await screen.findByText("Cleanup plan refresh failed");
  expect(screen.getByText("Worker unpinned")).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Delete Catalog worker" })).toBeNull();
  expect(request.mock.calls.map(([url]) => String(url).split("/").pop())).toEqual(["cleanup-plan", "pin", "cleanup-plan"]);
});

test("pin response does not overwrite authoritative catalog retention", async () => {
  const store = catalog();
  const pending = deferred<Response>();
  vi.stubGlobal(
    "fetch",
    vi.fn((input: RequestInfo | URL) =>
      String(input).endsWith("/pin")
        ? pending.promise
        : Promise.resolve(Response.json(plan()))
    ),
  );
  render(WorkersPage, { data: data() });
  publish(store, [worker()]);
  await fireEvent.click(
    await screen.findByRole("button", { name: "Unpin Catalog worker" }),
  );
  publish(store, [worker({ retention_state: "newer catalog", pinned: true })]);
  pending.resolve(
    Response.json({
      workspace_id: "page-test",
      runtime_id: "runtime-a",
      worker_id: "worker-a",
      pinned: false,
      retention_state: "old response",
    }),
  );
  await waitFor(() => expect(shared.refresh).toHaveBeenCalledWith("page-test"));
  expect(screen.getByText("newer catalog")).toBeTruthy();
  expect(screen.queryByText("old response")).toBeNull();
});

test.each([
  ["switch", "observed"], ["dispose", "observed"],
  ["switch", "unavailable"], ["dispose", "unavailable"],
] as const)(
  "late Delete response is ignored after %s (%s)",
  async (mode, availability) => {
    const store = catalog();
    catalog("next-workspace");
    const pending = deferred<Response>();
    const cleanupPlan = plan();
    cleanupPlan.workers[0].removal_operation_id = availability === "unavailable" ? "saved-removal" : null;
    const request = vi.fn((input: RequestInfo | URL) =>
      String(input).endsWith("/cleanup-executions")
        ? pending.promise
        : Promise.resolve(Response.json(cleanupPlan))
    );
    vi.stubGlobal("fetch", request);
    const view = render(WorkersPage, {
      data: data(),
    });
    publish(store, [worker({ pinned: false, availability })]);
    await fireEvent.click(
      await screen.findByRole("button", { name: `${availability === "unavailable" ? "Retry deletion" : "Delete"} Catalog worker` }),
    );
    await fireEvent.click(screen.getByRole("button", { name: "Delete Worker" }));
    const execution = request.mock.calls.find(([url]) =>
      String(url).endsWith("/cleanup-executions")
    );
    expect(String(execution?.[0])).toContain("/api/w/page-test/");
    if (mode === "switch") {
      await view.rerender({
        data: data("next-workspace", worker({ display_name: "Next worker" })),
      });
    } else view.unmount();
    const countBeforeCompletion = request.mock.calls.length;
    let alerts: unknown[] = [];
    const unsubscribe = workspaceAlerts.subscribe((value) => {
      alerts = value;
    });
    pending.resolve(
      Response.json({ message: "old deletion failure" }, { status: 409 }),
    );
    await pending.promise;
    await new Promise((done) => setTimeout(done, 0));
    expect(shared.refresh).not.toHaveBeenCalled();
    expect(request).toHaveBeenCalledTimes(countBeforeCompletion);
    expect(alerts).toEqual([]);
    if (mode === "switch") {
      expect(screen.getByRole("button", { name: "Unpin Next worker" }))
        .toBeTruthy();
    }
    unsubscribe();
  },
);

function restoreResponse(
  state:
    | "accepted"
    | "rejected"
    | "rolled_back"
    | "superseded"
    | "reconciliation_required",
  extra = {},
) {
  return Response.json({
    workspace_id: "page-test",
    runtime_id: "runtime-a",
    worker_id: "worker-a",
    result: { state, diagnostics: [], ...extra },
  });
}

test.each(["not_started", "stopped", "active", "awaiting_restore", "creating", "restoring", "stopping", "recovery_required", undefined] as const)(
  "Restore and Delete eligibility use canonical lifecycle instead of last stopped status (%s)",
  async (lifecycle) => {
    const store = catalog();
    vi.stubGlobal("fetch", vi.fn(async () => Response.json(plan())));
    const item = worker({ state: "stopped", lifecycle, pinned: false });
    render(WorkersPage, { data: data("page-test", item) });
    publish(store, [item]);
    const disabled = lifecycle !== "not_started" && lifecycle !== "stopped";
    expect((screen.getByRole("button", { name: "Restore Catalog worker" }) as HTMLButtonElement).disabled).toBe(disabled);
    await waitFor(() => {
      expect((screen.getByRole("button", { name: "Delete Catalog worker" }) as HTMLButtonElement).disabled).toBe(disabled);
    });
  },
);

test("unavailable observation cannot authorize actions from a retained settled lifecycle", async () => {
  const store = catalog();
  vi.stubGlobal("fetch", vi.fn(async () => Response.json(plan())));
  const item = worker({
    availability: "unavailable",
    pinned: false,
    removal: { operation_id: "catalog-receipt-only", state: "held", phase: "awaiting_effects_end", cause: "storage_unavailable" },
  });
  render(WorkersPage, { data: data("page-test", item) });
  publish(store, [item]);
  expect((screen.getByRole("button", { name: "Restore Catalog worker" }) as HTMLButtonElement).disabled).toBe(true);
  await waitFor(() => {
    expect((screen.getByRole("button", { name: "Delete Catalog worker" }) as HTMLButtonElement).disabled).toBe(true);
  });
});

test.each([
  { scenario: "canonical saved operation", candidate: {}, item: {}, enabled: true },
  { scenario: "blocked operation", candidate: { blocking_reason: "Writer still active" }, item: {}, enabled: false },
  { scenario: "pinned candidate", candidate: { pinned: true }, item: {}, enabled: false },
  { scenario: "pinned catalog Worker", candidate: {}, item: { pinned: true }, enabled: false },
  { scenario: "running linked Worker", candidate: { running_linked: true }, item: {}, enabled: false },
  { scenario: "different runtime", candidate: { runtime_id: "runtime-other" }, item: {}, enabled: false },
  { scenario: "different Worker", candidate: { runtime_worker_id: "worker-other" }, item: {}, enabled: false },
  { scenario: "different action", candidate: { action: "workdir_record_delete" }, item: {}, enabled: false },
  { scenario: "observed active Worker", candidate: {}, item: { availability: "observed", lifecycle: "active" }, enabled: false },
] as const)(
  "deletion recovery eligibility: $scenario",
  async ({ candidate, item: overrides, enabled }) => {
    const store = catalog();
    const cleanupPlan = plan();
    Object.assign(cleanupPlan.workers[0], {
      removal_operation_id: "canonical-saved-operation",
      ...candidate,
    });
    const request = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) => Response.json(cleanupPlan));
    vi.stubGlobal("fetch", request);
    const item = worker({ availability: "unavailable", pinned: false, ...overrides });
    if (item.availability === "unavailable") expect(canDeleteSidebarWorker(item)).toBe(false);
    render(WorkersPage, { data: data("page-test", item) });
    publish(store, [item]);
    await waitFor(() => expect(request).toHaveBeenCalledTimes(1));
    const label = item.availability === "unavailable" ? "Retry deletion Catalog worker" : "Delete Catalog worker";
    if ("runtime_id" in candidate || "runtime_worker_id" in candidate) {
      await waitFor(() => expect(screen.queryByRole("button", { name: label })).toBeNull());
    } else {
      const action = await screen.findByRole("button", { name: label });
      expect((action as HTMLButtonElement).disabled).toBe(!enabled);
      if (!enabled) await fireEvent.click(action);
    }
    expect(request.mock.calls.every(([url]) => String(url).endsWith("/cleanup-plan"))).toBe(true);
  },
);

test.each([
  { availability: "unavailable", force: false },
  { availability: "unavailable", force: true },
  { availability: "observed", force: false },
  { availability: "observed", force: true },
] as const)(
  "$availability deletion submits only the installed cleanup digest and target (force=$force), then refreshes observations",
  async ({ availability, force }) => {
    const store = catalog();
    const cleanupPlan = plan("saved-removal");
    cleanupPlan.workers[0].removal_operation_id = availability === "unavailable" ? "canonical-saved-operation" : null;
    const removal = {
      operation_id: "canonical-saved-operation",
      state: "held",
      phase: "awaiting_effects_end",
      cause: "storage_unavailable",
    } as const;
    const request = vi.fn(async (input: RequestInfo | URL, _init?: RequestInit) =>
      String(input).endsWith("/cleanup-executions")
        ? Response.json({
          workspace_id: "page-test",
          runtime_id: "runtime-a",
          executed_at: "2026-12-09T00:00:01Z",
          results: [{ target_id: cleanupPlan.workers[0].target_id, action: "worker_delete", status: removal.state, message: "", removal }],
          plan_after: cleanupPlan,
          diagnostics: [],
        })
        : Response.json(cleanupPlan)
    );
    vi.stubGlobal("fetch", request);
    const item = worker({ availability, pinned: false });
    shared.refresh.mockImplementationOnce(async () => publish(store, [item]));
    render(WorkersPage, { data: data("page-test", item) });
    publish(store, [item]);
    const name = `${availability === "unavailable" ? "Retry deletion" : "Delete"} Catalog worker`;
    const action = await screen.findByRole("button", { name });
    expect((action as HTMLButtonElement).disabled).toBe(false);
    await fireEvent.click(action);
    expect(request.mock.calls.filter(([url]) => String(url).endsWith("/cleanup-executions"))).toHaveLength(0);
    const choice = screen.getByRole("checkbox", { name: "Force delete and discard unrecorded Session history" }) as HTMLInputElement;
    expect(choice.checked).toBe(false);
    if (force) await fireEvent.click(choice);
    await fireEvent.click(screen.getByRole("button", { name: force ? "Force delete Worker" : "Delete Worker" }));
    await waitFor(() => expect(shared.refresh).toHaveBeenCalledWith("page-test"));
    await screen.findByRole("button", { name });
    const operations = request.mock.calls.filter(([url]) => String(url).endsWith("/cleanup-executions"));
    expect(operations).toHaveLength(1);
    expect(operations[0][0]).toBe("/api/w/page-test/runtimes/runtime-a/cleanup-executions");
    expect(operations[0][1]?.method).toBe("POST");
    expect(JSON.parse(String(operations[0][1]?.body))).toEqual({
      expected_plan_digest: cleanupPlan.digest,
      worker_target_ids: [cleanupPlan.workers[0].target_id],
      workdir_target_ids: [],
      confirm_dirty_discard_target_ids: [],
      ...(force ? { confirm_unrecorded_discard_target_ids: [cleanupPlan.workers[0].target_id] } : {}),
    });
    expect(request.mock.calls.filter(([url]) => String(url).endsWith("/cleanup-plan"))).toHaveLength(2);
    // acceptedの復旧receiptは削除完了ではなく、catalog行を保持する。
    expect(screen.getByText("Catalog worker")).toBeTruthy();
  },
);

test.each(["cancel", "escape", "refresh", "target", "workspace"] as const)(
  "Workers page resets discard confirmation after %s and never carries it to a new candidate",
  async (dismissal) => {
    const store = catalog();
    const nextStore = catalog("next-workspace");
    let cleanupPlan = plan("initial");
    const request = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) => Response.json(cleanupPlan));
    vi.stubGlobal("fetch", request);
    const item = worker({ pinned: false });
    const view = render(WorkersPage, { data: data("page-test", item) });
    publish(store, [item]);
    await fireEvent.click(await screen.findByRole("button", { name: "Delete Catalog worker" }));
    await fireEvent.click(screen.getByRole("checkbox", { name: "Force delete and discard unrecorded Session history" }));
    if (dismissal === "cancel") await fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    if (dismissal === "escape") await fireEvent(screen.getByRole("dialog"), new Event("cancel", { cancelable: true }));
    if (dismissal === "refresh") {
      store.update((previous) => ({ ...previous, catalogRefreshing: true }));
      await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
      cleanupPlan = plan("fresh");
      publish(store, [item]);
    }
    if (dismissal === "target") {
      cleanupPlan = plan("other-worker");
      cleanupPlan.workers[0].runtime_worker_id = "worker-b";
      cleanupPlan.workers[0].worker_id = "W-2";
      publish(store, [worker({ pinned: false, worker_id: "worker-b", resource_key: "W-2" })]);
    }
    if (dismissal === "workspace") {
      cleanupPlan = { ...plan("new-workspace"), workspace_id: "next-workspace" };
      await view.rerender({ data: data("next-workspace", item) });
      publish(nextStore, [item]);
    }
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    await fireEvent.click(await screen.findByRole("button", { name: "Delete Catalog worker" }));
    expect((screen.getByRole("checkbox", { name: "Force delete and discard unrecorded Session history" }) as HTMLInputElement).checked).toBe(false);
    expect(screen.getByRole("button", { name: "Delete Worker" })).toBeTruthy();
    expect(request.mock.calls.every(([url]) => String(url).endsWith("/cleanup-plan"))).toBe(true);
  },
);

test("Workers page force confirmation cannot duplicate a pending submission or retry an error", async () => {
  const store = catalog();
  const pending = deferred<Response>();
  const request = vi.fn((input: RequestInfo | URL, _init?: RequestInit) =>
    String(input).endsWith("/cleanup-executions") ? pending.promise : Promise.resolve(Response.json(plan("fresh")))
  );
  vi.stubGlobal("fetch", request);
  render(WorkersPage, { data: data() });
  publish(store, [worker({ pinned: false })]);
  await fireEvent.click(await screen.findByRole("button", { name: "Delete Catalog worker" }));
  await fireEvent.click(screen.getByRole("checkbox", { name: "Force delete and discard unrecorded Session history" }));
  const submit = screen.getByRole("button", { name: "Force delete Worker" });
  await fireEvent.click(submit);
  await fireEvent.click(submit);
  expect(request.mock.calls.filter(([url]) => String(url).endsWith("/cleanup-executions"))).toHaveLength(1);
  pending.resolve(Response.json({ message: "Deletion refused" }, { status: 409 }));
  await waitFor(() => expect(screen.getByRole("button", { name: "Pin Catalog worker" }).hasAttribute("disabled")).toBe(false));
  expect(request.mock.calls.filter(([url]) => String(url).endsWith("/cleanup-executions"))).toHaveLength(1);
  expect(shared.refresh).not.toHaveBeenCalled();
  publish(store, [worker({ pinned: false })]);
  await fireEvent.click(await screen.findByRole("button", { name: "Delete Catalog worker" }));
  expect((screen.getByRole("checkbox", { name: "Force delete and discard unrecorded Session history" }) as HTMLInputElement).checked).toBe(false);
});

test.each(
  [
    "accepted",
    "rejected",
    "rolled_back",
    "superseded",
    "reconciliation_required",
  ] as const,
)(
  "Restore classifies %s through the shared helper, without treating HTTP 200 as success",
  async (state) => {
    catalog();
    let alerts: { title?: string; level: string }[] = [];
    const unsubscribe = workspaceAlerts.subscribe((value) => {
      alerts = value;
    });
    const request = vi.fn(
      async (input: RequestInfo | URL, _init?: RequestInit) =>
        String(input).endsWith("/restore")
          ? restoreResponse(state)
          : Response.json(plan()),
    );
    vi.stubGlobal("fetch", request);
    render(WorkersPage, { data: data() });
    await fireEvent.click(
      screen.getByRole("button", { name: "Restore Catalog worker" }),
    );
    await waitFor(() =>
      expect(shared.refresh).toHaveBeenCalledWith("page-test")
    );
    expect(alerts.at(-1)?.level).toBe(
      state === "accepted"
        ? "info"
        : state === "reconciliation_required"
        ? "warning"
        : "error",
    );
    expect(alerts.some((alert) => alert.title === "Worker restored")).toBe(
      state === "accepted",
    );
    expect(
      Boolean(
        screen.queryByRole("button", { name: "Retry Restore Catalog worker" }),
      ),
    ).toBe(state === "reconciliation_required");
    expect(
      request.mock.calls.filter(([url]) => String(url).endsWith("/restore")),
    ).toHaveLength(1);
    expect(
      request.mock.calls
        .filter(([, init]) => init?.method && init.method !== "GET")
        .map(([url]) => String(url)),
    ).toEqual([
      "/api/w/page-test/runtimes/runtime-a/workers/worker-a/restore",
    ]);
    // The response is never projected into the catalog by the action.
    expect(screen.getByRole("cell", { name: "stopped" })).toBeTruthy();
    unsubscribe();
  },
);

test.each(["transport", "reconciliation"] as const)(
  "explicit %s retry reuses the exact guarded request despite newer observations",
  async (failure) => {
    const store = catalog();
    let attempts = 0;
    const request = vi.fn(
      async (input: RequestInfo | URL, _init?: RequestInit) => {
        if (!String(input).endsWith("/restore")) return Response.json(plan());
        if (++attempts === 1) {
          if (failure === "transport") throw new TypeError("connection lost");
          return restoreResponse("reconciliation_required");
        }
        return restoreResponse("accepted");
      },
    );
    vi.stubGlobal("fetch", request);
    render(WorkersPage, { data: data() });
    await fireEvent.click(
      screen.getByRole("button", { name: "Restore Catalog worker" }),
    );
    const retry = await screen.findByRole("button", {
      name: "Retry Restore Catalog worker",
    });
    publish(store, [
      worker({
        pinned: true,
        ...{ restore_observation_token: "observation-2" },
      }),
    ]);
    await waitFor(() =>
      expect((retry as HTMLButtonElement).disabled).toBe(false)
    );
    expect(attempts).toBe(1);
    expect(
      (screen.getByRole("button", {
        name: "Restore Catalog worker",
      }) as HTMLButtonElement).disabled,
    ).toBe(true);
    await fireEvent.click(retry);
    await waitFor(() => expect(attempts).toBe(2));
    const operations = request.mock.calls.filter(([url]) =>
      String(url).endsWith("/restore")
    );
    expect(operations[1][1]?.body).toBe(operations[0][1]?.body);
    expect(JSON.parse(String(operations[0][1]?.body))).toEqual({
      expected_observation_token: "observation-1",
      request_id: expect.any(String),
    });
  },
);

test.each(["switch", "dispose"] as const)(
  "late restore result is ignored after %s",
  async (mode) => {
    catalog();
    catalog("next-workspace");
    const pending = deferred<Response>();
    const request = vi.fn((_input: RequestInfo | URL) => pending.promise);
    vi.stubGlobal("fetch", request);
    let alerts: unknown[] = [];
    const unsubscribe = workspaceAlerts.subscribe((value) => {
      alerts = value;
    });
    const view = render(WorkersPage, {
      data: data(),
    });
    await fireEvent.click(
      screen.getByRole("button", { name: "Restore Catalog worker" }),
    );
    expect(
      (screen.getByRole("button", {
        name: "Unpin Catalog worker",
      }) as HTMLButtonElement).disabled,
    ).toBe(true);
    if (mode === "switch") {
      await view.rerender({
        data: data("next-workspace", worker({ display_name: "Next worker" })),
      });
    } else view.unmount();
    pending.resolve(restoreResponse("accepted"));
    await pending.promise;
    await new Promise((done) => setTimeout(done, 0));
    expect(shared.refresh).not.toHaveBeenCalled();
    expect(request).toHaveBeenCalledTimes(1);
    expect(alerts).toEqual([]);
    unsubscribe();
  },
);

test.each([
  removalLookupProblem(),
  removalConflictProblem("metadata_commit"),
  removalStoreProblem(),
])("Delete preserves $yoi_failure.reason without deleting the row or resending", async (problem) => {
  const store = catalog();
  const cleanupPlan = plan();
  cleanupPlan.workers[0].runtime_worker_id = removalWorkerId;
  const request = vi.fn(async (input: RequestInfo | URL) =>
    String(input).endsWith("/cleanup-executions")
      ? Response.json(problem, {
        status: problem.status,
        headers: { "content-type": "application/problem+json; charset=utf-8" },
      })
      : Response.json(cleanupPlan)
  );
  vi.stubGlobal("fetch", request);
  const item = worker({ pinned: false, worker_id: removalWorkerId });
  render(WorkersPage, { data: data("page-test", item) });
  publish(store, [item]);
  let alerts: unknown[] = [];
  const unsubscribe = workspaceAlerts.subscribe((value) => { alerts = value; });
  try {
    await fireEvent.click(await screen.findByRole("button", { name: "Delete Catalog worker" }));
    await fireEvent.click(screen.getByRole("button", { name: "Delete Worker" }));
    await waitFor(() => expect(alerts).toEqual([expect.objectContaining({
      level: "error",
      title: "W-1: deletion unconfirmed",
      message: problem.detail,
    })]));
    expect(request.mock.calls.filter(([url]) => String(url).endsWith("/cleanup-executions"))).toHaveLength(1);
    expect(screen.getByText("Catalog worker")).toBeTruthy();
    expect(shared.refresh).not.toHaveBeenCalled();
  } finally {
    unsubscribe();
  }
});

test.each(["deleted", "lost", "rejected", "not_started", "unknown"])(
  "Delete without storage preserves the %s outcome independently of observation failures",
  async (status) => {
    const denied = new Proxy({}, { get() { throw new Error("Storage denied"); } });
    vi.stubGlobal("sessionStorage", denied);
    vi.stubGlobal("localStorage", denied);
    const store = catalog();
    const item = worker({ pinned: false });
    const cleanupPlan = plan();
    const request = vi.fn(async (url: RequestInfo | URL, _init?: RequestInit) => {
      if (String(url).endsWith("/cleanup-plan")) return Response.json(cleanupPlan);
      if (status === "lost") throw new Error("private-canary");
      return Response.json({
        workspace_id: "page-test", runtime_id: "runtime-a", executed_at: cleanupPlan.generated_at,
        results: [{ target_id: cleanupPlan.workers[0].target_id, action: "worker_delete", status, message: "Target explanation" }],
        diagnostics: [{ code: "workspace_cleanup_plan_unavailable", severity: "warning", message: "private-canary" }],
      });
    });
    vi.stubGlobal("fetch", request);
    if (status === "deleted") shared.refresh.mockRejectedValueOnce(new Error("private-canary"));
    render(WorkersPage, { data: data("page-test", item) });
    publish(store, [item]);
    let alerts: unknown[] = [];
    const unsubscribe = workspaceAlerts.subscribe((value) => { alerts = value; });
    try {
      await fireEvent.click(await screen.findByRole("button", { name: "Delete Catalog worker" }));
      await fireEvent.click(screen.getByRole("button", { name: "Delete Worker" }));
      const expected = status === "deleted"
        ? expect.objectContaining({ title: "Worker deleted", level: "info", message: expect.stringContaining("W-1") })
        : expect.objectContaining({
          title: status === "rejected" ? "Worker deletion rejected"
            : status === "not_started" ? "Worker deletion not started" : "Worker deletion unconfirmed",
          message: expect.stringContaining(status === "lost" ? "No deletion response" : "Target explanation"),
        });
      await waitFor(() => expect(alerts).toEqual([
        expected,
        ...(status === "lost" ? [] : [expect.objectContaining({ level: "warning", title: "Cleanup plan incomplete" })]),
        ...(status === "deleted" ? [expect.objectContaining({ level: "warning", title: "Worker list refresh failed" })] : []),
      ]));
      expect(JSON.stringify(alerts)).not.toContain("private-canary");
      expect(request.mock.calls.map(([url]) => String(url).split("/").pop())).toEqual(["cleanup-plan", "cleanup-executions"]);
      expect(request.mock.calls[1][1]?.method).toBe("POST");
    } finally {
      unsubscribe();
    }
  },
);

test.each([
  ["stale deletion", "before"], ["stale deletion", "after"],
  ["lost deletion", "after"], ["lost pin", "after"], ["successful deletion", "after"],
] as const)("%s fences plan observations arriving %s its response", async (scenario, arrival) => {
  const store = catalog();
  const item = worker({ pinned: false, retention_state: "normal" });
  const old = plan();
  const fresh = plan("fresh");
  const response = deferred<Response | null>();
  const stale = deferred<Response>();
  let reads = 0;
  const request = vi.fn(async (url: RequestInfo | URL, _init?: RequestInit) => {
    if (String(url).endsWith("/cleanup-plan")) {
      if (++reads === 1) return Response.json(old);
      if (reads === 2) return stale.promise;
      return Response.json(fresh);
    }
    const received = await response.promise;
    if (received === null) throw new Error("synthetic transport failure");
    return received;
  });
  vi.stubGlobal("fetch", request);
  render(WorkspaceAlerts);
  render(WorkersPage, { data: data("page-test", item) });
  publish(store, [item]);
  await screen.findByRole("button", { name: "Delete Catalog worker" });
  await fireEvent.click(screen.getByRole("button", { name: scenario === "lost pin" ? "Pin Catalog worker" : "Delete Catalog worker" }));
  if (scenario !== "lost pin") await fireEvent.click(screen.getByRole("button", { name: "Delete Worker" }));
  publish(store, [item]); // A normal subscription refresh arrives while the command is outstanding.
  await waitFor(() => expect(reads).toBe(2));
  if (arrival === "before") {
    stale.resolve(Response.json(old));
    const busyDelete = await screen.findByRole<HTMLButtonElement>("button", { name: "Delete Catalog worker" });
    expect(busyDelete.disabled).toBe(true);
  }
  if (scenario === "successful deletion") {
    shared.refresh.mockImplementationOnce(async () => publish(store, [item]));
    response.resolve(Response.json({
      workspace_id: "page-test", runtime_id: "runtime-a", executed_at: old.generated_at,
      results: [{ target_id: old.workers[0].target_id, action: "worker_delete", status: "deleted", message: "" }],
      plan_after: old, diagnostics: [],
    }));
    await screen.findByText("Worker deleted");
    const action = await screen.findByRole<HTMLButtonElement>("button", { name: "Delete Catalog worker" });
    await waitFor(() => expect(action.disabled).toBe(false));
    expect(reads).toBe(3);
  } else {
    response.resolve(scenario === "stale deletion" ? Response.json(cleanupConflict(), { status: 409 }) : null);
    const title = scenario === "stale deletion" ? "Worker deletion rejected"
      : scenario === "lost deletion" ? "Worker deletion unconfirmed" : "Worker pin change unconfirmed";
    await screen.findByText(title);
    if (arrival === "after") stale.resolve(Response.json(old));
    await new Promise((done) => setTimeout(done, 0));
    expect(screen.queryByRole("button", { name: "Delete Catalog worker" })).toBeNull();
    expect(shared.refresh).not.toHaveBeenCalled();
    expect(reads).toBe(2);
    publish(store, [item]); // An independently triggered new observation restores current eligibility.
    await screen.findByRole("button", { name: "Delete Catalog worker" });
    expect(reads).toBe(3);
  }
  stale.resolve(Response.json(old));
  expect(request.mock.calls.filter(([, init]) => init?.method === (scenario === "lost pin" ? "PUT" : "POST"))).toHaveLength(1);
});

test("Delete remains confirmed when only the subsequent cleanup-plan GET fails", async () => {
  const store = catalog();
  const item = worker({ pinned: false });
  const cleanupPlan = plan();
  const request = vi.fn()
    .mockResolvedValueOnce(Response.json(cleanupPlan))
    .mockResolvedValueOnce(Response.json({
      workspace_id: "page-test", runtime_id: "runtime-a", executed_at: cleanupPlan.generated_at,
      results: [{ target_id: cleanupPlan.workers[0].target_id, action: "worker_delete", status: "deleted", message: "" }],
      plan_after: cleanupPlan, diagnostics: [],
    }))
    .mockResolvedValueOnce(new Response(null, { status: 503 }));
  shared.refresh.mockImplementationOnce(async () => publish(store, [item]));
  vi.stubGlobal("fetch", request);
  render(WorkersPage, { data: data("page-test", item) });
  publish(store, [item]);
  let alerts: unknown[] = [];
  const unsubscribe = workspaceAlerts.subscribe((value) => { alerts = value; });
  try {
    await fireEvent.click(await screen.findByRole("button", { name: "Delete Catalog worker" }));
    await fireEvent.click(screen.getByRole("button", { name: "Delete Worker" }));
    await waitFor(() => expect(alerts).toEqual([
      expect.objectContaining({ title: "Worker deleted" }),
      expect.objectContaining({ level: "warning", title: "Cleanup plan refresh failed" }),
    ]));
    expect(request.mock.calls.map(([url]) => String(url).split("/").pop())).toEqual([
      "cleanup-plan", "cleanup-executions", "cleanup-plan",
    ]);
  } finally {
    unsubscribe();
  }
});

test.each(deletionCases)("Workers Delete: $scenario preserves the operation outcome without retry", async (example) => {
  const store = catalog();
  const item = worker({ pinned: false });
  const cleanupPlan = plan();
  const request = vi.fn(async (url: RequestInfo | URL, _init?: RequestInit) => {
    if (String(url).endsWith("/cleanup-plan")) return Response.json(cleanupPlan);
    if (String(url).endsWith("/cleanup-executions")) return deletionResponse(example.scenario, cleanupPlan);
    return Response.json({ workspace_id: cleanupPlan.workspace_id, items: [], limit: 10, source: "test" });
  });
  vi.stubGlobal("fetch", request);
  render(WorkersPage, { data: data("page-test", item) });
  publish(store, [item]);
  let alerts: unknown[] = [];
  const unsubscribe = workspaceAlerts.subscribe((value) => { alerts = value; });
  try {
    await fireEvent.click(await screen.findByRole("button", { name: "Delete Catalog worker" }));
    await fireEvent.click(screen.getByRole("button", { name: "Delete Worker" }));
    await waitFor(() => expect(alerts).toEqual([
      expect.objectContaining({ title: example.title, message: expect.stringContaining(example.message) }),
      ...("warning" in example ? [expect.objectContaining({
        level: "warning", title: "Cleanup plan incomplete", message: expect.stringContaining(example.warning),
      })] : []),
    ]));
    expect(JSON.stringify(alerts)).not.toContain("private-canary");
    expect(request.mock.calls.filter(([, init]) => init?.method === "POST")).toHaveLength(1);
    if (!("warning" in example)) expect(request).toHaveBeenCalledTimes(2);
  } finally {
    unsubscribe();
  }
});
