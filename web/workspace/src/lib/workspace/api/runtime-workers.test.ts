declare const Deno: {
  test(name: string, fn: () => void | Promise<void>): void;
};

import {
  parseRuntimeCleanupPlan,
  parseRuntimeWorkerLifecycleResult,
  RuntimeWorkerValidationError,
} from "./runtime-workers.ts";
import { runtimeControlJson } from "../failure/runtime-control.ts";

function assert(value: unknown, message: string): asserts value {
  if (!value) throw new Error(message);
}

function equal(actual: unknown, expected: unknown): void {
  assert(JSON.stringify(actual) === JSON.stringify(expected), "values differ");
}

function cleanupPlan(removalOperationId: unknown) {
  return {
    workspace_id: "workspace-a",
    runtime_id: "runtime-a",
    generated_at: "2026-12-09T00:00:00Z",
    digest: "plan-digest",
    workers: [{
      target_id: "worker-target",
      action: "worker_delete",
      worker_id: "W-1",
      runtime_worker_id: "worker-a",
      runtime_id: "runtime-a",
      reason: "Saved removal",
      pinned: false,
      retention_state: "normal",
      linked_workdir_ids: [],
      running_linked: false,
      removal_operation_id: removalOperationId,
    }],
    workdirs: [],
    diagnostics: [],
  };
}

Deno.test("cleanup plan retains the canonical removal operation or explicit null", () => {
  for (const operationId of [null, "saved-removal-operation"]) {
    equal(
      parseRuntimeCleanupPlan(cleanupPlan(operationId)).workers[0].removal_operation_id,
      operationId,
    );
  }
});

Deno.test("cleanup plan rejects absent, empty, oversized or non-string removal operation identity", () => {
  for (const operationId of [undefined, "", "x".repeat(4_097), 42, {}, false]) {
    // JSONを経由し、undefinedでは型付きDTOでなくwire fieldの欠落を検証する。
    const wire = JSON.parse(JSON.stringify(cleanupPlan(operationId)));
    try {
      parseRuntimeCleanupPlan(wire);
      throw new Error("expected validation error");
    } catch (error) {
      assert(error instanceof RuntimeWorkerValidationError, "invalid operation accepted");
      assert(error.message.includes("removal_operation_id"), "wrong field rejected");
    }
  }
});

function lifecycle() {
  return {
    state: "rejected",
    runtime_id: "runtime-a",
    worker_id: "worker-a",
    diagnostics: [],
    control: "execution_rejected",
    control_explanation: "The execution owner rejected the operation.",
  };
}

Deno.test("lifecycle HTTP JSON accepts and retains Rust command evidence without changing settlement", async () => {
  const commands = [
    {
      kind: "acknowledged",
      acknowledgement: {
        command_id: 42,
        command: "cancel",
        disposition: "invalid_state",
        state: {
          state_sequence: 5,
          last_command_id: 42,
          last_finished_submission_request_id: "submit-a",
          state: { kind: "idle" },
          flow: {
            kind: "observed",
            flow: {
              instance_id: "flow-a",
              definition_id: "builtin:example",
              definition_digest: "digest-a",
              definition_name: "example",
              current_state: "review",
              current_state_terminal: false,
              status: "active",
            },
          },
        },
      },
    },
    { kind: "not_delivered", command: "cancel", command_id: null },
    {
      kind: "unconfirmed", command: "cancel", command_id: 42,
      delivery: "enqueued", reason: "timed_out",
    },
    {
      kind: "unconfirmed", command: "cancel", command_id: null,
      delivery: "unknown", reason: "send_failed",
    },
  ];
  for (const command of commands) {
    const result = await runtimeControlJson(
      new Response(JSON.stringify({ ...lifecycle(), command }), {
        headers: { "content-type": "application/json" },
      }),
      parseRuntimeWorkerLifecycleResult,
    );
    equal(result.command, command);
    equal(result.state, "rejected");
    equal(result.control, "execution_rejected");
    equal(result.commandEvidenceUnavailable, undefined);
  }
});

