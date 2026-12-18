import { pushWorkspaceAlert } from "#lib/workspace/alerts/store.ts";
import type { RuntimeCleanupExecutionResult } from "#lib/generated/runtime-api.ts";
import type {
  WorkerRemovalCause,
  WorkerRemovalObservation,
  WorkerRemovalPhase,
} from "#lib/generated/worker-launch-api.ts";

export const removalPhaseLabels: Record<WorkerRemovalPhase, string> = {
  awaiting_quiescence: "Awaiting quiescence",
  input_handoff: "Preparing Job input",
  awaiting_effects_end: "Awaiting execution end",
  released: "Writer released; deletion pending",
  completed: "Input handoff complete; deletion unconfirmed",
};

export const removalCauseLabels: Record<WorkerRemovalCause, string> = {
  recording_disabled: "Journal recording disabled",
  source_unavailable: "Source unavailable",
  ownership_unknown: "Ownership unknown",
  job_pending: "Journal job pending",
  job_failed: "Journal job failed",
  execution_unconfirmed: "Execution end unconfirmed",
  storage_unavailable: "Storage unavailable",
};

export function removalStateLabel(removal: WorkerRemovalObservation): string {
  return removal.state === "held" ? "Removal held" : "Removal waiting";
}

export function removalDescription(removal: WorkerRemovalObservation): string {
  return `${removalStateLabel(removal)} · ${removalPhaseLabels[removal.phase]}${
    removal.cause ? ` · ${removalCauseLabels[removal.cause]}` : ""
  }. Worker retained, not deleted.`;
}

export type WorkerDeletionOutcome = { planWarning?: string } & (
  | { removed: true }
  | { removed: false; removal: WorkerRemovalObservation }
  | { removed: false; status: "rejected" | "unknown" | "not_started"; message: string }
);

/** Cleanup status and the saved removal observation must both confirm deletion. */
export function workerDeletionOutcome(
  result: RuntimeCleanupExecutionResult | undefined,
): WorkerDeletionOutcome {
  if (result && (result.action === "worker_delete" || result.action === undefined)) {
    const { status, message, removal } = result;
    if (!removal && (status === "rejected" || status === "unknown" || status === "not_started")) {
      return { removed: false, status, message };
    }
    if (result.action === "worker_delete") {
      if (removal && (status === removal.state || status === "accepted" || status === "deleted")) {
        return { removed: false, removal };
      }
      if (status === "deleted") return { removed: true };
    }
  }
  return { removed: false, status: "unknown", message: "The response did not confirm this Worker deletion." };
}

export function deletionNotice(outcome: WorkerDeletionOutcome): {
  level: "info" | "warning" | "error";
  title: string;
  message: string;
} {
  if (outcome.removed) {
    return {
      level: "info",
      title: "Worker deleted",
      message: "Worker deleted",
    };
  }
  if ("status" in outcome) {
    const title = {
      rejected: "Worker deletion rejected",
      not_started: "Worker deletion not started",
      unknown: "Worker deletion unconfirmed",
    }[outcome.status];
    return {
      level: "error",
      title,
      message: outcome.status === "unknown"
        ? (outcome.message || "Outcome unknown.") + " Check Worker state before another action. Do not repeat deletion."
        : outcome.message || title,
    };
  }
  return {
    level: outcome.removal.state === "held" ? "warning" : "info",
    title: "Worker removal accepted",
    message: `${removalDescription(outcome.removal)} View Removal operation for the saved intent.`,
  };
}

export function notifyWorkerDeletion(
  outcome: WorkerDeletionOutcome,
  key?: string | null,
  notify = pushWorkspaceAlert,
): void {
  const notice = deletionNotice(outcome);
  notify(notice.level, key ? `${key}: ${notice.message}` : notice.message, { title: notice.title });
  if (outcome.planWarning) {
    notify("warning", outcome.planWarning, { title: "Cleanup plan incomplete" });
  }
}

export function notifyDeletionRefreshFailure(target: "Worker list" | "Cleanup plan", notify = pushWorkspaceAlert): void {
  notify("warning", "Reload Workers to check the latest state. Do not repeat deletion.", {
    title: `${target} refresh failed`,
  });
}
