// @vitest-environment happy-dom

import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import type {
  SubscriptionFrame,
  SubscriptionWorker,
} from "#lib/generated/protocol.ts";
import { deletionCases, deletionResponse } from "#lib/workspace/failure/runtime-control.test-fixtures.ts";
import WorkersNavSection from "./WorkersNavSection.svelte";
import { disposeWorkspaceWorkersStore } from "./worker-subscription";
import {
  clearWorkspaceAlerts,
  workspaceAlerts,
} from "#lib/workspace/alerts/store.ts";

const transport = vi.hoisted(() => ({
  listener: null as { onFrame(frame: SubscriptionFrame): void } | null,
  close: vi.fn(),
}));
vi.mock("#lib/workspace/multiplexer.ts", () => ({
  workspaceMultiplexer: () => ({
    subscribe: (
      _selector: unknown,
      listener: NonNullable<typeof transport.listener>,
    ) => {
      transport.listener = listener;
      return { close: transport.close };
    },
  }),
}));

afterEach(() => {
  cleanup();
  disposeWorkspaceWorkersStore("stop-test");
  disposeWorkspaceWorkersStore("next-test");
  clearWorkspaceAlerts();
  transport.listener = null;
  vi.unstubAllGlobals();
});

function snapshot(
  state: SubscriptionWorker["state"],
  availability: SubscriptionWorker["availability"],
  workspaceId = "stop-test",
  lifecycle: SubscriptionWorker["lifecycle"] = state === "stopped" ? "stopped" : "active",
  workerId = "worker-a",
): SubscriptionFrame {
  return {
    protocol_version: 2,
    frame: "response",
    message: {
      result: "subscribed",
      payload: {
        request_id: "request-1",
        subscription_id: "subscription-1",
        selector: { topic: "workspace_workers" },
        snapshot: {
          topic: "workers",
          data: {
            workers: [{
              worker_id: workerId,
              runtime_id: "runtime-a",
              resource_key: "W-1",
              availability,
              state,
              lifecycle,
              // An absent foreground snapshot must not prevent stopping an active catalog Worker.
              worker_state: null,
              has_running_internal_workers: false,
              display_name: "Test worker",
              workspace_id: workspaceId,
              workdir_attachments: [],
              ...{ restore_observation_token: "observation-1" },
            }],
          },
        },
      },
    },
  };
}

test.each(["idle", "running", "paused", "stopped"] as const)(
  "Stop uses observed canonical lifecycle without capabilities (%s)",
  async (state) => {
    const request = vi.fn(async (input: RequestInfo | URL) =>
      String(input).endsWith("/stop")
        ? Response.json({
          state: "accepted",
          runtime_id: "runtime-a",
          worker_id: "worker-a",
          diagnostics: [],
        })
        : new Response(null, { status: 404 })
    );
    vi.stubGlobal("fetch", request);
    render(WorkersNavSection, { workspaceId: "stop-test" });
    await waitFor(() => expect(transport.listener).not.toBeNull());
    transport.listener!.onFrame(snapshot(state, "observed"));
    await fireEvent.click(
      await screen.findByRole("button", { name: "Actions for Test worker" }),
    );
    const stop = screen.getByRole("menuitem", {
      name: "Stop",
    }) as HTMLButtonElement;
    expect(stop.disabled).toBe(state === "stopped");
    if (state === "stopped") return;
    await fireEvent.click(stop);
    await waitFor(() =>
      expect(request.mock.calls.some(([url]) => String(url).endsWith("/stop")))
        .toBe(true)
    );
    await fireEvent.click(
      screen.getByRole("button", { name: "Actions for Test worker" }),
    );
    await waitFor(() =>
      expect(
        (screen.getByRole("menuitem", { name: "Stop" }) as HTMLButtonElement)
          .disabled,
      ).toBe(false)
    );
    // A successful POST is not a lifecycle observation. Only a newer authoritative frame disables Stop.
    transport.listener!.onFrame(snapshot("stopped", "observed"));
    await waitFor(() =>
      expect(
        (screen.getByRole("menuitem", { name: "Stop" }) as HTMLButtonElement)
          .disabled,
      ).toBe(true)
    );
  },
);

