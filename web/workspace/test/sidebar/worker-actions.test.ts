import {
  cleanupConflict,
  cleanupRemovalFailure,
  controlProblem,
  controlProblemResponse,
  removalConflictProblem,
  removalLookupProblem,
  removalStoreProblem,
  removalWorkerId,
  startupObservations,
} from "../../src/lib/workspace/failure/runtime-control.test-fixtures.ts";
import { RuntimeControlHttpError } from "../../src/lib/workspace/failure/runtime-control.ts";
import {
  canDeleteSidebarWorker,
  canRestoreWorker,
  canStopSidebarWorker,
  createRestoreRequest,
  deleteSidebarWorker,
  executeWorkerDeletion,
  deletionErrorNotice,
  restoreErrorNotice,
  restoreNotice,
  restoreWorkspaceWorker,
  stopCleanupMessage,
  stopSidebarWorker,
} from "../../src/lib/workspace/sidebar/worker-actions.ts";
import type { Worker } from "../../src/lib/workspace/sidebar/types.ts";
import {
  deletionNotice,
  workerDeletionOutcome,
} from "../../src/lib/workspace/workers/worker-removal.ts";
import { parseRuntimeCleanupExecution, parseRuntimeCleanupPlan } from "../../src/lib/workspace/api/runtime-workers.ts";

function assert(
  condition: unknown,
  message = "assertion failed",
): asserts condition {
  if (!condition) throw new Error(message);
}

function assertEquals(actual: unknown, expected: unknown): void {
  const actualJson = JSON.stringify(actual);
  const expectedJson = JSON.stringify(expected);
  if (actualJson !== expectedJson) {
    throw new Error(`expected ${expectedJson}, received ${actualJson}`);
  }
}

async function assertRejects(
  operation: () => Promise<unknown>,
  message: string,
): Promise<void> {
  try {
    await operation();
  } catch (cause) {
    assert(cause instanceof Error, "expected an Error");
    assert(
      cause.message.includes(message),
      `expected error containing ${message}`,
    );
    return;
  }
  throw new Error("expected operation to reject");
}

const worker = {
  runtime_id: "runtime /",
  worker_id: "worker /",
  state: "running",
} as Worker;

function jsonResponse(payload: unknown, status = 200): Response {
  return new Response(JSON.stringify(payload), {
    status,
    headers: { "content-type": "application/json" },
  });
}

Deno.test("sidebar actions use canonical lifecycle and observed availability, never legacy status", () => {
  const cases = [
    ["not_started", true, false],
    ["stopped", true, false],
    ["active", false, true],
    ["awaiting_restore", false, false],
    ["creating", false, false],
    ["restoring", false, false],
    ["stopping", false, false],
    ["recovery_required", false, false],
    [null, false, false],
    [undefined, false, false],
  ] as const;
  for (const [lifecycle, settled, active] of cases) {
    for (const state of ["stopped", "idle", "running", "unknown"]) {
      for (const availability of ["observed", "unavailable"] as const) {
        const target = {
          availability,
          lifecycle,
          state,
          restore_observation_token: "generation",
        };
        assertEquals(canRestoreWorker(target), availability === "observed" && settled);
        assertEquals(canDeleteSidebarWorker(target), availability === "observed" && settled);
        assertEquals(canStopSidebarWorker(target), availability === "observed" && active);
        assert(!canRestoreWorker({ ...target, restore_observation_token: null }));
      }
    }
  }
  for (const availability of [undefined, null, "unknown", "stale"]) {
    const target = {
      availability,
      lifecycle: "stopped",
      state: "stopped",
      restore_observation_token: "generation",
    } as Worker;
    assert(!canRestoreWorker(target));
    assert(!canDeleteSidebarWorker(target));
    assert(!canStopSidebarWorker({ ...target, lifecycle: "active" }));
  }
  for (const lifecycle of ["inactive", "unknown", "stale", "future_lifecycle"]) {
    const target = {
      availability: "observed",
      lifecycle,
      state: "stopped",
      restore_observation_token: "generation",
    } as Worker;
    assert(!canRestoreWorker(target));
    assert(!canDeleteSidebarWorker(target));
    assert(!canStopSidebarWorker(target));
  }
});

Deno.test("sidebar Stop uses the workspace-scoped Worker lifecycle endpoint", async () => {
  const requests: Array<{ url: string; init?: RequestInit }> = [];
  const fetchFn = (async (input: RequestInfo | URL, init?: RequestInit) => {
    requests.push({ url: input.toString(), init });
    return jsonResponse({
      state: "accepted",
      runtime_id: worker.runtime_id,
      worker_id: worker.worker_id,
      diagnostics: [],
    });
  }) as typeof fetch;

  await stopSidebarWorker("team space", worker, fetchFn);

  assertEquals(requests.length, 1);
  assertEquals(
    requests[0]?.url,
    "/api/w/team%20space/runtimes/runtime%20%2F/workers/worker%20%2F/stop",
  );
  assertEquals(requests[0]?.init?.method, "POST");
  assertEquals(JSON.parse(String(requests[0]?.init?.body)), {
    reason: "stopped from Workspace sidebar",
  });
});

