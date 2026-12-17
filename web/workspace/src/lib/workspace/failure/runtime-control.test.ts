declare const Deno: {
  test(name: string, fn: () => void | Promise<void>): void;
};

import { FAILURE_LIMITS } from "#lib/generated/error-contract.ts";
import {
  decodeRuntimeControl,
  RuntimeControlHttpError,
  runtimeControlHttpError,
  runtimeControlJson,
} from "./runtime-control.ts";
import { decodeProblem } from "./receive.ts";
import {
  controlProblem,
  removalConflictProblem,
  removalStoreProblem,
  detachStoreProblem,
} from "./runtime-control.test-fixtures.ts";

function assert(value: unknown, message: string): asserts value {
  if (!value) throw new Error(message);
}

function equal(actual: unknown, expected: unknown): void {
  assert(JSON.stringify(actual) === JSON.stringify(expected), "values differ");
}

function problem(details: unknown, reason = "execution_rejected", category = "conflict") {
  const base = controlProblem(reason);
  return { ...base, yoi_failure: { ...base.yoi_failure, category, details } };
}

function decode(value: unknown, status = 409) {
  return decodeProblem(JSON.stringify(value), status, "application/problem+json", decodeRuntimeControl);
}

function acknowledged(disposition = "invalid_state", state: unknown = { kind: "idle" }) {
  return {
    kind: "acknowledged",
    acknowledgement: {
      command_id: 42,
      command: "cancel",
      disposition,
      state: {
        state_sequence: 7,
        last_command_id: 42,
        state,
        flow: { kind: "unavailable" },
      },
    },
  };
}

Deno.test("Runtime Problem decoding retains command admission and uncertain delivery without deriving a cause", () => {
  const evidence = [
    acknowledged(),
    acknowledged("accepted", { kind: "busy", state: { kind: "run", state: "cancelling" } }),
    acknowledged("conflict"),
    acknowledged("stale_command_id"),
    { kind: "not_delivered", command: "cancel", command_id: null },
    ...["timed_out", "lagged", "closed", "send_failed"].map((reason) => ({
      kind: "unconfirmed", command: "cancel", command_id: 42, delivery: "unknown", reason,
    })),
    { kind: "unconfirmed", command: "compact", command_id: 42, delivery: "enqueued", reason: "timed_out" },
  ];
  for (const command of evidence) {
    const details = { cause: "execution_rejected", command };
    const receipt = decode(problem(details));
    assert(receipt.kind === "problem", "evidence-bearing failure rejected");
    equal(receipt.problem.yoi_failure.details, details);
    equal(receipt.problem.yoi_failure.reason, "execution_rejected");
  }
});

Deno.test("Runtime Problem decoding supports both owner cause-only and optional command details", () => {
  for (const details of ["execution_rejected", { cause: "execution_rejected" }, { cause: "execution_rejected", command: null }]) {
    const receipt = decode(problem(details));
    assert(receipt.kind === "problem", "cause-only contract lost");
    equal(receipt.problem.yoi_failure.details, details);
  }
});

Deno.test("Controller causes use the owner category independently of HTTP status and wording", () => {
  for (const [reason, category] of [
    ["command_invalid_state", "conflict"],
    ["command_id_stale", "conflict"],
    ["command_conflict", "conflict"],
    ["command_acknowledgement_timed_out", "unknown"],
    ["command_send_failed", "unknown"],
    ["spawn_workdir_missing", "invalid_input"],
    ["self_removal_forbidden", "conflict"],
    ["removal_held", "conflict"],
    ["removal_ticket_claim_pending", "conflict"],
    ["removal_blocked", "conflict"],
    ["worker_not_stopped", "conflict"],
  ]) {
    const value = problem({ cause: reason }, reason, category);
    const receipt = decode(value);
    assert(receipt.kind === "problem", "owner cause unsupported");
    equal(receipt.problem.yoi_failure.reason, reason);
    equal(decode({ ...value, yoi_failure: { ...value.yoi_failure, category: "internal" } }).kind, "invalid");
  }
  const misleading = problem({ cause: "result_unavailable" }, "result_unavailable", "unknown");
  misleading.detail = misleading.yoi_failure.explanation = "The command was rejected (HTTP 409).";
  const receipt = decode(misleading);
  assert(receipt.kind === "problem", "typed unknown lost");
  equal(receipt.problem.yoi_failure.reason, "result_unavailable");
  equal(receipt.problem.yoi_failure.category, "unknown");
});

