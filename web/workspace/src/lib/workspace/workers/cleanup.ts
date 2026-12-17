import { writable } from "svelte/store";
import type {
  CleanupWorkerCandidate,
  ExecuteRuntimeCleanupRequest,
  RuntimeCleanupExecutionResponse,
  RuntimeCleanupExecutionResult,
  RuntimeCleanupPlanResponse,
} from "#lib/generated/runtime-api.ts";
import { readBoundedJson, workspaceApiPath } from "#lib/workspace/api/http.ts";
import { parseRuntimeCleanupExecution } from "#lib/workspace/api/runtime-workers.ts";
import { RuntimeControlHttpError, runtimeControlHttpError } from "#lib/workspace/failure/runtime-control.ts";
import type { Worker } from "#lib/workspace/sidebar/types.ts";
import { deletionNotice, workerDeletionOutcome } from "./worker-removal.ts";

type Target = Pick<Worker, "runtime_id" | "worker_id" | "resource_key">;

// この二つの入口は一件の Worker だけを要求する。再読時にも最新 plan から作り直さない。
type Intent = {
  runtime: string;
  worker: string;
  key: string | null;
  removal: string | null;
  request: Required<ExecuteRuntimeCleanupRequest>;
};

export type CleanupReceipt = {
  intent: Intent;
  busy?: "sending" | "checking";
  result?: RuntimeCleanupExecutionResult;
  batchError?: string;
  planError?: string;
  error?: string;
};

function identifier(value: unknown): value is string {
  return typeof value === "string" && value.length > 0 && value.length <= 4096;
}

function isIntent(value: Intent): boolean {
  const request = value?.request;
  return identifier(value?.runtime) && value.runtime !== "." && value.runtime !== ".." &&
    identifier(value.worker) && (value.key === null || identifier(value.key)) &&
    (value.removal === null || identifier(value.removal)) &&
    identifier(request?.batch_id) &&
    /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(request.batch_id) &&
    identifier(request.expected_plan_digest) && Object.keys(request).length === 5 &&
    Array.isArray(request.worker_target_ids) && request.worker_target_ids.length === 1 &&
    identifier(request.worker_target_ids[0]) && Array.isArray(request.workdir_target_ids) &&
    !request.workdir_target_ids.length && Array.isArray(request.confirm_dirty_discard_target_ids) &&
    !request.confirm_dirty_discard_target_ids.length;
}

function provisional(entry: CleanupReceipt): boolean {
  return entry.result?.status === "not_started" && entry.batchError === "execution_incomplete";
}

export function needsCleanupCheck(entries: CleanupReceipt[], worker: Target): boolean {
  return entries.some((entry) => {
    const { intent, result, busy } = entry;
    return intent.runtime === worker.runtime_id && intent.worker === worker.worker_id &&
      (busy || !result || provisional(entry) || !["rejected", "not_started"].includes(result.status));
  });
}

export function planNotice(error?: string) {
  if (!error) return;
  return error === "workspace_cleanup_runtime_observation_unavailable"
    ? `Post-cleanup plan incomplete. Runtime observation unavailable (${error}).`
    : `Post-cleanup plan unavailable: ${error}.`;
}

export function cleanupNotice(entry: CleanupReceipt) {
  const { result, planError, batchError } = entry;
  const notice = provisional(entry)
    ? {
      level: "warning" as const,
      title: "Worker deletion pending",
      message: "Worker deletion not started yet. The batch may still run. Check the original request in Workers.",
    }
    : deletionNotice(workerDeletionOutcome(result));
  const primary = notice.message.endsWith(".") ? notice.message : notice.message + ".";
  const detail = result?.message && result.message !== notice.message && result.message !== primary
    ? result.message
    : undefined;
  const message = [
    primary,
    detail,
    batchError && `Batch: ${batchError}.`,
    planNotice(planError),
  ].filter(Boolean).join(" ");
  return { ...notice, message };
}

export class WorkerCleanups {
  private entries: CleanupReceipt[] = [];
  private readonly store = writable<CleanupReceipt[]>([]);
  readonly subscribe = this.store.subscribe;
  private readonly storageKey: string;
  private storageFailed = false;

  constructor(
    readonly workspaceId: string,
    account: string,
    private readonly storage: Pick<Storage, "getItem" | "setItem">,
    readonly current: () => boolean,
  ) {
    this.storageKey = `yoi.worker-cleanup:${JSON.stringify([account, workspaceId])}`;
    try {
      const saved: Intent[] = JSON.parse(storage.getItem(this.storageKey) ?? "[]");
      if (
        !Array.isArray(saved) || !saved.every(isIntent) ||
        new Set(saved.map((item) => item.request.batch_id)).size !== saved.length
      ) throw new Error();
      this.entries = saved.map((intent) => ({ intent }));
      this.publish();
    } catch {
      this.storageFailed = true;
    }
  }

  private publish() {
    this.store.set(this.entries.map((entry) => ({ ...entry })));
  }