Deno.test("accepted Stop retains cleanup cause without turning its explanation into retry authority", async () => {
  for (
    const explanation of ["provider session closing failed", "different authorized explanation"]
  ) {
    let requests = 0;
    const cleanup = JSON.stringify({
      version: 1,
      required_extensions: [],
      domain: "workdir",
      reason: "provider_unavailable",
      category: "dependency",
      details_version: 1,
      details: {
        operation: "session_close",
        classification: "unavailable",
        denial_reason: null,
        failure_reason: "provider_unavailable",
      },
      explanation,
      context: {
        operations: [],
        causes: [],
        diagnostics: [],
        correlation: null,
        supplementary_omitted: false,
      },
    });
    const fetchFn = (() => {
      requests++;
      return Promise.resolve(
        jsonResponse({
          state: "accepted",
          runtime_id: worker.runtime_id,
          worker_id: worker.worker_id,
          diagnostics: [],
          cleanup_failures: [cleanup],
        }),
      );
    }) as typeof fetch;
    const receipts = await stopSidebarWorker("team", worker, fetchFn);
    assertEquals(receipts.length, 1);
    const received = receipts[0];
    assert(received.kind === "known");
    assertEquals(received.failure.reason, "provider_unavailable");
    assertEquals(received.failure.details, {
      operation: "session_close",
      classification: "unavailable",
      denial_reason: null,
      failure_reason: "provider_unavailable",
    });
    assert(stopCleanupMessage(receipts).includes(explanation));
    assert(stopCleanupMessage(receipts).includes("Stop remains accepted"));
    assert(stopCleanupMessage(receipts).includes("do not repeat Stop"));
    assertEquals(requests, 1);
  }
});

Deno.test("unreadable optional cleanup evidence preserves accepted Stop without exposing received bytes", async () => {
  const future = JSON.stringify({
    version: 2,
    required_extensions: [],
    domain: "future-domain",
    reason: "future-reason",
    category: "dependency",
    details_version: 2,
    details: {},
    explanation: "provider-private /secret/path",
    context: {
      operations: [],
      causes: [],
      diagnostics: [],
      correlation: null,
      supplementary_omitted: false,
    },
  });
  for (
    const cleanup_failures of [
      ["provider-private /secret/path"],
      [future],
      [{}],
      null,
      Array(65).fill("private"),
    ]
  ) {
    let requests = 0;
    const fetchFn = (() => {
      requests++;
      return Promise.resolve(
        jsonResponse({
          state: "accepted",
          runtime_id: worker.runtime_id,
          worker_id: worker.worker_id,
          diagnostics: [],
          cleanup_failures,
        }),
      );
    }) as typeof fetch;
    const receipts = await stopSidebarWorker("team", worker, fetchFn);
    assert(receipts.length > 0);
    assert(receipts.every((receipt) => receipt.kind !== "known"));
    const message = stopCleanupMessage(receipts);
    assert(message.includes("Stop remains accepted"));
    assert(!message.includes("private"));
    assert(!message.includes("/secret/path"));
    assertEquals(requests, 1);
  }
});

Deno.test("sidebar Stop rejects a response for another Worker without sending another mutation", async () => {
  let requests = 0;
  const fetchFn = (() => {
    requests++;
    return Promise.resolve(
      jsonResponse({
        state: "accepted",
        runtime_id: "another-runtime",
        worker_id: worker.worker_id,
        diagnostics: [],
      }),
    );
  }) as typeof fetch;
  await assertRejects(() => stopSidebarWorker("team", worker, fetchFn), "identity does not match");
  assertEquals(requests, 1);
});

Deno.test("sidebar Stop rejects non-accepted lifecycle responses", async () => {
  const fetchFn = (() =>
    Promise.resolve(
      jsonResponse({
        state: "rejected",
        runtime_id: worker.runtime_id,
        worker_id: worker.worker_id,
        diagnostics: [{
          code: "cannot_stop",
          severity: "error",
          message: "Worker cannot stop",
        }],
      }),
    )) as typeof fetch;

  await assertRejects(
    () => stopSidebarWorker("workspace", worker, fetchFn),
    "Worker stop was rejected",
  );
});

Deno.test("sidebar Delete executes the authoritative runtime cleanup plan", async () => {
  const requests: Array<{ url: string; init?: RequestInit }> = [];
  const fetchFn = (async (input: RequestInfo | URL, init?: RequestInit) => {
    requests.push({ url: input.toString(), init });
    if (requests.length === 1) {
      return jsonResponse({
        workspace_id: "team",
        runtime_id: worker.runtime_id,
        generated_at: "2026-01-01T00:00:00Z",

        digest: "digest-7",
        workers: [{
          target_id: "worker-target",
          action: "worker_delete",
          worker_id: worker.worker_id,
          runtime_id: worker.runtime_id,
          runtime_worker_id: worker.worker_id,
          reason: "stopped worker",
          blocking_reason: null,
          pinned: false,
          retention_state: "stopped",
          linked_workdir_ids: [],
          running_linked: false,
          removal_operation_id: null,
        }],
        workdirs: [],
        diagnostics: [],
      });
    }
    return jsonResponse({
      workspace_id: "team",
      runtime_id: worker.runtime_id,
      executed_at: "2026-01-01T00:00:01Z",
      results: [{
        target_id: "worker-target",
        action: "worker_delete",
        status: "deleted",
        message: "",
      }],
      plan_after: {
        workspace_id: "team",
        runtime_id: worker.runtime_id,
        generated_at: "2026-01-01T00:00:01Z",

        digest: "digest-8",
        workers: [],
        workdirs: [],
        diagnostics: [],
      },
      diagnostics: [],
    });
  }) as typeof fetch;

  await deleteSidebarWorker("team", { ...worker, state: "stopped" }, fetchFn);

  assertEquals(requests.map((request) => request.url), [
    "/api/w/team/runtimes/runtime%20%2F/cleanup-plan",
    "/api/w/team/runtimes/runtime%20%2F/cleanup-executions",
  ]);
  assertEquals(requests[1]?.init?.method, "POST");
  assertEquals(JSON.parse(String(requests[1]?.init?.body)), {
    expected_plan_digest: "digest-7",
    worker_target_ids: ["worker-target"],
    workdir_target_ids: [],
    confirm_dirty_discard_target_ids: [],
  });
});

