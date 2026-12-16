import type {
  RepositoryUnregisterBlocker,
  UnregisterWorkspaceRepositoryRequest,
  UnregisterWorkspaceRepositoryResponse,
} from "#lib/generated/repository-api.ts";

export type PendingUnregister = {
  workspaceId: string;
  repositoryKey: string;
  request: UnregisterWorkspaceRepositoryRequest;
};

export type UnregisterOutcome =
  | UnregisterWorkspaceRepositoryResponse["outcome"]
  | "denied"
  | "rejected";
type LocalRecord = PendingUnregister & { observed?: UnregisterOutcome };

export type UnregisterStorage = Pick<
  Storage,
  "getItem" | "setItem" | "removeItem"
>;
const storageKey = (workspaceId: string) =>
  `yoi.repository-unregister.v1:${workspaceId}`;

// 先行操作の上書きや別世代の清掃を避ける。storage は照会結果でも送信許可でもない。
export function savePendingUnregister(
  storage: UnregisterStorage,
  operation: PendingUnregister,
): void {
  const key = storageKey(operation.workspaceId);
  if (storage.getItem(key) !== null) throw new Error();
  storage.setItem(key, JSON.stringify(operation));
  if (storage.getItem(key) !== JSON.stringify(operation)) throw new Error();
}

// 清掃不能・遷移中の再入に備え、元要求に表示用の分類だけを書き添える。
export function recordUnregisterOutcome(
  storage: UnregisterStorage,
  operation: PendingUnregister,
  observed: UnregisterOutcome,
): void {
  const key = storageKey(operation.workspaceId);
  if (storage.getItem(key) !== JSON.stringify(operation)) throw new Error();
  storage.setItem(key, JSON.stringify({ ...operation, observed }));
}

export function clearPendingUnregister(
  storage: UnregisterStorage,
  operation: PendingUnregister,
  observed: UnregisterOutcome,
): void {
  const key = storageKey(operation.workspaceId);
  if (storage.getItem(key) !== JSON.stringify({ ...operation, observed })) {
    throw new Error();
  }
  storage.removeItem(key);
  if (storage.getItem(key) !== null) throw new Error();
}

export function validUnregisterId(value: unknown): value is string {
  return typeof value === "string" && value.length > 0 &&
    new TextEncoder().encode(value).length <= 128 && !/\p{Cc}/u.test(value);
}

export function loadPendingUnregister(
  storage: UnregisterStorage,
  workspaceId: string,
): LocalRecord | null {
  const saved = storage.getItem(storageKey(workspaceId));
  if (saved === null) return null;
  if (saved.length > 4096) throw new Error();
  const value = JSON.parse(saved);
  if (
    !value || value.workspaceId !== workspaceId ||
    typeof value.repositoryKey !== "string" ||
    !/^[a-z0-9](?:[a-z0-9-]{0,62}[a-z0-9])?$/.test(value.repositoryKey) ||
    !validUnregisterId(value.request?.expected_registration_id) ||
    !validUnregisterId(value.request?.operation_key) ||
    (value.observed !== undefined &&
      !["denied", "rejected", "blocked", "conflict", "unregistered"].includes(
        value.observed,
      )) ||
    Object.keys(value).some((k) =>
      !["workspaceId", "repositoryKey", "request", "observed"].includes(k)
    ) ||
    Object.keys(value.request).sort().join() !==
      "expected_registration_id,operation_key"
  ) {
    throw new Error(
      "Saved unregister request is invalid. Do not submit a new request; reconcile the earlier operation with your Workspace administrator.",
    );
  }
  return value;
}

const blockerActions: Record<RepositoryUnregisterBlocker, string> = {
  ticket_target:
    "Ticket targets reference this Repository. Review and change those targets through their Tickets.",
  merge_request:
    "Merge Request history references this Repository. Keep this registration while those references exist; deleting history is not a supported way to unblock unregister.",
  artifact:
    "Artifact history references this Repository. Keep this registration while those references exist; deleting history is not a supported way to unblock unregister.",
  workdir:
    "Workdirs reference this Repository. Review their registration and active attachments through Workdir management; no Workdir is deleted here.",
  configuration_binding:
    "A current Repository Access binding uses this Repository. Review that binding in Workspace configuration before unregistering.",
  in_progress_operation:
    "An operation is using this Repository. Check and reconcile its result through the original operation, then refresh this registration.",
};
export function unregisterBlockerAction(
  blocker: RepositoryUnregisterBlocker,
): string {
  return blockerActions[blocker];
}

const completionNotices = new Map<string, string>();

// A one-shot SPA handoff from a confirmed matching receipt, never URL/query
// content or an inferred absence in the list. The list itself is reloaded.
export function recordUnregisteredNotice(
  workspaceId: string,
  repositoryKey: string,
): void {
  completionNotices.set(workspaceId, repositoryKey);
}
export function takeUnregisteredNotice(workspaceId: string): string | null {
  const key = completionNotices.get(workspaceId) ?? null;
  completionNotices.delete(workspaceId);
  return key;
}

export function unregisterResponseMatches(
  operation: PendingUnregister,
  response: UnregisterWorkspaceRepositoryResponse,
): boolean {
  return response.workspace_id === operation.workspaceId &&
    response.repository_key === operation.repositoryKey &&
    response.registration_id === operation.request.expected_registration_id &&
    response.operation_key === operation.request.operation_key;
}
