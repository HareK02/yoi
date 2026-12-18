import { SvelteMap, SvelteSet } from "svelte/reactivity";

export type EnrollmentReceipt = {
  notice: string;
  approval: { runtimeId: string; binding: string; settledAt: number } | null;
};

type DecisionReservation = { enrollmentId: string };
type DecisionIssue = {
  enrollmentId: string;
  kind: "unknown" | "conflict";
  message: string;
};

export function enrollmentReceipts() {
  const settled = new SvelteSet<string>();
  const approvals = new SvelteMap<string, NonNullable<EnrollmentReceipt["approval"]>>();
  let last = $state.raw<EnrollmentReceipt | null>(null);
  let active = $state.raw<DecisionReservation | null>(null);
  let issue = $state.raw<DecisionIssue | null>(null);
  let readRevision = $state(0);
  return {
    get last() { return last; },
    get active() { return active; },
    get issue() { return issue; },
    get readRevision() { return readRevision; },
    has: (id: string) => settled.has(id),
    approvalFor: (runtimeId: string) => approvals.get(runtimeId),
    add(id: string, receipt: EnrollmentReceipt) {
      settled.add(id);
      if (receipt.approval) approvals.set(receipt.approval.runtimeId, receipt.approval);
      last = receipt;
    },
    reserve(enrollmentId: string, revision: number): DecisionReservation | null {
      if (active || issue || revision !== readRevision || settled.has(enrollmentId)) return null;
      // Keep one decision at a time in the visit, including across child remounts.
      return active = { enrollmentId };
    },
    release(operation: DecisionReservation) {
      if (active === operation) active = null;
    },
    requireRefresh(operation: DecisionReservation, failure: Omit<DecisionIssue, "enrollmentId">) {
      if (active !== operation) return;
      issue = { enrollmentId: operation.enrollmentId, ...failure };
      readRevision += 1;
    },
    observeRead(revision: number) {
      // Only a successful list read started after the failed response can lift the block.
      if (revision !== readRevision) return null;
      const previous = issue;
      issue = null;
      return previous;
    },
    clear() {
      settled.clear();
      approvals.clear();
      last = null;
      active = null;
      issue = null;
      readRevision += 1;
    },
  };
}