function deletionPlan(targetId = "fresh-worker-target", digest = "fresh-digest") {
  return {
    workspace_id: "team",
    runtime_id: worker.runtime_id,
    generated_at: "2026-12-15T00:00:00Z",
    digest,
    workers: [{
      target_id: targetId,
      action: "worker_delete",
      worker_id: worker.worker_id,
      runtime_id: worker.runtime_id,
      runtime_worker_id: worker.worker_id,
      reason: "stopped worker",
      blocking_reason: null as string | null,
      pinned: false,
      retention_state: "stopped",
      linked_workdir_ids: [],
      running_linked: false,
      removal_operation_id: null,
    }],
    workdirs: [],
    diagnostics: [],
  };
}

Deno.test("explicit sidebar force deletion confirms only the selected fresh cleanup target and digest", async () => {
  for (const confirmUnrecordedDiscard of [false, true]) {
    for (const version of ["first", "changed"]) {
      const plan = deletionPlan(`target-${version}`, `digest-${version}`);
      const candidate = plan.workers[0];
      plan.workers.unshift(
        { ...candidate, target_id: "other-runtime-target", runtime_id: "another-runtime" },
        { ...candidate, target_id: "other-worker-target", runtime_worker_id: "another-worker" },
      );
      const requests: Array<{ url: string; init?: RequestInit }> = [];
      const fetchFn = (async (input: RequestInfo | URL, init?: RequestInit) => {
        requests.push({ url: String(input), init });
        return jsonResponse(requests.length === 1 ? plan : {
          workspace_id: "team",
          runtime_id: worker.runtime_id,
          executed_at: "2026-12-15T00:00:01Z",
          results: [{ target_id: candidate.target_id, action: "worker_delete", status: "deleted", message: "" }],
          plan_after: { ...plan, workers: [] },
          diagnostics: [],
        });
      }) as typeof fetch;
      assertEquals(await deleteSidebarWorker("team", worker, fetchFn, { confirmUnrecordedDiscard }), { removed: true });
      assertEquals(requests.length, 2);
      assertEquals(JSON.parse(String(requests[1].init?.body)), {
        expected_plan_digest: plan.digest,
        worker_target_ids: [candidate.target_id],
        workdir_target_ids: [],
        confirm_dirty_discard_target_ids: [],
        ...(confirmUnrecordedDiscard ? { confirm_unrecorded_discard_target_ids: [candidate.target_id] } : {}),
      });
    }
  }
});

Deno.test("explicit sidebar force deletion does not bypass a blocked, pinned, running or mismatched plan", async () => {
  for (const condition of ["blocked", "pinned", "running", "workspace", "runtime", "missing"] as const) {
    const plan = deletionPlan();
    if (condition === "blocked") plan.workers[0].blocking_reason = "Worker must be stopped";
    if (condition === "pinned") plan.workers[0].pinned = true;
    if (condition === "running") plan.workers[0].running_linked = true;
    if (condition === "workspace") plan.workspace_id = "another-workspace";
    if (condition === "runtime") plan.runtime_id = "another-runtime";
    if (condition === "missing") plan.workers = [];
    let requests = 0;
    const fetchFn = (() => {
      requests++;
      return Promise.resolve(jsonResponse(plan));
    }) as typeof fetch;
    await assertRejects(() => deleteSidebarWorker("team", worker, fetchFn, { confirmUnrecordedDiscard: true }),
      condition === "blocked" ? "Worker must be stopped" : condition === "workspace" || condition === "runtime" ? "does not match" : "not available");
    assertEquals(requests, 1);
  }
});

Deno.test("sidebar deletion errors never trigger an automatic retry or force escalation", async () => {
  for (const confirmUnrecordedDiscard of [false, true]) {
    for (const status of [403, 409, 500]) {
      const bodies: Record<string, unknown>[] = [];
      let requests = 0;
      const fetchFn = (async (_input: RequestInfo | URL, init?: RequestInit) => {
        requests++;
        if (requests === 1) return jsonResponse(deletionPlan());
        bodies.push(JSON.parse(String(init?.body)));
        return controlProblemResponse(controlProblem("execution_rejected", "Deletion refused", status));
      }) as typeof fetch;
      await assertRejects(() => deleteSidebarWorker("team", worker, fetchFn, { confirmUnrecordedDiscard }), "Deletion refused");
      assertEquals(requests, 2);
      assertEquals(bodies.length, 1);
      assertEquals(bodies[0].confirm_unrecorded_discard_target_ids, confirmUnrecordedDiscard ? ["fresh-worker-target"] : undefined);
    }
  }
});

