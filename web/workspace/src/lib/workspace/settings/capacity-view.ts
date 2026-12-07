import type { ComponentProps } from "svelte";
import type CapacitySnapshot from "./CapacitySnapshot.svelte";
import type { FailureNoticeModel } from "#lib/workspace/failure/model.ts";

// 表示用の値。wire DTOのdecodeや公開エラーの解釈は共有clientが所有する。
export type CapacityValues = ComponentProps<typeof CapacitySnapshot>;
export type CapacityReadFailure = {
  availability: "unsupported" | "denied" | "disconnected" | "failure";
  notice: FailureNoticeModel;
};
export type CapacityReadResult =
  | { snapshot: CapacityValues }
  | { failure: CapacityReadFailure };
export type CapacityPanelState =
  | { status: "unobserved" }
  | { status: "loading"; previous: CapacityValues | null }
  | { status: "success"; snapshot: CapacityValues }
  | {
    status: "error";
    previous: CapacityValues | null;
    failure: CapacityReadFailure;
  };

export function previousCapacity(
  state: CapacityPanelState,
): CapacityValues | null {
  if (state.status === "success") return state.snapshot;
  if (state.status === "unobserved") return null;
  return state.previous;
}
