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
import type {
  RuntimeCleanupPlanResponse,
  Worker,
} from "#lib/workspace/sidebar/types.ts";
import type { WorkspaceWorkersState } from "#lib/workspace/sidebar/worker-subscription.ts";
import {
  clearWorkspaceAlerts,
  workspaceAlerts,
} from "#lib/workspace/alerts/store.ts";
import { canDeleteSidebarWorker } from "#lib/workspace/sidebar/worker-actions.ts";
import {
  removalConflictProblem,
  removalLookupProblem,
  removalStoreProblem,
  removalWorkerId,
} from "#lib/workspace/failure/runtime-control.test-fixtures.ts";
import WorkersPage from "./PageContent.svelte";

const shared = vi.hoisted(() => ({
  stores: new Map(),
  refresh: vi.fn(async (_workspaceId: string) => {}),
}));
vi.mock("#lib/workspace/sidebar/worker-subscription.ts", () => ({
  workspaceWorkersStore: (id: string) => shared.stores.get(id),
  refreshWorkspaceWorkers: shared.refresh,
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
const auth = vi.hoisted(() => ({ generation: 1, account: "account-a" }));
vi.mock("#lib/workspace/auth/session-state.ts", () => ({
  browserSession: {
    get verifiedGeneration() { return auth.generation; },
    get snapshot() {
      return { kind: "ready", value: { session: { kind: "authenticated" }, actor: { account_id: auth.account } } };
    },
    subscribe(listener: (snapshot: unknown) => void) {
      listener(this.snapshot);
      return () => {};
    },
  },
}));

afterEach(() => {
  auth.generation++;
  auth.account = "account-a";
  sessionStorage.clear();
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

test.each(["unavailable", "observed"] as const)(
  "%s deletion submits only the installed cleanup digest and target, then refreshes observations",
  async (availability) => {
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
          batch_id: JSON.parse(String(_init?.body)).batch_id,
          executed_at: "2026-12-09T00:00:01Z",
          results: [{ target_id: cleanupPlan.workers[0].target_id, action: "worker_delete", status: "accepted", message: "", removal }],
          plan_after: cleanupPlan,
          diagnostics: [],
        })
        : Response.json(cleanupPlan)
    );
    vi.stubGlobal("fetch", request);
    const item = worker({ availability, pinned: false });
    render(WorkersPage, { data: data("page-test", item) });
    publish(store, [item]);
    const name = `${availability === "unavailable" ? "Retry deletion" : "Delete"} Catalog worker`;
    const action = await screen.findByRole("button", { name });
    expect((action as HTMLButtonElement).disabled).toBe(false);
    await fireEvent.click(action);
    await waitFor(() => expect(shared.refresh).toHaveBeenCalledWith("page-test"));
    await screen.findByRole("button", { name });
    const operations = request.mock.calls.filter(([url]) => String(url).endsWith("/cleanup-executions"));
    expect(operations).toHaveLength(1);
    expect(operations[0][0]).toBe("/api/w/page-test/runtimes/runtime-a/cleanup-executions");
    expect(operations[0][1]?.method).toBe("POST");
    expect(JSON.parse(String(operations[0][1]?.body))).toEqual({
      batch_id: expect.stringMatching(/^[0-9a-f-]{36}$/),
      expected_plan_digest: cleanupPlan.digest,
      worker_target_ids: [cleanupPlan.workers[0].target_id],
      workdir_target_ids: [],
      confirm_dirty_discard_target_ids: [],
    });
    expect(request.mock.calls.filter(([url]) => String(url).endsWith("/cleanup-plan"))).toHaveLength(2);
    // acceptedの復旧receiptは削除完了ではなく、catalog行を保持する。
    expect(screen.getByText("Catalog worker")).toBeTruthy();
  },
);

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

function execution(body: string, status: string, extra = {}) {
  const original = JSON.parse(body);
  return Response.json({
    batch_id: original.batch_id,
    workspace_id: "page-test",
    runtime_id: "runtime-a",
    executed_at: "2026-12-09T00:00:01Z",
    results: [{ target_id: original.worker_target_ids[0], operation_id: "op-1", status, message: "owner explanation" }],
    diagnostics: [],
    plan_after_error: "plan_unavailable",
    ...extra,
  });
}

test("lost deletion response: reload with no row, check only the original request, never overwrite deletion", async () => {
  const store = catalog();
  const endpoint = "/api/w/page-test/runtimes/runtime-a/cleanup-executions";
  const posts: { url: string; body: string }[] = [];
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    if (init?.method !== "POST") return Response.json(plan("before"));
    const body = String(init.body);
    posts.push({ url: String(input), body });
    if (posts.length === 1) throw new Error("private transport details");
    if (posts.length === 2) return execution(body, "deleted", { batch_error: "batch_interrupted" });
    if (posts.length === 3) return execution(body, "unknown");
    return Response.json({ message: "private response details" }, { status: 403 });
  }));
  const view = render(WorkersPage, { data: data() });
  publish(store, [worker({ pinned: false })]);
  await fireEvent.click(await screen.findByRole("button", { name: "Delete Catalog worker" }));
  await screen.findByText(/Deletion outcome unknown/);
  expect(screen.queryByText(/private/)).toBeNull();
  view.unmount();
  publish(store, []);
  auth.generation++;
  auth.account = "account-b";
  const other = render(WorkersPage, { data: data() });
  expect(screen.queryByText("Check deletion result")).toBeNull();
  other.unmount();
  auth.account = "account-a";
  auth.generation++;
  render(WorkersPage, { data: data() });
  await screen.findByText("No Workers are visible.");
  const check = await screen.findByRole("button", { name: "Check deletion result" });
  expect(posts).toHaveLength(1);
  expect(screen.getByText("digest-before")).toBeTruthy();
  await fireEvent.click(check);
  const status = await screen.findByRole("status");
  await waitFor(() => expect(status.textContent).toContain("Worker deleted"));
  expect(status.textContent).toContain("plan_unavailable");
  expect(status.textContent).toContain("batch_interrupted");
  expect(screen.getByText("op-1")).toBeTruthy();
  await fireEvent.click(check);
  await screen.findByText(/last confirmed result/);
  expect(status.textContent).toContain("Worker deleted");
  await fireEvent.click(check);
  await waitFor(() => expect(posts).toHaveLength(4));
  expect(status.textContent).toContain("Worker deleted");
  expect(status.textContent).not.toContain("private");
  const { body } = posts[0];
  expect(posts).toEqual([{ url: endpoint, body }, ...Array(3).fill({ url: `${endpoint}/lookup`, body })]);
  expect(shared.refresh).not.toHaveBeenCalled();
});