Deno.test("sidebar Delete reports cleanup-plan blocking reasons", async () => {
  const fetchFn = (() =>
    Promise.resolve(
      jsonResponse({
        workspace_id: "team",
        runtime_id: worker.runtime_id,
        generated_at: "2026-01-01T00:00:00Z",

        digest: "digest-8",
        workers: [{
          target_id: "worker-target",
          action: "worker_delete",
          worker_id: worker.worker_id,
          runtime_id: worker.runtime_id,
          runtime_worker_id: worker.worker_id,
          reason: "stopped worker",
          blocking_reason: "Worker is pinned",
          pinned: true,
          retention_state: "pinned",
          linked_workdir_ids: [],
          running_linked: false,
          removal_operation_id: null,
        }],
        workdirs: [],
        diagnostics: [],
      }),
    )) as typeof fetch;

  await assertRejects(
    () => deleteSidebarWorker("team", { ...worker, state: "stopped" }, fetchFn),
    "Worker is pinned",
  );
});

Deno.test("Worker navigation exposes an accessible hover action menu", async () => {
  const source = await Deno.readTextFile(
    new URL(
      "../../src/lib/workspace/sidebar/WorkersNavSection.svelte",
      import.meta.url,
    ),
  );
  const styles = await Deno.readTextFile(
    new URL("../../src/lib/workspace/sidebar/sidebar.css", import.meta.url),
  );

  assert(source.includes('aria-haspopup="menu"'));
  assert(source.includes('role="menuitem"'));
  assert(source.includes("stopSidebarWorker"));
  assert(source.includes("deleteSidebarWorker"));
  assert(styles.includes(".worker-nav-item:hover .worker-actions-trigger"));
});

Deno.test("Restore scoped POST encodes identities and sends immutable intent without assignment query", async () => {
  const request = createRestoreRequest({
    restore_observation_token: "generation",
  });
  const requests: Array<{ url: string; init?: RequestInit }> = [];
  const fetchFn = (async (input: RequestInfo | URL, init?: RequestInit) => {
    requests.push({ url: input.toString(), init });
    return jsonResponse({
      workspace_id: "team space",
      runtime_id: worker.runtime_id,
      worker_id: worker.worker_id,
      result: { state: "accepted" },
    });
  }) as typeof fetch;
  await restoreWorkspaceWorker("team space", worker, request, fetchFn);
  await restoreWorkspaceWorker("team space", worker, request, fetchFn);
  assertEquals(
    requests[0].url,
    "/api/w/team%20space/runtimes/runtime%20%2F/workers/worker%20%2F/restore",
  );
  assertEquals(requests[0].init?.method, "POST");
  assertEquals(JSON.parse(String(requests[0].init?.body)), request);
  assertEquals(requests[1].init?.body, requests[0].init?.body);
  assert(request.request_id.length > 0);
});
Deno.test("Restore classification never promotes nonaccepted results and preserves unknown outcome recovery", async () => {
  for (
    const state of [
      "accepted",
      "rejected",
      "rolled_back",
      "superseded",
      "reconciliation_required",
    ] as const
  ) {
    const response = await restoreWorkspaceWorker(
      "team",
      worker,
      { expected_observation_token: "g", request_id: "id" },
      (() =>
        Promise.resolve(jsonResponse({
          workspace_id: "team",
          runtime_id: worker.runtime_id,
          worker_id: worker.worker_id,
          result: {
            state,
            diagnostics: [{
              code: "result",
              severity: "warning",
              message: "backend reason",
            }],
          },
        }))) as typeof fetch,
    );
    const notice = restoreNotice(response);
    assertEquals(notice.level === "info", state === "accepted");
    assertEquals(notice.retry, state === "reconciliation_required");
    if (state !== "accepted") {
      assert(notice.message.includes(`Worker Restore was ${state}`));
    }
  }
  for (const status of [400, 403, 409, 500]) {
    try {
      await restoreWorkspaceWorker(
        "team",
        worker,
        { expected_observation_token: "g", request_id: "id" },
        (() =>
          Promise.resolve(
            jsonResponse({ error: "conflict", message: "changed" }, status),
          )) as typeof fetch,
      );
      throw new Error("must reject");
    } catch (error) {
      const notice = restoreErrorNotice(error);
      assertEquals(notice.retry, status >= 500);
      if (status === 409) {
        assertEquals(notice.title, "Worker observation changed");
      }
    }
  }
  assert(restoreErrorNotice(new TypeError("network failed")).retry);
  await assertRejects(
    () =>
      restoreWorkspaceWorker(
        "team",
        worker,
        { expected_observation_token: "g", request_id: "id" },
        (() =>
          Promise.resolve(
            jsonResponse({
              workspace_id: "other",
              runtime_id: worker.runtime_id,
              worker_id: worker.worker_id,
              result: { state: "accepted" },
            }),
          )) as typeof fetch,
      ),
    "requested target",
  );
  await assertRejects(
    () =>
      restoreWorkspaceWorker(
        "team",
        worker,
        { expected_observation_token: "g", request_id: "id" },
        (() =>
          Promise.resolve(
            jsonResponse({
              workspace_id: "team",
              runtime_id: worker.runtime_id,
              worker_id: worker.worker_id,
              result: { state: "future" },
            }),
          )) as typeof fetch,
      ),
    "unknown value",
  );
});

Deno.test("Restore bounds the response before decoding and retains uncertain outcome instead of success", async () => {
  let response = new Response("{}", {
    headers: { "content-length": String(8 * 1024 * 1024 + 1) },
  });
  let caught: unknown;
  try {
    await restoreWorkspaceWorker("team", worker, {
      expected_observation_token: "g",
      request_id: "id",
    }, (() => Promise.resolve(response)) as typeof fetch);
  } catch (error) {
    caught = error;
  }
  assert(caught instanceof Error);
  assert(restoreErrorNotice(caught).retry);
  response = new Response("{}", {
    status: 409,
    headers: { "content-length": String(64 * 1024 + 1) },
  });
  try {
    await restoreWorkspaceWorker("team", worker, {
      expected_observation_token: "g",
      request_id: "id",
    }, (() => Promise.resolve(response)) as typeof fetch);
  } catch (error) {
    caught = error;
  }
  assertEquals(restoreErrorNotice(caught).title, "Worker observation changed");
  assertEquals(restoreErrorNotice(caught).retry, false);
});