test.each([
  ["not_started", true, false],
  ["stopped", true, false],
  ["active", false, true],
  ["awaiting_restore", false, false],
  ["creating", false, false],
  ["restoring", false, false],
  ["stopping", false, false],
  ["recovery_required", false, false],
  [null, false, false],
] as const)(
  "Worker menu uses canonical lifecycle rather than legacy stopped status (%s)",
  async (lifecycle, settled, active) => {
    vi.stubGlobal("fetch", vi.fn(async () => new Response(null, { status: 404 })));
    render(WorkersNavSection, { workspaceId: "stop-test" });
    await waitFor(() => expect(transport.listener).not.toBeNull());
    transport.listener!.onFrame(snapshot("stopped", "observed", "stop-test", lifecycle));
    await fireEvent.click(
      await screen.findByRole("button", { name: "Actions for Test worker" }),
    );
    const restore = screen.getByRole("menuitem", { name: "Restore" }) as HTMLButtonElement;
    const stop = screen.getByRole("menuitem", { name: "Stop" }) as HTMLButtonElement;
    const remove = screen.getByRole("menuitem", { name: "Delete" }) as HTMLButtonElement;
    expect(restore.disabled).toBe(!settled);
    expect(remove.disabled).toBe(!settled);
    expect(stop.disabled).toBe(!active);
    transport.listener!.onFrame(snapshot("stopped", "unavailable", "stop-test", lifecycle));
    await waitFor(() => {
      expect(restore.disabled).toBe(true);
      expect(stop.disabled).toBe(true);
      expect(remove.disabled).toBe(true);
    });
  },
);

test("Unavailable observation disables Stop even when catalog state is running", async () => {
  vi.stubGlobal(
    "fetch",
    vi.fn(async () => new Response(null, { status: 404 })),
  );
  render(WorkersNavSection, { workspaceId: "stop-test" });
  await waitFor(() => expect(transport.listener).not.toBeNull());
  transport.listener!.onFrame(snapshot("running", "unavailable"));
  await fireEvent.click(
    await screen.findByRole("button", { name: "Actions for Test worker" }),
  );
  expect(
    (screen.getByRole("menuitem", { name: "Stop" }) as HTMLButtonElement)
      .disabled,
  ).toBe(true);
});

test.each(["switch", "dispose"] as const)(
  "late Stop completion is ignored after workspace %s",
  async (mode) => {
    let resolve!: (response: Response) => void;
    const pending = new Promise<Response>((done) => {
      resolve = done;
    });
    const request = vi.fn((input: RequestInfo | URL) =>
      String(input).endsWith("/stop")
        ? pending
        : Promise.resolve(new Response(null, { status: 404 }))
    );
    vi.stubGlobal("fetch", request);
    const view = render(WorkersNavSection, { workspaceId: "stop-test" });
    await waitFor(() => expect(transport.listener).not.toBeNull());
    transport.listener!.onFrame(snapshot("running", "observed"));
    await fireEvent.click(
      await screen.findByRole("button", { name: "Actions for Test worker" }),
    );
    await fireEvent.click(screen.getByRole("menuitem", { name: "Stop" }));
    const operation = request.mock.calls.find(([url]) =>
      String(url).endsWith("/stop")
    );
    expect(String(operation?.[0])).toContain("/api/w/stop-test/");
    if (mode === "switch") {
      await view.rerender({ workspaceId: "next-test" });
      transport.listener!.onFrame(snapshot("idle", "observed", "next-test"));
      await fireEvent.click(
        await screen.findByRole("button", { name: "Actions for Test worker" }),
      );
    } else view.unmount();
    clearWorkspaceAlerts();
    let alerts: unknown[] = [];
    const unsubscribe = workspaceAlerts.subscribe((value) => {
      alerts = value;
    });
    const readsBeforeCompletion =
      request.mock.calls.filter(([url]) => String(url).endsWith("/workers"))
        .length;
    resolve(
      Response.json({
        state: "accepted",
        runtime_id: "runtime-a",
        worker_id: "worker-a",
        diagnostics: [],
      }),
    );
    await pending;
    await new Promise((done) => setTimeout(done, 0));
    expect(alerts).toEqual([]);
    expect(
      request.mock.calls.filter(([url]) => String(url).endsWith("/workers"))
        .length,
    ).toBe(readsBeforeCompletion);
    if (mode === "switch") {
      expect(
        (screen.getByRole("menuitem", { name: "Stop" }) as HTMLButtonElement)
          .disabled,
      ).toBe(false);
    }
    unsubscribe();
  },
);

