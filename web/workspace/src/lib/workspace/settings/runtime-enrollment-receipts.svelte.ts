import { SvelteMap, SvelteSet } from "svelte/reactivity";
import type { RuntimeEnrollmentDecisionConflict } from "../api/runtime-enrollments.ts";

type Approval = { runtimeId: string; binding: string; settledAt: number };
type DecisionReservation = { enrollmentId: string; runtimeId: string };
type TerminalOutcome =
  | { kind: "requested_state"; state: "approved"; notice: string; approval: Approval | null }
  | { kind: "requested_state"; state: "rejected"; notice: string; approval: null }
  | { kind: "already_terminal"; state: "approved" | "rejected" | "expired"; notice: string; approval: null };
type DecisionFailure =
  | { kind: "conflict"; code: RuntimeEnrollmentDecisionConflict["code"] }
  | { kind: "unknown" };
export type EnrollmentReceipt = DecisionReservation & (TerminalOutcome |
  (Extract<DecisionFailure, { kind: "conflict" }> & { approval: null }) |
  { kind: "unknown"; pendingObservation: "unread" | "present" | "absent"; approval: null });

export function enrollmentReceipts() {
  const settled = new SvelteSet<string>();
  const approvals = new SvelteMap<string, Approval>();
  let last = $state.raw<EnrollmentReceipt | null>(null);
  let active = $state.raw<DecisionReservation | null>(null);
  // A fresh list can reopen review without erasing the last decision outcome.
  let refreshRequired = $state(false);
  // Identity of the currently eligible read window; never sent or persisted.
  let readBarrier = $state.raw<object>({});
  return {
    get last() { return last; },
    get active() { return active; },
    get refreshRequired() { return refreshRequired; },
    get readBarrier() { return readBarrier; },
    has: (id: string) => settled.has(id),
    approvalFor: (runtimeId: string) => approvals.get(runtimeId),
    reserve(target: DecisionReservation, barrier: object): DecisionReservation | null {
      if (active || refreshRequired || barrier !== readBarrier || settled.has(target.enrollmentId)) return null;
      // Keep one decision at a time in the visit, including across child remounts.
      return active = target;
    },
    release(operation: DecisionReservation) {
      if (active === operation) active = null;
    },
    add(operation: DecisionReservation, outcome: TerminalOutcome) {
      if (active !== operation) return;
      settled.add(operation.enrollmentId);
      if (outcome.approval) approvals.set(outcome.approval.runtimeId, outcome.approval);
      last = { ...operation, ...outcome };
    },
    requireRefresh(operation: DecisionReservation, failure: DecisionFailure) {
      if (active !== operation) return;
      last = failure.kind === "conflict"
        ? { ...operation, ...failure, approval: null }
        : { ...operation, kind: "unknown", pendingObservation: "unread", approval: null };
      refreshRequired = true;
      readBarrier = {};
    },
    observeRead(barrier: object, isPending: (enrollmentId: string) => boolean) {
      // Only reads started after the failed response can lift the block or refresh
      // the pending observation. Neither can verify the earlier decision outcome.
      if (barrier !== readBarrier) return;
      if (last?.kind === "unknown") {
        last = { ...last, pendingObservation: isPending(last.enrollmentId) ? "present" : "absent" };
      }
      refreshRequired = false;
    },
    clear() {
      settled.clear();
      approvals.clear();
      last = null;
      active = null;
      refreshRequired = false;
      readBarrier = {};
    },
  };
}