test.each([
  ["rejected", "Worker deletion rejected"],
  ["not_started", "Worker deletion not started"],
  ["unknown", "Outcome unknown"],
  ["deleted", "Worker deleted"],
])("%s survives post-plan and catalog observation failure", async (status, expected) => {
  const store = catalog();
  shared.refresh.mockRejectedValueOnce(new Error("private"));
  vi.stubGlobal("fetch", vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) =>
    init?.method === "POST" ? execution(String(init.body), status) : Response.json(plan())
  ));
  render(WorkersPage, { data: data() });
  publish(store, [worker({ pinned: false })]);
  await fireEvent.click(await screen.findByRole("button", { name: "Delete Catalog worker" }));
  await waitFor(() => expect(shared.refresh).toHaveBeenCalledOnce());
  const receipt = screen.getByRole("status").textContent;
  expect(receipt).toContain(expected);
  expect(receipt).toContain("owner explanation");
  expect(receipt).toContain("plan_unavailable");
  let alerts: unknown[] = [];
  workspaceAlerts.subscribe((value) => { alerts = value; })();
  expect(alerts).toContainEqual(expect.objectContaining({ level: "warning", message: expect.stringMatching(/refresh Workers/) }));
  expect(JSON.stringify(alerts)).not.toMatch(/private|Worker deletion failed/);
});

test.each([
  { batch_id: "other" }, { runtime_id: "other" }, { workspace_id: "other" },
  { results: [] },
  { results: [{ target_id: "other", status: "deleted", message: "private" }] },
  { results: [{ target_id: "target-plan-1", action: "workdir_record_delete", status: "deleted", message: "private" }] },
])("cleanup cannot attribute unrelated or missing results: %j", async (extra) => {
  const store = catalog();
  vi.stubGlobal("fetch", vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) =>
    init?.method === "POST" ? execution(String(init.body), "deleted", extra) : Response.json(plan())
  ));
  render(WorkersPage, { data: data() });
  publish(store, [worker({ pinned: false })]);
  await fireEvent.click(await screen.findByRole("button", { name: "Delete Catalog worker" }));
  const receipt = await screen.findByRole("status");
  await waitFor(() => expect(receipt.textContent).toMatch(/Deletion unconfirmed/));
  expect(receipt.textContent).not.toMatch(/private|Worker deleted/);
});

test("partial post-cleanup plan shows the safe observation failure on execution and fresh lookup", async () => {
  const store = catalog();
  const code = "workspace_cleanup_runtime_observation_unavailable";
  const partial = plan("after");
  partial.diagnostics = [{ severity: "warning", code, message: "private diagnostic" }];
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    if (init?.method !== "POST") return Response.json(plan());
    return execution(String(init.body), "deleted", {
      plan_after: String(input).endsWith("/lookup") ? undefined : partial,
      plan_after_error: code,
    });
  }));
  const view = render(WorkersPage, { data: data() });
  publish(store, [worker({ pinned: false })]);
  await fireEvent.click(await screen.findByRole("button", { name: "Delete Catalog worker" }));
  const checkNotice = async () => {
    const status = await screen.findByRole("status");
    await waitFor(() => expect(status.textContent).toContain("Worker deleted"));
    expect(status.textContent).toContain("Post-cleanup plan incomplete");
    expect(status.textContent).toContain(code);
    expect(status.textContent).not.toContain("private");
  };
  await checkNotice();
  view.unmount();
  auth.generation++;
  render(WorkersPage, { data: data() });
  await fireEvent.click(await screen.findByRole("button", { name: "Check deletion result" }));
  await checkNotice();
});