Deno.test("sidebar Delete accepts HTTP 202 but retains the Worker and saved operation", async () => {
  for (const state of ["waiting", "held"] as const) {
    const plan = {
      workspace_id: "team",
      runtime_id: worker.runtime_id,
      generated_at: "2026-01-01T00:00:00Z",
      digest: "saved-digest",
      workers: [{
        target_id: "target",
        action: "worker_delete",
        worker_id: worker.worker_id,
        runtime_id: worker.runtime_id,
        runtime_worker_id: worker.worker_id,
        reason: "stopped",
        blocking_reason: null,
        pinned: false,
        retention_state: "stopped",
        linked_workdir_ids: [],
        running_linked: false,
        removal_operation_id: null,
      }],
      workdirs: [],
      diagnostics: [],
    };
    const removal = {
      operation_id: "original-removal-operation",
      state,
      phase: "input_handoff" as const,
      cause: state === "held" ? "job_failed" as const : "job_pending" as const,
    };
    const receipt = {
      workspace_id: "team",
      runtime_id: worker.runtime_id,
      executed_at: "2026-01-01T00:00:01Z",
      results: [{
        target_id: "target",
        action: "worker_delete",
        status: state,
        message: "",
        removal,
      }],
      plan_after: plan,
      diagnostics: [],
    };
    const requests: string[] = [];
    const fetchFn = ((input: RequestInfo | URL) => {
      requests.push(String(input));
      return Promise.resolve(
        Response.json(requests.length === 1 ? plan : receipt, {
          status: requests.length === 1 ? 200 : 202,
        }),
      );
    }) as typeof fetch;
    const outcome = await deleteSidebarWorker("team", {
      ...worker,
      state: "stopped",
    }, fetchFn);
    assertEquals(outcome, { removed: false, removal });
    assertEquals(requests.length, 2); // No polling or retrying mutations.
    const notice = deletionNotice(outcome);
    assertEquals(notice.title, "Worker removal accepted");
    assert(notice.message.includes(state));
    assert(notice.message.includes("Removal operation"));
    assert(notice.message.includes("Worker retained, not deleted"));
    assertEquals(
      parseRuntimeCleanupExecution(receipt).results[0].removal,
      removal,
    );
    // An observation must never be promoted by a status string alone.
    assertEquals(
      workerDeletionOutcome({
        ...parseRuntimeCleanupExecution(receipt).results[0],
        status: "deleted",
      }).removed,
      false,
    );
  }
  assertEquals(
    workerDeletionOutcome({
      target_id: "t",
      action: "worker_delete",
      status: "deleted",
      message: "",
    }),
    { removed: true },
  );
});

Deno.test("Stop interruption and post-termination failures preserve owner evidence without retrying", async () => {
  for (
    const [reason, category, status] of [
      ["stop_request_interrupted", "conflict", 409],
      ["stop_terminated_persistence_failed", "internal", 500],
      ["stop_terminated_persistence_outcome_unknown", "unknown", 500],
      ["stop_terminated_cleanup_failed", "dependency", 500],
    ] as const
  ) {
    const explanation =
      `Owner explanation for ${reason}; inspect before recovery.`;
    const problem = controlProblem(reason, explanation, status);
    problem.yoi_failure.category = category;
    for (const validCategory of [true, false]) {
      let calls = 0;
      try {
        await stopSidebarWorker(
          "team",
          worker,
          (() => {
            calls++;
            return Promise.resolve(controlProblemResponse({
              ...problem,
              yoi_failure: {
                ...problem.yoi_failure,
                category: validCategory ? category : "authorization",
              },
            }));
          }) as typeof fetch,
        );
        throw new Error("must reject");
      } catch (error) {
        assert(error instanceof RuntimeControlHttpError);
        assertEquals(error.receipt.kind, validCategory ? "problem" : "invalid");
        if (error.receipt.kind === "problem") {
          assertEquals(error.receipt.problem.yoi_failure.details, reason);
          assertEquals(error.receipt.problem.yoi_failure.category, category);
          assertEquals(error.message, explanation);
        } else {
          assert(!error.message.includes(explanation));
        }
      }
      assertEquals(calls, 1);
    }
    {
      let calls = 0;
      await assertRejects(
        () =>
          stopSidebarWorker(
            "team",
            worker,
            (() => {
              calls++;
              return Promise.resolve(jsonResponse({
                state: "rejected",
                runtime_id: worker.runtime_id,
                worker_id: worker.worker_id,
                control: reason,
                control_explanation: explanation,
                diagnostics: [],
              }));
            }) as typeof fetch,
          ),
        explanation,
      );
      assertEquals(calls, 1);
    }
  }
});

