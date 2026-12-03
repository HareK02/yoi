declare const Deno: { test(name: string, fn: () => void | Promise<void>): void };
import { deepStrictEqual, strictEqual, throws, rejects, match, doesNotMatch } from "node:assert/strict";
import {
  beginCancelAttempt,
  canStartNewCancellation,
  failCancelAttempt,
  settleCancelAttempt,
  CANCEL_RESULT_MAX_BYTES,
  cancelFailureMessage,
  cancelOperationPath,
  cancelRequestInit,
  cancelResultMessage,
  cancelTargetKey,
  createCancelOperation,
  parseCancelResult,
  readCancelObservationToken,
  readCancelResult,
} from "./cancel-operation.ts";

import { runtimeControlHttpError } from "../failure/runtime-control.ts";
import { controlProblem, controlProblemResponse } from "../failure/runtime-control.test-fixtures.ts";

const target = { workspaceId: "workspace/a", runtimeId: "runtime b", workerId: "worker/c" };
const requestId = "stable-public-request";
const receipt = (outcome: unknown, replayed = false) => ({ request_id: requestId, replayed, outcome });
const command = (disposition: string) => ({
  kind: "acknowledged", acknowledgement: {
    command: "cancel", command_id: 17, disposition,
    state: { state_sequence: 9, last_command_id: 17, state: { kind: "idle" }, flow: { kind: "unavailable" } },
  },
});

Deno.test("Cancel and outcome lookup retain exact caller identity, fence and body", () => {
  const operation = createCancelOperation(target, " exact observation ", requestId);
  strictEqual(operation.targetKey, cancelTargetKey(target));
  strictEqual(cancelOperationPath(operation, false), "/api/w/workspace%2Fa/runtimes/runtime%20b/workers/worker%2Fc/cancel");
  strictEqual(cancelOperationPath(operation, true), `${operation.path}/outcome`);
  const first = cancelRequestInit(operation);
  const query = cancelRequestInit(operation);
  strictEqual(first.body, query.body);
  strictEqual(query.method, "POST");
  deepStrictEqual(JSON.parse(String(query.body)), {
    request_id: requestId, expected_observation_token: " exact observation ", reason: null,
  });
  strictEqual(operation.request.expected_observation_token, " exact observation ");
  throws(() => createCancelOperation(target, "", requestId));
  throws(() => createCancelOperation(target, "observation", "\n"));
  throws(() => createCancelOperation(target, "observation", "x".repeat(513)));
  throws(() => createCancelOperation(target, "observation", "unicode\u0085control"));
  throws(() => createCancelOperation(target, "unicode\u009fcontrol", requestId));
});

Deno.test("known refusal keeps concrete cause, stage and absent command without inventing an ID", () => {
  const parsed = parseCancelResult(receipt({ state: "rejected", cause: "execution_unavailable", stage: "execution_lookup", command: null }), requestId);
  strictEqual(parsed.command, null);
  match(cancelResultMessage(parsed), /execution_unavailable at execution_lookup/);
  match(cancelResultMessage(parsed), /No command evidence/);
});

Deno.test("acknowledged refusal and unconfirmed admission remain distinct", () => {
  const rejected = parseCancelResult(receipt({
    state: "rejected", cause: "command_invalid_state", stage: "controller_admission",
    command: command("invalid_state"),
  }), requestId);
  match(cancelResultMessage(rejected), /Command 17: invalid_state/);
  const unconfirmed = parseCancelResult(receipt({
    state: "unconfirmed", cause: "command_acknowledgement_timed_out", stage: "command_observation",
    command: { kind: "unconfirmed", command: "cancel", command_id: 19, delivery: "enqueued", reason: "timed_out" },
  }, true), requestId);
  match(cancelResultMessage(unconfirmed), /command_acknowledgement_timed_out at command_observation/);
  match(cancelResultMessage(unconfirmed), /Saved result/);
  match(cancelResultMessage(unconfirmed), /do not send a fresh cancellation/);
});

Deno.test("accepted receipt is only admission evidence; lookup miss is not no effect", () => {
  match(cancelResultMessage(parseCancelResult(receipt({ state: "accepted", command: command("accepted") }), requestId)), /Actual turn termination, Session cleanup and Ticket release are not established/);
  match(cancelResultMessage(parseCancelResult(receipt({ state: "already_stopped" }), requestId)), /No Cancel command was issued/);
  match(cancelResultMessage(parseCancelResult(receipt({ state: "not_found" }), requestId)), /not proof of no effect/);
});

Deno.test("decoder rejects mismatched identity and unsupported evidence, never displays raw prose", () => {
  throws(() => parseCancelResult(receipt({ state: "accepted", command: null }), "other-request"));
  throws(() => parseCancelResult(receipt({ state: "completed" }), requestId));
  throws(() => parseCancelResult(receipt({ state: "rejected", cause: "private-body-canary", stage: "admission", command: null }), requestId));
  throws(() => parseCancelResult(receipt({ state: "rejected", cause: "execution_unavailable", stage: "private-stage-canary", command: null }), requestId));
  throws(() => parseCancelResult(receipt({ state: "accepted", command: { kind: "not_delivered", command: "stop", command_id: null } }), requestId));
  throws(() => parseCancelResult(receipt({ state: "accepted", command: null, detail: "private-body-canary" }), requestId));
  throws(() => parseCancelResult(receipt({ state: "accepted", command: null }), requestId));
  throws(() => parseCancelResult(receipt({ state: "rejected", cause: "command_acknowledgement_timed_out", stage: "command_observation", command: null }), requestId));
  doesNotMatch(cancelFailureMessage(new Error("private-body-canary")), /private-body-canary/);
});