Deno.test("lifecycle command absence and unknown observation never fabricate acknowledgement or no Flow", () => {
  const absent = parseRuntimeWorkerLifecycleResult(lifecycle());
  assert(!Object.hasOwn(absent, "command"), "command fabricated");
  equal(parseRuntimeWorkerLifecycleResult({ ...lifecycle(), command: null }).command, null);
  const unissuedId = parseRuntimeWorkerLifecycleResult({
    ...lifecycle(), command: { kind: "not_delivered", command: "cancel" },
  });
  equal(unissuedId.command, { kind: "not_delivered", command: "cancel", command_id: null });
  const result = parseRuntimeWorkerLifecycleResult({
    ...lifecycle(),
    state: "accepted",
    command: {
      kind: "acknowledged",
      acknowledgement: {
        command_id: 0,
        command: "compact",
        disposition: "accepted",
        state: {
          state_sequence: 0,
          last_command_id: 0,
          state: { kind: "busy", state: { kind: "maintenance", state: "compacting" } },
        },
      },
    },
  });
  assert(result.command?.kind === "acknowledged", "acknowledgement lost");
  equal(result.command.acknowledgement.state.flow, { kind: "unavailable" });
  equal(result.command.acknowledgement.state.state, {
    kind: "busy", state: { kind: "maintenance", state: "compacting" },
  });
  equal(result.state, "accepted");
});

Deno.test("invalid optional command evidence cannot erase lifecycle state, replay or owner-selected cause", () => {
  for (const command of [
    "secret-session-body", {}, { kind: "future_command_result" },
    { kind: "not_delivered", command: "cancel", command_id: Number.MAX_SAFE_INTEGER + 1 },
    { kind: "unconfirmed", command: "cancel", command_id: 1, delivery: "unknown", reason: "future" },
    { kind: "not_delivered", command: "cancel", private_context: { token: "secret-session-body" } },
    {
      kind: "acknowledged",
      acknowledgement: {
        command_id: 42, command: "cancel", disposition: "accepted",
        state: { state_sequence: 1, last_command_id: 42, state: { kind: "idle" }, flow: { kind: "none", raw_session: "secret-session-body" } },
      },
    },
  ]) {
    const result = parseRuntimeWorkerLifecycleResult({ ...lifecycle(), replayed: true, command });
    equal(result.state, "rejected");
    equal(result.control, "execution_rejected");
    equal(result.replayed, true);
    equal(result.commandEvidenceUnavailable, true);
    assert(!Object.hasOwn(result, "command"), "invalid evidence forwarded");
    assert(!JSON.stringify(result).includes("secret-session-body"), "sensitive context retained");
  }
  try {
    parseRuntimeWorkerLifecycleResult({ ...lifecycle(), private_context: "secret-session-body" });
    throw new Error("expected validation error");
  } catch (error) {
    assert(error instanceof RuntimeWorkerValidationError, "outer contract weakened");
    assert(!error.message.includes("secret-session-body"), "raw field value disclosed");
  }
});

Deno.test("lifecycle control is not inferred from command rejection or diagnostic strings", () => {
  const result = parseRuntimeWorkerLifecycleResult({
    state: "rejected", runtime_id: "runtime-a", worker_id: "worker-a",
    diagnostics: [{ code: "command_invalid_state", severity: "error", message: "HTTP 409: idle" }],
    command: {
      kind: "acknowledged",
      acknowledgement: {
        command_id: 42, command: "cancel", disposition: "invalid_state",
        state: { state_sequence: 1, last_command_id: 42, state: { kind: "idle" }, flow: { kind: "none" } },
      },
    },
  });
  equal(result.control, undefined);
  equal(result.state, "rejected");
  assert(result.command?.kind === "acknowledged", "admission evidence lost");
  equal(result.command.acknowledgement.disposition, "invalid_state");
});