Deno.test("Restore and Stop HTTP failures display the typed primary cause, not legacy bodies or supplemental order", async () => {
  for (
    const explanation of [
      "Admission rejected.",
      "Different public wording <b>plain text</b>.",
    ]
  ) {
    const problem = controlProblem("execution_rejected", explanation);
    for (
      const operation of [
        (fetchFn: typeof fetch) =>
          restoreWorkspaceWorker("team", worker, {
            expected_observation_token: "g",
            request_id: "same-id",
          }, fetchFn),
        (fetchFn: typeof fetch) => stopSidebarWorker("team", worker, fetchFn),
      ]
    ) {
      let calls = 0;
      try {
        await operation(
          (() => {
            calls++;
            return Promise.resolve(controlProblemResponse(problem));
          }) as typeof fetch,
        );
        throw new Error("must reject");
      } catch (error) {
        assert(error instanceof RuntimeControlHttpError);
        assertEquals(error.message, explanation);
        assert(error.receipt.kind === "problem");
        assertEquals(
          error.receipt.problem.yoi_failure.details,
          "execution_rejected",
        );
        assertEquals(restoreErrorNotice(error).retry, false);
      }
      assertEquals(calls, 1);
    }
  }
  for (
    const response of [
      () => jsonResponse({ message: "private raw legacy body" }, 500),
      () =>
        controlProblemResponse(
          controlProblem("future_reason", "private future explanation", 500),
        ),
      () =>
        new Response("{not json", {
          status: 500,
          headers: { "content-type": "application/problem+json" },
        }),
    ]
  ) {
    try {
      await restoreWorkspaceWorker("team", worker, {
        expected_observation_token: "g",
        request_id: "same-id",
      }, (() => Promise.resolve(response())) as typeof fetch);
      throw new Error("must reject");
    } catch (error) {
      assert(error instanceof RuntimeControlHttpError);
      assert(error.receipt.kind !== "problem");
      assert(!error.message.includes("private"));
      assert(restoreErrorNotice(error).retry);
    }
  }
});

Deno.test("Restore settlement and same-request reconciliation ignore diagnostic severity, text and position", async () => {
  for (
    const state of [
      "accepted",
      "rejected",
      "rolled_back",
      "superseded",
      "reconciliation_required",
    ] as const
  ) {
    for (const reverse of [false, true]) {
      const diagnostics = [
        {
          code: "worker_missing_stop_busy",
          severity: "error",
          message: "cleanup wording must not become the primary cause",
        },
        {
          code: "unrelated",
          severity: "info",
          message: reverse
            ? "Changed diagnostic wording"
            : "Supplementary observation only",
        },
      ];
      const parsed = await restoreWorkspaceWorker(
        "team",
        worker,
        { expected_observation_token: "g", request_id: "same-id" },
        (() =>
          Promise.resolve(jsonResponse({
            workspace_id: "team",
            runtime_id: worker.runtime_id,
            worker_id: worker.worker_id,
            result: {
              state,
              control: "restore_admission_busy",
              control_explanation: "Public admission explanation",
              diagnostics: reverse ? diagnostics.reverse() : diagnostics,
            },
          }))) as typeof fetch,
      );
      const notice = restoreNotice(parsed);
      assertEquals(parsed.result.state, state);
      assertEquals(notice.retry, state === "reconciliation_required");
      assertEquals(notice.level === "info", state === "accepted");
      if (state !== "accepted") {
        assert(notice.message.startsWith("Public admission explanation"));
        assert(!notice.message.includes("cleanup wording"));
      }
    }
  }
  const unsupported = await restoreWorkspaceWorker(
    "team",
    worker,
    { expected_observation_token: "g", request_id: "same-id" },
    (() =>
      Promise.resolve(jsonResponse({
        workspace_id: "team",
        runtime_id: worker.runtime_id,
        worker_id: worker.worker_id,
        result: {
          state: "reconciliation_required",
          control: "future_cause",
          diagnostics: [],
        },
      }))) as typeof fetch,
  );
  assert(
    restoreNotice(unsupported).message.includes("unsupported control cause"),
  );
  assert(restoreNotice(unsupported).retry);
});

Deno.test("Restore real caller accepts startup Session observations and uses only the fresh paired public explanation", async () => {
  const request = {
    expected_observation_token: "same-observation",
    request_id: "same-restore",
  };
  for (const state of ["rolled_back", "reconciliation_required"] as const) {
    for (
      const primary of [
        startupObservations().primary,
        "unsupported opaque attachment",
      ]
    ) {
      let requests = 0;
      const startup = { ...startupObservations(), primary };
      const parsed = await restoreWorkspaceWorker(
        "team",
        worker,
        request,
        (async (_input: RequestInfo | URL, init?: RequestInit) => {
          requests++;
          assertEquals(JSON.parse(String(init?.body)), request);
          return jsonResponse({
            workspace_id: "team",
            runtime_id: worker.runtime_id,
            worker_id: worker.worker_id,
            result: {
              state,
              startup,
              control: "execution_failed",
              control_explanation: "Session registration permission denied.",
              diagnostics: [{
                code: "cleanup",
                severity: "error",
                message: "Do not show this as primary",
              }],
            },
          });
        }) as typeof fetch,
      );
      assertEquals(requests, 1);
      assertEquals(parsed.result.state, state);
      assertEquals(parsed.result.startup, startup);
      assertEquals(parsed.result.control, "execution_failed");
      const notice = restoreNotice(parsed);
      assert(
        notice.message.startsWith("Session registration permission denied."),
      );
      assert(
        !notice.message.includes("opaque") &&
          !notice.message.includes("Do not show"),
      );
      assertEquals(notice.retry, state === "reconciliation_required");
    }
  }
});