Deno.test("unrelated acknowledgement remains evidence, never Cancel admission", () => {
  const unrelated = command("accepted");
  unrelated.acknowledgement.command = "compact";
  const parsed = parseCancelResult(receipt({
    state: "unconfirmed", cause: "result_unavailable", stage: "command_observation", command: unrelated,
  }, true), requestId);
  strictEqual(parsed.state, "unconfirmed");
  strictEqual(parsed.command?.command, "compact");
  match(cancelResultMessage(parsed), /compact, not Cancel evidence/);
  match(cancelResultMessage(parsed), /effects remain unconfirmed/);
  for (const state of ["accepted", "rejected"]) {
    throws(() => parseCancelResult(receipt(state === "accepted" ? { state, command: unrelated } : {
      state, cause: "execution_rejected", stage: "command_observation", command: unrelated,
    }), requestId));
  }
  throws(() => parseCancelResult(receipt({ state: "not_found" }, true), requestId));
  throws(() => parseCancelResult(receipt({
    state: "unconfirmed", cause: "result_unavailable", stage: "command_observation", command: command("invalid_state"),
  }), requestId));
});

Deno.test("known admission survives failed recording and a weaker canonical lookup", () => {
  const operation = createCancelOperation(target, "observed", requestId);
  for (const state of ["accepted", "rejected"]) {
    const outcome = state === "accepted" ? { state, command: command("accepted") } : {
      state, cause: "command_invalid_state", stage: "controller_admission", command: command("invalid_state"),
    };
    const result = parseCancelResult({ ...receipt(outcome), recording_failure: "persistence_failed" }, requestId);
    const observed = settleCancelAttempt(beginCancelAttempt(operation, null, false), result);
    match(observed.message, /not a saved receipt/);
    const queried = settleCancelAttempt(beginCancelAttempt(operation, observed, true), parseCancelResult(receipt({
      state: "unconfirmed", cause: "result_unavailable", stage: "admission", command: null,
    }, true), requestId));
    strictEqual(queried.result, result);
    strictEqual(queried.result?.state, state);
    match(queried.message, /Latest lookup has no retained admission evidence/);
    const failedLookup = failCancelAttempt(beginCancelAttempt(operation, observed, true), new Error("lost lookup"), true);
    strictEqual(failedLookup.result, result);
    match(failedLookup.message, /not a saved receipt/);
    match(failedLookup.message, /Latest lookup failed/);
    throws(() => parseCancelResult({ ...receipt(outcome, true), recording_failure: "persistence_failed" }, requestId));
  }
});

Deno.test("typed stale fence refusal allows only explicit fresh cancellation and retains original lookup input", async () => {
  const operation = createCancelOperation(target, "old-fence", requestId);
  const error = await runtimeControlHttpError(controlProblemResponse(controlProblem("cancel_observation_stale")));
  const refused = failCancelAttempt(beginCancelAttempt(operation, null, false), error, false);
  strictEqual(refused.preAdmissionRefusal, "cancel_observation_stale");
  strictEqual(canStartNewCancellation(refused), true);
  const lookup = beginCancelAttempt(operation, refused, true);
  strictEqual(lookup.operation.body, operation.body);
  const missing = settleCancelAttempt(lookup, parseCancelResult(receipt({ state: "not_found" }), requestId));
  strictEqual(canStartNewCancellation(missing), true);
  strictEqual(missing.preAdmissionRefusal, "cancel_observation_stale");
  strictEqual(missing.operation, operation);
  // The next operation is constructed only by an explicit later user action.
  const fresh = createCancelOperation(target, "fresh-fence", "explicit-new-request");
  strictEqual(fresh.request.expected_observation_token, "fresh-fence");
  strictEqual(missing.operation.request.expected_observation_token, "old-fence");
  for (const unknown of [new Error("409 Conflict"), await runtimeControlHttpError(controlProblemResponse(controlProblem())),
    await runtimeControlHttpError(new Response("invalid", { status: 409 }))]) {
    strictEqual(canStartNewCancellation(failCancelAttempt(beginCancelAttempt(operation, null, false), unknown, false)), false);
  }
  strictEqual(canStartNewCancellation(settleCancelAttempt(beginCancelAttempt(operation, null, true), parseCancelResult(receipt({ state: "not_found" }), requestId))), false);
  strictEqual(canStartNewCancellation(failCancelAttempt(beginCancelAttempt(operation, null, true), error, true)), false);
});

Deno.test("HTTP readers enforce bounded decode and preserve the current observation token", async () => {
  strictEqual(await readCancelObservationToken(new Response(JSON.stringify({ restore_observation_token: "observed" }))), "observed");
  await rejects(() => readCancelObservationToken(new Response("{}")));
  const accepted = await readCancelResult(new Response(JSON.stringify(receipt({ state: "accepted", command: command("accepted") }))), requestId);
  strictEqual(accepted.state, "accepted");
  await rejects(() => readCancelResult(new Response("x".repeat(CANCEL_RESULT_MAX_BYTES + 1)), requestId));
  await rejects(() => readCancelResult(new Response("not JSON"), requestId));
  await rejects(() => readCancelResult(new Response(JSON.stringify({ private: "not a result" }), { status: 502 }), requestId));
});