test.each(["idle", "running", "paused", "stopped"] as const)(
  "sidebar Restore eligibility (%s)",
  async (state) => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => new Response(null, { status: 404 })),
    );
    render(WorkersNavSection, { workspaceId: "stop-test" });
    await waitFor(() => expect(transport.listener).not.toBeNull());
    transport.listener!.onFrame(snapshot(state, "observed"));
    await fireEvent.click(
      await screen.findByRole("button", { name: "Actions for Test worker" }),
    );
    expect(
      (screen.getByRole("menuitem", { name: "Restore" }) as HTMLButtonElement)
        .disabled,
    ).toBe(state !== "stopped");
  },
);

test("sidebar Restore pins the target and preserves an uncertain request for explicit retry", async () => {
  let attempts = 0;
  const request = vi.fn(
    async (input: RequestInfo | URL, _init?: RequestInit) => {
      if (!String(input).endsWith("/restore")) {
        return new Response(null, { status: 404 });
      }
      return Response.json({
        workspace_id: "stop-test",
        runtime_id: "runtime-a",
        worker_id: "worker-a",
        result: {
          state: ++attempts === 1 ? "reconciliation_required" : "accepted",
          diagnostics: [],
        },
      });
    },
  );
  vi.stubGlobal("fetch", request);
  render(WorkersNavSection, { workspaceId: "stop-test" });
  await waitFor(() => expect(transport.listener).not.toBeNull());
  transport.listener!.onFrame(snapshot("stopped", "observed"));
  await fireEvent.click(
    await screen.findByRole("button", { name: "Actions for Test worker" }),
  );
  await fireEvent.click(screen.getByRole("menuitem", { name: "Restore" }));
  await waitFor(() => expect(attempts).toBe(1));
  await fireEvent.click(
    screen.getByRole("button", { name: "Actions for Test worker" }),
  );
  const retry = await screen.findByRole("menuitem", { name: "Retry Restore" });
  await waitFor(() =>
    expect((retry as HTMLButtonElement).disabled).toBe(false)
  );
  expect(
    (screen.getByRole("menuitem", { name: "Restore" }) as HTMLButtonElement)
      .disabled,
  ).toBe(true);
  await fireEvent.click(retry);
  await waitFor(() => expect(attempts).toBe(2));
  const operations = request.mock.calls.filter(([url]) =>
    String(url).endsWith("/restore")
  );
  expect(String(operations[0][0])).toContain(
    "/api/w/stop-test/runtimes/runtime-a/workers/worker-a/restore",
  );
  expect(operations[1][1]?.body).toBe(operations[0][1]?.body);
});

