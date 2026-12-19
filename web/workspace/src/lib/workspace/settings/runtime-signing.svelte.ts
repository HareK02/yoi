import { afterNavigate } from "$app/navigation";
import { navigating, page } from "$app/state";
import { onDestroy, setContext } from "svelte";
import { workspaceMultiplexer } from "../multiplexer.ts";
import { browserSession } from "../auth/session-state.ts";
import type { provisionSigningIdentityForRuntimeSettings } from "./profile-api.ts";

const runtimeSettingsRoute = "/w/[workspaceId]/settings/runtimes";

export const RUNTIME_SIGNING_SCOPE = Symbol("runtime signing scope");

export class RuntimeSigningAttempt {
  result = $state<
    | "sending"
    | Awaited<ReturnType<typeof provisionSigningIdentityForRuntimeSettings>>
  >(
    "sending",
  );

  denialRechecked = $state(false);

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
  onOwnerDenial: () => void,
): void {
  let attempt = $state.raw<RuntimeSigningAttempt | null>(null);
  let workspaceAccess = $state<boolean | null>(null);
  let deniedRead: Promise<boolean | null> | undefined;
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
      if (
        !active || pending !== readWorkspaceAccess() || pending === deniedRead
      ) return;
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

  $effect(() => {
    const workspaceId = page.params.workspaceId;
    if (!workspaceId || page.route?.id !== runtimeSettingsRoute) return;
    return workspaceMultiplexer(workspaceId).observeSettingsPermissionDenial(
      "manage_runtimes",
      () => {
        if (
          page.params.workspaceId !== workspaceId ||
          page.route?.id !== runtimeSettingsRoute
        ) return;
        // An older layout read must not revive access after this newer denial.
        deniedRead = readWorkspaceAccess();
        workspaceAccess = false;
        attempt = null;
        onOwnerDenial();
      },
    );
  });

  setContext<RuntimeSigningScope>(RUNTIME_SIGNING_SCOPE, {
    get attempt() {
      return attempt?.workspaceId === page.params.workspaceId &&
          page.route?.id === runtimeSettingsRoute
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
        authGeneration === browserSession.verifiedGeneration && !navigating?.to;
    },
  });
}
