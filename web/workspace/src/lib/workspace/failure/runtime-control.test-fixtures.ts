import type { RestoreStartupEvidence } from "../api/runtime-workers.ts";

export function startupObservations(): RestoreStartupEvidence {
  return {
    primary: JSON.stringify({
      ...controlProblem().yoi_failure,
      domain: "session_registration",
      reason: "permission_denied",
      category: "authorization",
      details: {
        reason: "permission_denied",
        principal: "subject",
        required_operation: "session.record",
      },
      explanation: "Session registration permission denied.",
    }),
    secondary: [
      { kind: "projection_unavailable", phase: "metadata_save" },
      { kind: "cleanup", failure: "workdir" },
      {
        kind: "persistence",
        phase: "runtime_snapshot_save",
        outcome: "outcome_unknown",
      },
    ],
    resources: {
      resources: "worker_startup",
      cleanup: { failed: "workdir" },
      durable_effects_possible: true,
    },
    persistence: "outcome_unknown",
    io_kind: "permission_denied",
  };
}

export function controlProblem(
  reason = "execution_rejected",
  explanation = "The execution owner rejected the operation.",
  status = 409,
) {
  return {
    type: "urn:yoi:problem:runtime-control",
    instance: "",
    title: "Runtime control failed",
    status,
    detail: explanation,
    yoi_failure: {
      version: 1,
      required_extensions: [],
      domain: "runtime_control",
      reason,
      category: "conflict",
      details_version: 1,
      details: reason,
      explanation,
      context: {
        operations: [],
        causes: [],
        diagnostics: [],
        correlation: null,
        supplementary_omitted: false,
      },
    },
  };
}
export function controlProblemResponse(problem = controlProblem()) {
  return new Response(JSON.stringify(problem), {
    status: problem.status,
    headers: { "content-type": "application/problem+json" },
  });
}

export function removalLookupProblem() {
  const correlation = "01900000-0000-7000-8000-000000000001";
  const explanation = `Worker removal target lookup: The Runtime did not find the requested Worker. No removal outcome is confirmed. Check the saved removal in the cleanup plan before retrying. Support reference: ${correlation}.`;
  const problem = controlProblem("worker_missing", explanation, 404);
  return {
    ...problem,
    yoi_failure: {
      ...problem.yoi_failure,
      category: "dependency",
      context: {
        ...problem.yoi_failure.context,
        operations: [{ operation: "worker_remove", stage: "target_lookup", operation_ref: null }],
        correlation,
      },
    },
  };
}

export const removalWorkerId = "01900000-0000-7000-8000-000000000abc";

export function removalConflictProblem(
  stage: "prepare" | "detach" | "metadata_commit",
  legacyReference = true,
) {
  const correlation = legacyReference ? "01900000-0000-7000-8000-000000000def" : null;
  const operation = "wro_0123456789abcdef0123456789abcdef";
  const evidence = {
    prepare: "The removal plan was saved. This attempt stopped before retention execution.",
    detach: "This attempt reached detach. Sessions may already have closed.",
    metadata_commit: "The Runtime result was received. The Backend metadata commit is not confirmed.",
  }[stage];
  const problem = controlProblem(
    "removal_managed_workdir_conflict",
    `Worker removal conflicts with a managed Workdir attachment change. ${evidence} Check WorkerWorkdirStatus with target Worker ${removalWorkerId} and removal_operation_id ${operation}. Do not resend the removal.` +
      (correlation === null ? "" : ` Support reference: ${correlation}.`),
  );
  return {
    ...problem,
    yoi_failure: {
      ...problem.yoi_failure,
      context: {
        ...problem.yoi_failure.context,
        operations: [
          { operation: "worker_remove", stage, operation_ref: operation },
          { operation: "worker_target", stage: "identified", operation_ref: removalWorkerId },
        ],
        correlation,
      },
    },
  };
}