test.each(["switch", "dispose"] as const)(
  "late sidebar Restore completion is ignored after %s",
  async (mode) => {
    let resolve!: (response: Response) => void;
    const pending = new Promise<Response>((done) => {
      resolve = done;
    });
    const request = vi.fn((input: RequestInfo | URL) =>
      String(input).endsWith("/restore")
        ? pending
        : Promise.resolve(new Response(null, { status: 404 }))
    );
    vi.stubGlobal("fetch", request);
    const view = render(WorkersNavSection, { workspaceId: "stop-test" });
    await waitFor(() => expect(transport.listener).not.toBeNull());
    transport.listener!.onFrame(snapshot("stopped", "observed"));
    await fireEvent.click(
      await screen.findByRole("button", { name: "Actions for Test worker" }),
    );
    await fireEvent.click(screen.getByRole("menuitem", { name: "Restore" }));
    if (mode === "switch") {
      await view.rerender({ workspaceId: "next-test" });
      transport.listener!.onFrame(snapshot("stopped", "observed", "next-test"));
      await fireEvent.click(
        await screen.findByRole("button", { name: "Actions for Test worker" }),
      );
    } else view.unmount();
    clearWorkspaceAlerts();
    let alerts: unknown[] = [];
    const unsubscribe = workspaceAlerts.subscribe((value) => {
      alerts = value;
    });
    const readsBeforeCompletion =
      request.mock.calls.filter(([url]) => String(url).endsWith("/workers"))
        .length;
    resolve(
      Response.json({
        workspace_id: "stop-test",
        runtime_id: "runtime-a",
        worker_id: "worker-a",
        result: { state: "accepted", diagnostics: [] },
      }),
    );
    await pending;
    await new Promise((done) => setTimeout(done, 0));
    expect(alerts).toEqual([]);
    expect(
      request.mock.calls.filter(([url]) => String(url).endsWith("/workers"))
        .length,
    ).toBe(readsBeforeCompletion);
    if (mode === "switch") {
      expect(
        (screen.getByRole("menuitem", { name: "Restore" }) as HTMLButtonElement)
          .disabled,
      ).toBe(false);
    }
    unsubscribe();
  },
);