Deno.test("Stop acceptance and primary explanation are independent of diagnostic text, severity, code and order", async () => {
  for (const state of ["accepted", "rejected"] as const) {
    for (const reverse of [false, true]) {
      const diagnostics = [
        {
          code: "worker_missing",
          severity: "error",
          message: "Unrelated cleanup failure",
        },
        {
          code: "changed text and code",
          severity: "info",
          message: reverse ? "Changed diagnostic wording" : "Supplement only",
        },
      ];
      const fetchFn = (() =>
        Promise.resolve(
          jsonResponse({
            state,
            runtime_id: worker.runtime_id,
            worker_id: worker.worker_id,
            control: "stop_admission_busy",
            control_explanation: "Owner rejected Stop admission",
            diagnostics: reverse ? diagnostics.reverse() : diagnostics,
          }),
        )) as typeof fetch;
      if (state === "accepted") {
        await stopSidebarWorker("team", worker, fetchFn);
      } else {await assertRejects(
          () => stopSidebarWorker("team", worker, fetchFn),
          "Owner rejected Stop admission",
        );}
    }
  }
});

function removalPlan(savedOperation: string | null) {
  return {
    workspace_id: "team",
    runtime_id: worker.runtime_id,
    generated_at: "2026-01-01T00:00:00Z",
    digest: "lookup-digest",
    workers: [{
      target_id: "target",
      action: "worker_delete",
      worker_id: removalWorkerId,
      runtime_id: worker.runtime_id,
      runtime_worker_id: removalWorkerId,
      reason: "stopped",
      blocking_reason: null,
      pinned: false,
      retention_state: "normal",
      linked_workdir_ids: [],
      running_linked: false,
      removal_operation_id: savedOperation,
    }],
    workdirs: [],
    diagnostics: [],
  };
}

async function sidebarDeleteFailure(response: Response, savedOperation: string | null = null) {
  const plan = removalPlan(savedOperation);
  let posts = 0;
  const request = (async (_input: RequestInfo | URL, init?: RequestInit) => {
    if (init?.method !== "POST") return jsonResponse(plan);
    posts++;
    return response;
  }) as typeof fetch;
  const target = { ...worker, worker_id: removalWorkerId, state: "stopped" };
  try {
    const outcome = await deleteSidebarWorker("team", target, request);
    return { error: null, notice: deletionNotice(outcome) };
  } catch (error) {
    assert(error instanceof RuntimeControlHttpError, "expected a control error");
    return { error, notice: deletionErrorNotice(error, "W-1") };
  } finally {
    assertEquals(posts, 1);
  }
}

Deno.test("sidebar Delete preserves lookup, managed conflict and store explanations, not opaque responses", async () => {
  for (const problem of [removalLookupProblem(), removalConflictProblem("detach"), removalStoreProblem()]) {
    const { error, notice } = await sidebarDeleteFailure(Response.json(problem, {
      status: problem.status,
      headers: { "content-type": "application/problem+json" },
    }));
    assertEquals(notice.title, "W-1: deletion unconfirmed");
    assertEquals(notice.message, problem.detail);
    assert(error?.receipt.kind === "problem", "expected removal evidence");
    assertEquals(error.receipt.problem.yoi_failure.context, problem.yoi_failure.context);
  }
  const { notice } = await sidebarDeleteFailure(jsonResponse({ message: "private-canary" }, 404));
  assertEquals(notice.title, "Worker deletion unconfirmed");
  assert(notice.message.includes("Do not repeat deletion"));
  assert(!notice.message.includes("private-canary"), "opaque 404 leaked text");
});

Deno.test("sidebar Delete cannot attribute another target or saved operation to this removal", async () => {
  const problem = removalConflictProblem("metadata_commit");
  const [removal, target] = problem.yoi_failure.context.operations;
  const response = () => Response.json(problem, {
    status: problem.status,
    headers: { "content-type": "application/problem+json" },
  });
  const matching = await sidebarDeleteFailure(response(), removal.operation_ref);
  assertEquals(matching.notice.message, problem.detail);
  const stale = await sidebarDeleteFailure(response(), "wro_" + "a".repeat(32));
  target.operation_ref = "01900000-0000-7000-8000-000000000001";
  const unrelated = await sidebarDeleteFailure(response());
  for (const { error, notice } of [stale, unrelated]) {
    assertEquals(error, null);
    assertEquals(notice.title, "Worker deletion unconfirmed");
    assert(notice.message.includes("Do not repeat deletion"));
    assert(!notice.message.includes(removal.operation_ref));
  }
});

Deno.test("Delete cannot confirm a mismatched, missing or ambiguous execution result", async () => {
  const plan = parseRuntimeCleanupPlan(removalPlan("original"));
  const target = { ...worker, worker_id: removalWorkerId };
  const result = { target_id: "target", action: "worker_delete", status: "deleted", message: "private-canary" };
  const removal = { operation_id: "different", state: "waiting", phase: "input_handoff" };
  for (const change of [
    { workspace_id: "other" }, { runtime_id: "other" }, { results: [] }, { results: [result, result] },
    { results: [{ ...result, target_id: "other" }] }, { results: [{ ...result, action: "workdir_record_delete" }] },
    { results: [{ ...result, action: undefined }] }, { results: [{ ...result, status: "accepted", removal }] },
  ]) {
    const response = { ...change, executed_at: plan.generated_at, diagnostics: [], plan_after: removalPlan(null) };
    const request = (async () => Response.json({
      workspace_id: "team", runtime_id: worker.runtime_id, results: [result], ...response,
    })) as typeof fetch;
    const outcome = await executeWorkerDeletion("team", target, plan, plan.workers[0], request);
    assertEquals(deletionNotice(outcome).title, "Worker deletion unconfirmed");
    assert(!deletionNotice(outcome).message.includes("private-canary"));
  }
});