  async execute(
    worker: Target,
    plan: RuntimeCleanupPlanResponse,
    candidate: CleanupWorkerCandidate,
    fetchFn = fetch,
  ) {
    if (
      !this.current() || plan.workspace_id !== this.workspaceId || plan.runtime_id !== worker.runtime_id ||
      candidate.runtime_id !== worker.runtime_id || candidate.runtime_worker_id !== worker.worker_id ||
      candidate.action !== "worker_delete" || candidate.pinned || candidate.running_linked ||
      candidate.blocking_reason ||
      plan.workers.filter((item) => item.target_id === candidate.target_id).length !== 1 ||
      !plan.workers.includes(candidate)
    ) {
      throw new Error("Worker deletion plan does not match the current target.");
    }
    if (needsCleanupCheck(this.entries, worker)) throw new Error("Check the original deletion in Workers.");
    const intent: Intent = {
      runtime: worker.runtime_id,
      worker: worker.worker_id,
      key: worker.resource_key ?? null,
      removal: candidate.removal_operation_id ?? null,
      request: {
        batch_id: crypto.randomUUID(),
        expected_plan_digest: plan.digest,
        worker_target_ids: [candidate.target_id],
        workdir_target_ids: [],
        confirm_dirty_discard_target_ids: [],
      },
    };
    const entry: CleanupReceipt = { intent };
    const entries = [entry, ...this.entries];
    try {
      if (this.storageFailed || !isIntent(intent)) throw new Error();
      this.storage.setItem(this.storageKey, JSON.stringify(entries.map(({ intent }) => intent)));
    } catch {
      throw new Error("Could not save the cleanup request for lookup. Deletion was not sent.");
    }
    this.entries = entries;
    await this.observe(entry, "sending", fetchFn);
    return entry;
  }

  async lookup(entry: CleanupReceipt, fetchFn = fetch) {
    const saved = this.entries.find((item) => item.intent === entry.intent);
    if (!this.current() || !saved || saved.busy) return;
    // 照会失敗は entry.error のみ更新する。実行入口への fallback はない。
    await this.observe(saved, "checking", fetchFn);
  }

  private async observe(entry: CleanupReceipt, mode: "sending" | "checking", fetchFn: typeof fetch) {
    const { runtime, worker, removal, request } = entry.intent;
    const path = `/runtimes/${encodeURIComponent(runtime)}/cleanup-executions`;
    entry.busy = mode;
    this.publish();
    try {
      const response = await fetchFn(
        workspaceApiPath(this.workspaceId, mode === "checking" ? `${path}/lookup` : path),
        {
          method: "POST",
          redirect: "error",
          headers: { "content-type": "application/json" },
          body: JSON.stringify(request),
        },
      );
      if (!response.ok) {
        throw await runtimeControlHttpError(response, {
          runtime_worker_id: worker,
          removal_operation_id: removal,
        });
      }
      const batch = parseRuntimeCleanupExecution(await readBoundedJson(response, 8 * 1024 * 1024));
      if (!this.current()) throw new Error();
      applyObservation(entry, this.workspaceId, batch);
    } catch (cause) {
      const http = cause instanceof RuntimeControlHttpError;
      entry.error = http
        ? cause.message
        : mode === "checking"
        ? "Could not verify the cleanup lookup. No deletion was sent."
        : "Deletion outcome unknown. Check the original request in Workers; do not repeat deletion.";
      if (mode === "sending") throw http ? cause : new CleanupUnconfirmed(entry.error);
    } finally {
      entry.busy = undefined;
      if (this.current()) this.publish();
    }
  }
}

function applyObservation(
  entry: CleanupReceipt,
  workspaceId: string,
  batch: RuntimeCleanupExecutionResponse,
) {
  const { request, runtime, removal } = entry.intent;
  if (
    batch.batch_id !== request.batch_id || batch.workspace_id !== workspaceId || batch.runtime_id !== runtime
  ) {
    throw new Error("Cleanup batch mismatch");
  }
  const matches = batch.results.filter((r) => r.target_id === request.worker_target_ids[0]);
  const result = matches.length === 1 ? matches[0] : undefined;
  const previous = entry.result;
  const operationIds = new Set([
    removal,
    previous?.operation_id,
    previous?.removal?.operation_id,
    result?.operation_id,
    result?.removal?.operation_id,
  ].filter((id) => id != null));
  if (operationIds.size > 1 || (result?.action != null && result.action !== "worker_delete")) {
    throw new Error("Cleanup operation mismatch");
  }
  const plan = batch.plan_after;
  const observed = plan && plan.workspace_id === workspaceId && plan.runtime_id === runtime;
  const wasProvisional = provisional(entry);
  if (result || !previous) entry.batchError = batch.batch_error ?? undefined;
  entry.planError = batch.plan_after_error ?? (observed || entry.busy === "checking" ? undefined : "not observed");
  entry.error = batch.results.length !== 1 || !result
    ? "Cleanup target count or identity mismatch."
    : undefined;
  if (!result) return;

  // 以前の応答は同一要求の証拠。今回の照会が不完全でも確定結果や受付済みの観測を降格しない。
  if (
    previous && !wasProvisional && previous.status !== "unknown" && (
      result.status === "unknown" ||
      (previous.status === "accepted" && result.status === "not_started") ||
      (previous.status === "deleted" && (result.status !== "deleted" || result.removal)) ||
      (previous.removal && !result.removal && result.status === "accepted")
    )
  ) {
    entry.error = `Latest lookup: ${result.status}. ${result.message} Showing the last confirmed result.`;
    return;
  }
  entry.result = {
    ...result,
    operation_id: result.operation_id ?? previous?.operation_id ?? previous?.removal?.operation_id,
  };
}

export class CleanupUnconfirmed extends Error {}