Deno.test("Runtime Problem decoding rejects malformed or unbounded command evidence and incoherent details", () => {
  const ack = acknowledged();
  const badCommands: unknown[] = [
    "secret-session-body", [], {}, { kind: "completed" },
    { kind: "not_delivered", command: "future" },
    { kind: "not_delivered", command: "cancel", command_id: -1 },
    { kind: "not_delivered", command: "cancel", command_id: 1.5 },
    { kind: "not_delivered", command: "cancel", command_id: Number.MAX_SAFE_INTEGER + 1 },
    { kind: "unconfirmed", command: "cancel", delivery: "sent", reason: "timed_out" },
    { kind: "unconfirmed", command: "cancel", delivery: "unknown", reason: "rejected" },
    { ...ack, private_context: "/private/provider-handle" },
    { ...ack, acknowledgement: { ...ack.acknowledgement, disposition: "completed" } },
    { ...ack, acknowledgement: { ...ack.acknowledgement, command_id: "42" } },
    { ...ack, acknowledgement: { ...ack.acknowledgement, state: { ...ack.acknowledgement.state, state_sequence: -1 } } },
    { ...ack, acknowledgement: { ...ack.acknowledgement, state: { ...ack.acknowledgement.state, last_finished_submission_request_id: "x".repeat(4097) } } },
    { ...ack, acknowledgement: { ...ack.acknowledgement, state: { ...ack.acknowledgement.state, state: { kind: "stopped" } } } },
    { ...ack, acknowledgement: { ...ack.acknowledgement, state: { ...ack.acknowledgement.state, flow: { kind: "observed", flow: { raw_session: "secret-session-body" } } } } },
  ];
  for (const command of badCommands) {
    equal(decode(problem({ cause: "execution_rejected", command })).kind, "invalid");
  }
  for (const details of [
    null, [], { command: acknowledged() },
    { cause: "worker_missing", command: acknowledged() },
    { cause: "execution_rejected", context: { token: "secret" } },
  ]) equal(decode(problem(details)).kind, "invalid");
  equal(decode(problem({ cause: "future_cause" }, "future_cause")).kind, "unsupported");
  const value = problem({ cause: "execution_rejected", command: acknowledged() });
  equal(decode({ ...value, yoi_failure: { ...value.yoi_failure, details_version: 2 } }).kind, "unsupported");
  equal(decode({ ...value, status: 503 }).kind, "invalid");
  equal(decode({ ...value, detail: "x".repeat(FAILURE_LIMITS.bytes + 1) }).kind, "too_large");
  const text = JSON.stringify(value).replace('"command_id":42', '"command_id":42,"command_id":43');
  equal(decodeProblem(text, 409, "application/problem+json", decodeRuntimeControl).kind, "invalid");
});

Deno.test("Runtime HTTP uncertainty retains known submission acceptance without claiming execution", async () => {
  for (const outcome of [{ stage: "accepted" }, { stage: "input_committed" }, { stage: "failed_before_commit", reason: "persistence" }]) {
    const submission = {
      submission_request_id: " original\n\u0000request ", submission_id: "durable-input",
      disposition: "started", outcome,
    };
    const details = { cause: "result_unavailable", submission };
    try {
      await runtimeControlJson(new Response(JSON.stringify(problem(details, "result_unavailable", "unknown")), {
        status: 409, headers: { "content-type": "application/problem+json" },
      }), () => { throw new Error("success parser reached"); });
      throw new Error("expected uncertain operation");
    } catch (error) {
      assert(error instanceof RuntimeControlHttpError, "typed HTTP error missing");
      assert(error.receipt.kind === "problem", "accepted receipt lost");
      equal(error.receipt.problem.yoi_failure.details, details);
      equal(error.receipt.problem.yoi_failure.category, "unknown");
    }
  }
  for (const submission of [undefined, null]) {
    const details = { cause: "result_unavailable", ...(submission === undefined ? {} : { submission }) };
    const receipt = decode(problem(details, "result_unavailable", "unknown"));
    assert(receipt.kind === "problem", "admission unknown rejected");
    equal(receipt.problem.yoi_failure.details, details);
  }
});

Deno.test("Runtime Problem decoding rejects malformed submission receipts and private extensions", () => {
  const receipt = {
    submission_request_id: "input-request", submission_id: "durable-input",
    disposition: "started", outcome: { stage: "accepted" },
  };
  for (const submission of [
    {}, { ...receipt, submission_id: "" },
    { ...receipt, submission_request_id: "x".repeat(513) },
    { ...receipt, submission_id: "界".repeat(171) },
    { ...receipt, disposition: "completed" },
    { ...receipt, outcome: { stage: "completed" } },
    { ...receipt, outcome: { stage: "failed_before_commit", reason: "provider-secret" } },
    { ...receipt, outcome: { stage: "accepted", body: "private-input" } },
    { ...receipt, body: "private-input" },
  ]) {
    equal(decode(problem({ cause: "execution_rejected", submission })).kind, "invalid");
  }
});