Deno.test("Delete recognizes only verified pre-execution RepositoryApiError conflicts", async () => {
  for (const [code, explanation] of [
    ["workspace_cleanup_plan_stale", "plan changed"],
    ["workspace_cleanup_worker_pinned", "pinned"],
    ["workspace_cleanup_worker_blocked", "blocks deletion"],
  ]) {
    const { notice } = await sidebarDeleteFailure(jsonResponse(cleanupConflict(code), 409));
    assertEquals(notice.title, "Worker deletion rejected");
    assert(notice.message.includes("did not start") && notice.message.includes(explanation));
    assert(!notice.message.includes("private-canary"));
  }
  const stale = cleanupConflict();
  for (const response of [
    jsonResponse(stale, 502),
    jsonResponse({ ...stale, diagnostics: [] }, 409),
    jsonResponse({ ...stale, diagnostics: [...stale.diagnostics, ...stale.diagnostics] }, 409),
    jsonResponse({ ...stale, diagnostics: [{ ...stale.diagnostics[0], severity: "warning" }] }, 409),
    jsonResponse({ ...stale, message: "x".repeat(32769) }, 409),
    jsonResponse(cleanupConflict("workspace_cleanup_worker_removal_rejected"), 409),
    new Response(JSON.stringify(stale), { status: 409 }),
    new Response("{private-canary", { status: 409, headers: { "content-type": "application/json" } }),
    new Response("{private-canary", { status: 502, headers: { "content-type": "application/problem+json" } }),
  ]) {
    const { notice } = await sidebarDeleteFailure(response);
    assertEquals(notice.title, "Worker deletion unconfirmed");
    assert(notice.message.includes("Do not repeat deletion"));
    assert(!notice.message.includes("private-canary"));
  }
});

Deno.test("Delete validates the nested refusal rather than trusting the cleanup 400 wrapper", async () => {
  for (const [inner, reason] of [
    [controlProblem("removal_blocked", "private-canary"), "blocked"],
    [{ code: "worker_removal_conflict", message: "private-canary" }, "state changed"],
  ] as const) {
    const { notice } = await sidebarDeleteFailure(jsonResponse(cleanupRemovalFailure(JSON.stringify(inner)), 400));
    assertEquals(notice.title, "Worker deletion rejected");
    assert(notice.message.includes(reason) && !notice.message.includes("private-canary"));
  }
  for (const message of [
    "worker_not_stopped", "{", '{"code":"other","code":"worker_removal_conflict","message":"x"}',
    JSON.stringify({ ...controlProblem("worker_not_stopped"), type: "urn:other" }),
    JSON.stringify({ code: "unknown", message: "worker_removal_conflict" }),
  ]) {
    const { notice } = await sidebarDeleteFailure(jsonResponse(cleanupRemovalFailure(message), 400));
    assertEquals(notice.title, "Worker deletion unconfirmed");
  }
});

Deno.test("Delete keeps a saved Archive outcome unconfirmed after reconciliation fails", async () => {
  const saved = "wro_" + "a".repeat(32);
  for (const [code, title] of [
    ["invalid_worker_remove", "Worker deletion rejected"],
    ["erased_removal_outcome_unknown", "Worker deletion unconfirmed"],
  ]) {
    const body = cleanupRemovalFailure(JSON.stringify({ code, message: "private-canary" }));
    const { notice } = await sidebarDeleteFailure(jsonResponse(body, 400), saved);
    assertEquals(notice.title, title);
    assert(!notice.message.includes("private-canary"));
    if (code === "erased_removal_outcome_unknown") {
      assert(notice.message.includes("Do not repeat deletion"));
      assert(!notice.message.includes("stopped before"));
    }
  }
});

Deno.test("Delete isolates unusable diagnostics but still bounds and correlates the result", async () => {
  const plan = parseRuntimeCleanupPlan(removalPlan(null));
  const target = { ...worker, worker_id: removalWorkerId };
  const result = { target_id: "target", action: "worker_delete", status: "deleted", message: "" };
  const diagnostic = { code: "remote_runtime_timeout", severity: "error", message: "private-canary" };
  const execute = (change: object, headers?: HeadersInit) => executeWorkerDeletion(
    "team", target, plan, plan.workers[0], (async () => Response.json({
      workspace_id: "team", runtime_id: worker.runtime_id, executed_at: plan.generated_at,
      results: [result], plan_after: plan, diagnostics: [diagnostic], ...change,
    }, { headers })) as typeof fetch,
  );
  assertEquals(await execute({}), { removed: true });
  for (const diagnostics of [undefined, null, Array(65).fill(diagnostic), [{ ...diagnostic, message: "x".repeat(4097) }]]) {
    const outcome = await execute({ diagnostics });
    assert(outcome.removed && outcome.planWarning?.includes("diagnostics"));
    assert(!JSON.stringify(outcome).includes("private-canary"));
  }
  for (const outcome of [
    await execute({ diagnostics: null, results: [{ ...result, message: "x".repeat(4097) }] }),
    await execute({ diagnostics: null, results: [{ ...result, target_id: "other" }] }),
    await execute({}, { "content-length": String(8 * 1024 * 1024 + 1) }),
  ]) assertEquals(deletionNotice(outcome).title, "Worker deletion unconfirmed");
});