function deletionPlan() {
  return {
    workspace_id: "stop-test",
    runtime_id: "runtime-a",
    generated_at: "2026-10-06T00:00:00Z",
    digest: "old-digest",
    workdirs: [],
    diagnostics: [],
    workers: [{
      target_id: "worker-target",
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

async function openDeleteConfirmation() {
  await fireEvent.click(await screen.findByRole("button", { name: "Actions for Test worker" }));
  const remove = screen.getByRole("menuitem", { name: "Delete" }) as HTMLButtonElement;
  await waitFor(() => expect(remove.disabled).toBe(false));
  await fireEvent.click(remove);
}

const discardLabel = "Force delete and discard unrecorded Session history";

test.each([false, true])("sidebar deletion requires explicit confirmation; force=%s is scoped and never duplicated or retried", async (force) => {
  let resolve!: (response: Response) => void;
  const pending = new Promise<Response>((done) => { resolve = done; });
  const request = vi.fn((input: RequestInfo | URL, _init?: RequestInit) => {
    if (String(input).endsWith("/cleanup-plan")) return Promise.resolve(Response.json(deletionPlan()));
    if (String(input).endsWith("/cleanup-executions")) return pending;
    return Promise.resolve(new Response(null, { status: 404 }));
  });
  vi.stubGlobal("fetch", request);
  render(WorkersNavSection, { workspaceId: "stop-test" });
  await waitFor(() => expect(transport.listener).not.toBeNull());
  transport.listener!.onFrame(snapshot("stopped", "observed"));
  await openDeleteConfirmation();
  const choice = screen.getByRole("checkbox", { name: discardLabel }) as HTMLInputElement;
  expect(choice.checked).toBe(false);
  expect(screen.getByText(/Recorded Journal, Memory, and Subject records remain/)).toBeTruthy();
  expect(request.mock.calls.some(([url]) => String(url).endsWith("/cleanup-plan"))).toBe(false);
  if (force) await fireEvent.click(choice);
  const submit = screen.getByRole("button", { name: force ? "Force delete Worker" : "Delete Worker" });
  await fireEvent.click(submit);
  await fireEvent.click(submit);
  await waitFor(() => expect(request.mock.calls.filter(([url]) => String(url).endsWith("/cleanup-executions"))).toHaveLength(1));
  const operation = request.mock.calls.find(([url]) => String(url).endsWith("/cleanup-executions"))!;
  expect(JSON.parse(String(operation[1]?.body))).toEqual({
    expected_plan_digest: "old-digest",
    worker_target_ids: ["worker-target"],
    workdir_target_ids: [],
    confirm_dirty_discard_target_ids: [],
    ...(force ? { confirm_unrecorded_discard_target_ids: ["worker-target"] } : {}),
  });
  resolve(Response.json({ message: "Deletion refused" }, { status: 409 }));
  await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  await openDeleteConfirmation();
  expect((screen.getByRole("checkbox", { name: discardLabel }) as HTMLInputElement).checked).toBe(false);
  expect(request.mock.calls.filter(([url]) => String(url).endsWith("/cleanup-executions"))).toHaveLength(1);
});

test.each(["cancel", "escape", "target", "lifecycle", "workspace"] as const)("sidebar discard confirmation resets after %s", async (dismissal) => {
  vi.stubGlobal("fetch", vi.fn(async () => new Response(null, { status: 404 })));
  const view = render(WorkersNavSection, { workspaceId: "stop-test" });
  await waitFor(() => expect(transport.listener).not.toBeNull());
  transport.listener!.onFrame(snapshot("stopped", "observed"));
  await openDeleteConfirmation();
  await fireEvent.click(screen.getByRole("checkbox", { name: discardLabel }));
  if (dismissal === "cancel") await fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
  if (dismissal === "escape") await fireEvent(screen.getByRole("dialog"), new Event("cancel", { cancelable: true }));
  if (dismissal === "target") {
    transport.listener!.onFrame(snapshot("stopped", "observed", "stop-test", "stopped", "worker-b"));
  }
  if (dismissal === "lifecycle") {
    transport.listener!.onFrame(snapshot("running", "observed"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    transport.listener!.onFrame(snapshot("stopped", "observed"));
  }
  if (dismissal === "workspace") {
    await view.rerender({ workspaceId: "next-test" });
    transport.listener!.onFrame(snapshot("stopped", "observed", "next-test"));
  }
  await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  await openDeleteConfirmation();
  expect((screen.getByRole("checkbox", { name: discardLabel }) as HTMLInputElement).checked).toBe(false);
});

test("sidebar Delete cannot proceed to execution when its cleanup plan arrives after workspace switch", async () => {
  let resolve!: (response: Response) => void;
  const pending = new Promise<Response>((done) => {
    resolve = done;
  });
  const request = vi.fn((input: RequestInfo | URL) =>
    String(input).endsWith("/cleanup-plan")
      ? pending
      : Promise.resolve(new Response(null, { status: 404 }))
  );
  vi.stubGlobal("fetch", request);
  const view = render(WorkersNavSection, { workspaceId: "stop-test" });
  await waitFor(() => expect(transport.listener).not.toBeNull());
  transport.listener!.onFrame(snapshot("stopped", "observed"));
  await fireEvent.click(
    await screen.findByRole("button", { name: "Actions for Test worker" }),
  );
  await fireEvent.click(screen.getByRole("menuitem", { name: "Delete" }));
  await fireEvent.click(screen.getByRole("button", { name: "Delete Worker" }));
  expect(
    request.mock.calls.some(([url]) => String(url).endsWith("/cleanup-plan")),
  ).toBe(true);
  await view.rerender({ workspaceId: "next-test" });
  clearWorkspaceAlerts();
  resolve(Response.json(deletionPlan()));
  await pending;
  await new Promise((done) => setTimeout(done, 0));
  expect(
    request.mock.calls.some(([url]) =>
      String(url).endsWith("/cleanup-executions")
    ),
  ).toBe(false);
});

test.each(["waiting", "lost"])("sidebar Delete without storage: %s response never triggers another execution", async (scenario) => {
  const denied = new Proxy({}, { get() { throw new Error("Storage denied"); } });
  vi.stubGlobal("sessionStorage", denied);
  vi.stubGlobal("localStorage", denied);
  const plan = deletionPlan();
  const diagnostics = [{ code: "workspace_cleanup_runtime_observation_unavailable", severity: "warning", message: "private-canary" }];
  let executed = false;
  const request = vi.fn(async (url: RequestInfo | URL, _init?: RequestInit) => {
    if (String(url).endsWith("/cleanup-plan")) return Response.json(plan);
    if (String(url).endsWith("/cleanup-executions")) {
      executed = true;
      if (scenario === "lost") throw new Error("private-canary");
      return Response.json({
        workspace_id: plan.workspace_id,
        runtime_id: plan.runtime_id,
        executed_at: plan.generated_at,
        results: [{
          target_id: "worker-target", action: "worker_delete", status: "accepted", message: "",
          removal: { operation_id: "saved", state: "waiting", phase: "input_handoff", cause: "job_pending" },
        }],
        plan_after: { ...plan, diagnostics },
        diagnostics: [],
      }, { status: 202 });
    }
    if (executed) return new Response(null, { status: 503 });
    return Response.json({ workspace_id: plan.workspace_id, items: [], limit: 10, source: "test" });
  });
  vi.stubGlobal("fetch", request);
  render(WorkersNavSection, { workspaceId: "stop-test" });
  await waitFor(() => expect(transport.listener).not.toBeNull());
  transport.listener!.onFrame(snapshot("stopped", "observed"));
  await fireEvent.click(await screen.findByRole("button", { name: "Actions for Test worker" }));
  clearWorkspaceAlerts();
  let alerts: unknown[] = [];
  const unsubscribe = workspaceAlerts.subscribe((value) => { alerts = value; });
  try {
    await fireEvent.click(screen.getByRole("menuitem", { name: "Delete" }));
    await fireEvent.click(screen.getByRole("button", { name: "Delete Worker" }));
    await waitFor(() => expect(alerts).toEqual(scenario === "waiting" ? [
      expect.objectContaining({ title: "Worker removal accepted", message: expect.stringContaining("Removal waiting") }),
      expect.objectContaining({ level: "warning", message: expect.stringContaining("Runtime state") }),
      expect.objectContaining({ level: "warning", title: "Worker catalog unavailable" }),
    ] : [expect.objectContaining({ title: "Worker deletion unconfirmed", message: expect.stringContaining("No deletion response") })]));
    expect(JSON.stringify(alerts)).not.toContain("private-canary");
    const posts = request.mock.calls.filter(([, init]) => init?.method === "POST");
    expect(posts).toHaveLength(1);
    expect(JSON.parse(String(posts[0][1]?.body))).toEqual({
      expected_plan_digest: plan.digest, worker_target_ids: ["worker-target"],
      workdir_target_ids: [], confirm_dirty_discard_target_ids: [],
    });
  } finally {
    unsubscribe();
  }
});

test.each(deletionCases)("sidebar Delete: $scenario preserves the operation outcome without retry", async (example) => {
  const cleanupPlan = deletionPlan();
  const request = vi.fn(async (url: RequestInfo | URL, _init?: RequestInit) => {
    if (String(url).endsWith("/cleanup-plan")) return Response.json(cleanupPlan);
    if (String(url).endsWith("/cleanup-executions")) return deletionResponse(example.scenario, cleanupPlan);
    return Response.json({ workspace_id: cleanupPlan.workspace_id, items: [], limit: 10, source: "test" });
  });
  vi.stubGlobal("fetch", request);
  render(WorkersNavSection, { workspaceId: "stop-test" });
  await waitFor(() => expect(transport.listener).not.toBeNull());
  transport.listener!.onFrame(snapshot("stopped", "observed"));
  await fireEvent.click(await screen.findByRole("button", { name: "Actions for Test worker" }));
  clearWorkspaceAlerts();
  let alerts: unknown[] = [];
  const unsubscribe = workspaceAlerts.subscribe((value) => { alerts = value; });
  try {
    const start = request.mock.calls.length;
    await fireEvent.click(screen.getByRole("menuitem", { name: "Delete" }));
    await fireEvent.click(screen.getByRole("button", { name: "Delete Worker" }));
    await waitFor(() => expect(alerts).toEqual([
      expect.objectContaining({ title: example.title, message: expect.stringContaining(example.message) }),
      ...("warning" in example ? [expect.objectContaining({
        level: "warning", title: "Cleanup plan incomplete", message: expect.stringContaining(example.warning),
      })] : []),
    ]));
    expect(JSON.stringify(alerts)).not.toContain("private-canary");
    expect(request.mock.calls.filter(([, init]) => init?.method === "POST")).toHaveLength(1);
    if (!("warning" in example)) {
      expect(request.mock.calls.slice(start).map(([url]) => String(url).split("/").pop())).toEqual([
        "cleanup-plan", "cleanup-executions",
      ]);
    }
  } finally {
    unsubscribe();
  }
});
