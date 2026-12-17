import { readable } from "svelte/store";
import { browserSession } from "#lib/workspace/auth/session-state.ts";
import { WorkerCleanups } from "./cleanup.ts";

// 同じタブの二つの入口で重複送信を防ぐ。認証の切替後は結果を引き継がず、元の要求だけを照会できる。
const scopes = new Map<string, WorkerCleanups>();

export function cleanupSession(workspaceId: string) {
  return readable<WorkerCleanups | null>(null, (set) =>
    browserSession.subscribe((session) => {
      const generation = browserSession.verifiedGeneration;
      const actor = session.kind === "ready" && session.value.session.kind === "authenticated"
        ? session.value.actor
        : null;
      if (generation === null || !actor) {
        scopes.clear();
        set(null);
        return;
      }
      const account = actor.account_id;
      const current = () =>
        browserSession.verifiedGeneration === generation &&
        browserSession.snapshot.kind === "ready" &&
        browserSession.snapshot.value.actor?.account_id === account;
      let scope = scopes.get(workspaceId);
      if (!scope?.current()) {
        scope = new WorkerCleanups(workspaceId, account, {
          getItem: (key) => sessionStorage.getItem(key),
          setItem: (key, value) => sessionStorage.setItem(key, value),
        }, current);
        scopes.set(workspaceId, scope);
      }
      set(scope);
    }));
}