export function removalStoreProblem() {
  const problem = controlProblem(
    "removal_store_unavailable",
    "The Worker removal store is unavailable. This does not establish which removal steps ran or whether removal completed.",
    503,
  );
  problem.yoi_failure.category = "dependency";
  return problem;
}

export function detachStoreProblem() {
  const { context } = removalConflictProblem("detach").yoi_failure;
  const operation = context.operations[0].operation_ref;
  const problem = controlProblem(
    "removal_store_unavailable",
    `The removal plan was saved. The store failed during detach. Sessions may have closed. Attachment release and removal completion are unconfirmed. Check WorkerWorkdirStatus with target Worker ${removalWorkerId} and removal_operation_id ${operation}. Do not resend the removal. Support reference: ${context.correlation}.`,
    503,
  );
  return { ...problem, yoi_failure: { ...problem.yoi_failure, category: "dependency", context } };
}

export function cleanupConflict(code = "workspace_cleanup_plan_stale") {
  return {
    error: "Conflict",
    message: `${code}: private-canary`,
    diagnostics: [{ code, severity: "error", message: "private-canary" }],
  };
}

export function cleanupRemovalFailure(message: string) {
  const code = "workspace_cleanup_worker_removal_rejected";
  return {
    error: "Bad Request",
    message: code + ": " + message,
    diagnostics: [{ code, severity: "error", message }],
  };
}

export const deletionCases = [
  { scenario: "inventory", title: "Worker deletion rejected", message: "This attempt stopped before deletion. Retention inventory could not be loaded." },
  { scenario: "running", title: "Worker deletion rejected", message: "This attempt stopped before deletion. The Worker was not stopped." },
  { scenario: "retention", title: "Worker deletion unconfirmed", message: "Do not repeat deletion." },
  { scenario: "bad-control", title: "Worker deletion unconfirmed", message: "Do not repeat deletion." },
  { scenario: "stale", title: "Worker deletion rejected", message: "Deletion did not start. The cleanup plan changed." },
  { scenario: "unreadable", title: "Worker deletion unconfirmed", message: "Do not repeat deletion." },
  { scenario: "marker", title: "Worker deleted", message: "Worker deleted", warning: "Runtime state was unavailable" },
  { scenario: "oversized", title: "Worker deleted", message: "Worker deleted", warning: "could not be refreshed" },
] as const;

export function deletionResponse(
  scenario: typeof deletionCases[number]["scenario"],
  plan: { workspace_id: string; runtime_id: string; generated_at: string; workers: { target_id: string }[] },
) {
  if (scenario === "inventory") {
    const inner = { code: "retention_inventory_unavailable", message: "private-canary" };
    return Response.json(cleanupRemovalFailure(JSON.stringify(inner)), { status: 400 });
  }
  if (scenario === "running" || scenario === "bad-control" || scenario === "retention") {
    const inner = scenario === "retention"
      ? { code: "runtime_retention_failed", message: "worker_not_stopped private-canary" }
      : controlProblem("worker_not_stopped", "private-canary", scenario === "running" ? 409 : 503);
    return Response.json(cleanupRemovalFailure(JSON.stringify(inner)), { status: 400 });
  }
  if (scenario === "stale") {
    return Response.json(cleanupConflict(), { status: 409, headers: { "content-type": "application/json; charset=utf-8" } });
  }
  if (scenario === "unreadable") return new Response("private-canary", { status: 502 });
  const diagnostics = [
    { code: "workspace_cleanup_runtime_observation_unavailable", severity: "warning", message: "private-canary" },
    { code: "remote_runtime_timeout", severity: "error", message: scenario === "oversized" ? "x".repeat(4097) : "private-canary" },
  ];
  return Response.json({
    workspace_id: plan.workspace_id,
    runtime_id: plan.runtime_id,
    executed_at: plan.generated_at,
    results: [{ target_id: plan.workers[0].target_id, action: "worker_delete", status: "deleted", message: "" }],
    plan_after: { ...plan, workers: [], diagnostics },
    diagnostics,
  });
}
