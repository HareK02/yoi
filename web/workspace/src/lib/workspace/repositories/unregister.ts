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

const storageKey = (workspaceId: string) =>
  `yoi.repository-unregister.v1:${workspaceId}`;

// 再読込に備えた既存の1枠だけを使う。別の操作を上書きせず、例外を送信や結果に伝えない。
export function savePendingUnregister(operation: PendingUnregister): void {
  const key = storageKey(operation.workspaceId);
  try {
    if (sessionStorage.getItem(key) === null) {
      sessionStorage.setItem(key, JSON.stringify(operation));
    }
  } catch { /* この画面内の重複防止はstorageに依存しない。 */ }
}

export function clearPendingUnregister(operation: PendingUnregister): void {
  const key = storageKey(operation.workspaceId);
  try {
    if (sessionStorage.getItem(key) === JSON.stringify(operation)) {
      sessionStorage.removeItem(key);
    }
  } catch { /* 一致した応答を清掃失敗で覆さない。 */ }
}

export function validUnregisterId(value: unknown): value is string {
  return typeof value === "string" && value.length > 0 &&
    new TextEncoder().encode(value).length <= 128 && !/\p{Cc}/u.test(value);
}

// 旧版の結果付き記録は保留ではない。保存値から表示・送信要求を復元しない。
export function savedUnregisterTarget(workspaceId: string): string | null {
  try {
    const raw = sessionStorage.getItem(storageKey(workspaceId));
    if (!raw || raw.length > 4096) return null;
    const value = JSON.parse(raw);
    if (
      value?.workspaceId === workspaceId &&
      typeof value.repositoryKey === "string" &&
      value.observed === undefined &&
      validUnregisterId(value.request?.operation_key) &&
      validUnregisterId(value.request.expected_registration_id)
    ) {
      return unregisterTarget(
        value.repositoryKey,
        value.request.expected_registration_id,
      );
    }
  } catch { /* 読めない記録は対象を特定できない。 */ }
  return null;
}

export function unregisterTarget(key: string, registration: string): string {
  return JSON.stringify([key, registration]);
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

export function unregisterResponseMatches(
  operation: PendingUnregister,
  response: UnregisterWorkspaceRepositoryResponse,
): boolean {
  return response.workspace_id === operation.workspaceId &&
    response.repository_key === operation.repositoryKey &&
    response.registration_id === operation.request.expected_registration_id &&
    response.operation_key === operation.request.operation_key;
}