Deno.test("Runtime HTTP error retains typed details but never forwards unknown raw fields into its notice", async () => {
  const command = acknowledged();
  const value = {
    ...problem({ cause: "execution_rejected", command }),
    private_context: { token: "secret-session-body", path: "/private/provider-handle" },
  };
  try {
    await runtimeControlJson(new Response(JSON.stringify(value), {
      status: 409, headers: { "content-type": "application/problem+json" },
    }), () => { throw new Error("success parser reached"); });
    throw new Error("expected error");
  } catch (error) {
    assert(error instanceof RuntimeControlHttpError, "typed HTTP error missing");
    assert(error.receipt.kind === "problem", "typed receipt lost");
    equal(error.receipt.problem.yoi_failure.details, { cause: "execution_rejected", command });
    assert(!JSON.stringify(error).includes("secret-session-body"), "raw extension forwarded");
    assert(!JSON.stringify(error.notice).includes("provider-handle"), "raw context displayed");
  }
  try {
    await runtimeControlJson(new Response("secret-session-body: command_invalid_state", {
      status: 409, headers: { "content-type": "text/plain" },
    }), (value) => value);
    throw new Error("expected error");
  } catch (error) {
    assert(error instanceof RuntimeControlHttpError, "typed fallback missing");
    equal(error.receipt.kind, "http");
    assert(!error.message.includes("secret-session-body"), "raw body displayed");
    assert(!error.message.includes("command_invalid_state"), "cause inferred from body");
  }
});

Deno.test("managed Workdir conflicts preserve each removal stage and target with or without a legacy reference", async () => {
  for (const stage of ["prepare", "detach", "metadata_commit"] as const) {
    for (const legacy of [false, true]) {
      const value = removalConflictProblem(stage, legacy);
      const error = await runtimeControlHttpError(Response.json(value, {
        status: 409,
        headers: { "content-type": "application/problem+json" },
      }));
      assert(error.receipt.kind === "problem", stage);
      equal(error.receipt.problem.yoi_failure, value.yoi_failure);
      equal(error.message, value.detail);
      assert(
        error.notice.details.some(({ value }) =>
          value === "worker_remove / " + stage
        ),
        stage,
      );
      equal(
        error.notice.details.some(({ value: ref }) =>
          ref === value.yoi_failure.context.correlation
        ),
        legacy,
      );
    }
  }
});

Deno.test("invalid removal context never discloses the explanation or implies an outcome", async () => {
  const value = removalConflictProblem("prepare");
  const failure = value.yoi_failure;
  const context = failure.context;
  const [removal, target] = context.operations;
  for (const patch of [
    { operations: [removal] },
    { operations: [target, removal] },
    { operations: [removal, target, target] },
    { operations: [{ ...removal, stage: "completed" }, target] },
    { operations: [{ ...removal, operation_ref: "wro_" + "A".repeat(32) }, target] },
    { operations: [{ ...removal, operation_ref: removal.operation_ref.slice(0, -1) }, target] },
    { operations: [removal, { ...target, stage: "unknown" }] },
    { operations: [removal, { ...target, operation_ref: target.operation_ref.toUpperCase() }] },
    { operations: [removal, { ...target, operation_ref: target.operation_ref.replace("-7", "-4") }] },
    { operations: [removal, { ...target, binding: "private" }] },
    { correlation: "not-a-uuid" },
    { correlation: context.correlation?.replace("-8", "-c") },
    { diagnostics: [{ code: "private", explanation: "private" }] },
    { supplementary_omitted: true },
    { internal: "private" },
  ]) {
    const problem = { ...value, yoi_failure: { ...failure, context: { ...context, ...patch } } };
    const error = await runtimeControlHttpError(Response.json(problem, {
      status: 409,
      headers: { "content-type": "application/problem+json" },
    }));
    equal(error.receipt.kind, "invalid");
    assert(error.message.includes("not been confirmed"), "result not protected");
    assert(!error.message.includes("WorkerWorkdirStatus"), "invalid evidence was displayed");
    equal(error.notice.details, []);
  }
});

Deno.test("removal conflict and store failure require coherent HTTP status, category and cause-only details", () => {
  const conflict = removalConflictProblem("prepare");
  const store = removalStoreProblem();
  for (const value of [conflict, store]) {
    const failure = value.yoi_failure;
    const other = value === conflict ? store : conflict;
    equal(decode(value, value.status).kind, "problem");
    equal(decode({ ...value, status: other.status }, other.status).kind, "invalid");
    for (const patch of [
      { category: other.yoi_failure.category },
      { details: other.yoi_failure.reason },
      { details: { cause: failure.reason } },
      { context: other.yoi_failure.context },
    ]) {
      equal(decode({ ...value, yoi_failure: { ...failure, ...patch } }, value.status).kind, "invalid");
    }
  }
});

Deno.test("detach storage failure identifies a saved plan only for the selected target", async () => {
  const value = detachStoreProblem();
  const [plan, target] = value.yoi_failure.context.operations;
  const receive = (runtime_worker_id: string, removal_operation_id: string) =>
    runtimeControlHttpError(Response.json(value, {
      status: 503,
      headers: { "content-type": "application/problem+json" },
    }), { runtime_worker_id, removal_operation_id });
  const error = await receive(target.operation_ref, plan.operation_ref);
  equal(error.receipt.kind, "problem");
  equal(error.message, value.detail);
  equal((await receive("other", plan.operation_ref)).receipt.kind, "invalid");
  equal((await receive(target.operation_ref, "other")).receipt.kind, "invalid");
});