test("after response loss a reserved not_started row permits only lookup until terminal", async () => {
  const store = catalog();
  const posts: { url: string; body: string }[] = [];
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    if (init?.method !== "POST") return Response.json(plan());
    const body = String(init.body);
    posts.push({ url: String(input), body });
    if (posts.length === 1) throw new Error("transport interrupted");
    return execution(body, "not_started", {
      batch_error: posts.length === 2 ? "execution_incomplete" : "partial",
      plan_after_error: undefined,
      results: [{ target_id: "target-plan-1", status: "not_started", message: "" }],
    });
  }));
  const view = render(WorkersPage, { data: data() });
  publish(store, [worker({ pinned: false })]);
  const name = "Delete Catalog worker";
  await fireEvent.click(await screen.findByRole("button", { name }));
  await screen.findByText(/Deletion outcome unknown/);
  view.unmount();
  auth.generation++;
  render(WorkersPage, { data: data() });
  const check = await screen.findByRole("button", { name: "Check deletion result" });
  const remove = await screen.findByRole("button", { name }) as HTMLButtonElement;
  await fireEvent.click(check);
  await screen.findByText(/batch may still run/);
  expect(remove.disabled).toBe(true);
  await fireEvent.click(remove);
  await fireEvent.click(check);
  await waitFor(() => expect(remove.disabled).toBe(false));
  expect(screen.getByRole("status").textContent).toContain("Batch: partial");
  const { url, body } = posts[0];
  expect(posts).toEqual([{ url, body }, ...Array(2).fill({ url: `${url}/lookup`, body })]);
});

test("saved removal ID rejects a conflicting deleted lookup after reload, then accepts the matching result", async () => {
  const store = catalog();
  const before = plan();
  before.workers[0].removal_operation_id = "saved-operation";
  let operation = "other-operation";
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    if (init?.method !== "POST") return Response.json(before);
    if (!String(input).endsWith("/lookup")) throw new Error("transport interrupted");
    return execution(String(init.body), "deleted", {
      results: [{ target_id: "target-plan-1", status: "deleted", operation_id: operation, message: "" }],
    });
  }));
  const view = render(WorkersPage, { data: data() });
  publish(store, [worker({ pinned: false })]);
  await fireEvent.click(await screen.findByRole("button", { name: "Delete Catalog worker" }));
  await screen.findByText(/Deletion outcome unknown/);
  view.unmount();
  auth.generation++;
  render(WorkersPage, { data: data() });
  const check = await screen.findByRole("button", { name: "Check deletion result" });
  await fireEvent.click(check);
  await screen.findByText(/Could not verify/);
  expect(screen.getByRole("status").textContent).not.toContain("Worker deleted");
  expect(screen.queryByText("other-operation")).toBeNull();
  operation = "saved-operation";
  await fireEvent.click(check);
  await screen.findByText(/Worker deleted/);
});

const held = { operation_id: "op-1", state: "held", phase: "awaiting_effects_end", cause: "storage_unavailable" };
test.each([
  [{ removal: held }, { status: "deleted", operation_id: "op-2" }, "Removal held"],
  [{ operation_id: "op-1" }, { status: "accepted", removal: { ...held, operation_id: "op-2" } }, "Worker removal accepted"],
  [{}, { status: "accepted", operation_id: "op-2", removal: held }, "Worker removal accepted"],
] as const)("conflicting lookup preserves the earlier receipt: %j → %j", async (first, next, label) => {
  const store = catalog();
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    if (init?.method !== "POST") return Response.json(plan());
    const row = String(input).endsWith("/lookup") ? next : { status: "accepted", ...first };
    return execution(String(init.body), row.status, {
      results: [{ target_id: "target-plan-1", message: "", ...row }],
    });
  }));
  render(WorkersPage, { data: data() });
  publish(store, [worker({ pinned: false })]);
  await fireEvent.click(await screen.findByRole("button", { name: "Delete Catalog worker" }));
  const status = await screen.findByRole("status");
  await waitFor(() => expect(status.textContent).toContain(label));
  await fireEvent.click(screen.getByRole("button", { name: "Check deletion result" }));
  await screen.findByText(/Could not verify/);
  expect(status.textContent).toContain(label);
  expect(screen.queryByText("op-2")).toBeNull();
});
