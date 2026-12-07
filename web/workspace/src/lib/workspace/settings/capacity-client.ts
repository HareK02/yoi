import { fetchWorkingDirectoryFilesystemCapacity } from "#lib/workspace/api/workdirs.ts";
import { failureNotice } from "#lib/workspace/failure/model.ts";
import type {
  CapacityReadFailure,
  CapacityReadResult,
} from "./capacity-view.ts";

// decode/identity検証と公開errorの説明は共有clientへ任せ、表示状態だけを選ぶ。
export async function readWorkdirCapacity(
  workspaceId: string,
  workdirId: string,
  fetchFn: typeof fetch = fetch,
): Promise<CapacityReadResult> {
  const result = await fetchWorkingDirectoryFilesystemCapacity(
    workspaceId,
    workdirId,
    fetchFn,
  );
  if (result.data) {
    const value = result.data.capacity;
    return {
      snapshot: {
        path: value.path || ".",
        observedAt: value.observed_at_epoch_millis,
        total: BigInt(value.total_bytes),
        free: BigInt(value.free_bytes),
        available: BigInt(value.available_bytes),
        inodeTotal: value.inodes ? BigInt(value.inodes.total) : null,
        inodeFree: value.inodes ? BigInt(value.inodes.free) : null,
      },
    };
  }
  const receipt = result.receipt ?? { kind: "invalid" as const };
  let availability: CapacityReadFailure["availability"] = "failure";
  if (receipt.kind === "problem") {
    const failure = receipt.problem.yoi_failure;
    const details = failure.details;
    if (
      failure.domain === "workdir" && "classification" in details &&
      "operation" in details && details.operation === "filesystem_capacity"
    ) {
      if (details.classification === "unsupported") {
        availability = "unsupported";
      } else if (
        ["denied", "out_of_scope", "symlink_out_of_scope", "read_only"]
          .includes(details.classification)
      ) availability = "denied";
      else if (
        "failure_reason" in details && details.failure_reason &&
        [
          "provider_unavailable",
          "runtime_stopped",
          "session_closed",
          "attachment_revoked",
          "http_connect",
        ].includes(details.failure_reason)
      ) availability = "disconnected";
    }
  }
  return { failure: { availability, notice: failureNotice(receipt) } };
}
