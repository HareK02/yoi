import { afterNavigate } from "$app/navigation";
import { navigating, page } from "$app/state";
import { onDestroy, setContext } from "svelte";
import { browserSession } from "../auth/session-state.ts";
import type { provisionSigningIdentityForRuntimeSettings } from "./profile-api.ts";

export const RUNTIME_SIGNING_SCOPE = Symbol("runtime signing scope");

export class RuntimeSigningAttempt {
  result = $state<
    | "sending"
    | Awaited<ReturnType<typeof provisionSigningIdentityForRuntimeSettings>>
  >(
    "sending",
  );

  constructor(
    readonly workspaceId: string,
    readonly beforeRead: Promise<boolean> | undefined,
  ) {}
}

export interface RuntimeSigningScope {
  attempt: RuntimeSigningAttempt | null;
  readonly allowed: boolean;
}

/** Volatile result for this visit, above the Workspace's error/retry boundary. */
export function provideRuntimeSigningScope(
  readWorkspaceAccess: () => Promise<boolean | null>,
): void {
  let attempt = $state.raw<RuntimeSigningAttempt | null>(null);
  let workspaceAccess = $state<boolean | null>(null);
  let workspaceAccessGeneration = $state<number | null>(null);
  let runtimeDenied = $state(false);
  let authGeneration = $state(browserSession.verifiedGeneration);

  const unsubscribe = browserSession.subscribe(() => {
    const generation = browserSession.verifiedGeneration;
    if (generation !== authGeneration) attempt = null;
    authGeneration = generation;
  });
  onDestroy(unsubscribe);
  afterNavigate(({ from, to }) => {
    if (from?.url?.pathname !== to?.url?.pathname) {
      attempt = null;
      runtimeDenied = false;
    }
  });

  $effect(() => {
    const pending = readWorkspaceAccess();
    const generation = browserSession.verifiedGeneration;
    let active = true;
    void pending.then((allowed) => {
      if (!active || pending !== readWorkspaceAccess()) return;
      workspaceAccess = allowed;
      workspaceAccessGeneration = generation;
      if (allowed === false) attempt = null;
    });
    return () => {
      active = false;
    };
  });

  $effect(() => {
    const pending = page.data?.deferredRuntimeSigningDenial as
      | Promise<boolean>
      | undefined;
    let active = true;
    void pending?.then((denied) => {
      if (!active || pending !== page.data?.deferredRuntimeSigningDenial) {
        return;
      }
      runtimeDenied = denied;
      if (denied) attempt = null;
    });
    return () => {
      active = false;
    };
  });

  setContext<RuntimeSigningScope>(RUNTIME_SIGNING_SCOPE, {
    get attempt() {
      return attempt?.workspaceId === page.params.workspaceId &&
          page.route.id === "/w/[workspaceId]/settings/runtimes"
        ? attempt
        : null;
    },
    set attempt(value) {
      attempt = value;
    },
    get allowed() {
      return workspaceAccess === true && !runtimeDenied &&
        authGeneration !== null &&
        authGeneration === workspaceAccessGeneration &&
        authGeneration === browserSession.verifiedGeneration && !navigating.to;
    },
  });
}
