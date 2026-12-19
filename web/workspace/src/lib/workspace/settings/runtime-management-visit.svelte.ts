import { navigating, page } from "$app/state";
import { onDestroy, setContext } from "svelte";
import type { RuntimeRegistrationUnresolved } from "../api/runtime-management.ts";
import { browserSession } from "../auth/session-state.ts";
import type { WorkspaceRuntimeResource } from "../../generated/runtime-api.ts";
import { enrollmentReceipts } from "./runtime-enrollment-receipts.svelte.ts";

const listRoute = "/w/[workspaceId]/settings/runtimes";
export const RUNTIME_MANAGEMENT_SCOPE = Symbol("runtime management visit");

export function runtimeManagementSession(): string | null {
  const generation = browserSession.verifiedGeneration;
  const session = browserSession.snapshot;
  if (generation === null || session.kind !== "ready" || !session.value.actor ||
    !session.value.authentication_reference) return null;
  const { actor, authentication_reference } = session.value;
  return JSON.stringify([generation, actor.account_id, actor.user_id, authentication_reference]);
}

export type TrustReceipt = {
  action: 'create' | 'replace' | 'reactivate' | 'revoke';
  retiredBindings: ReadonlySet<string>;
  settledAt: number;
  outcome: 'confirmed' | 'unknown' | 'rejected';
  rejectedBinding?: string;
  message: string;
  direct: { binding: string; status: 'active' | 'revoked'; fingerprint: string } | null;
};

export type RegistrationReceipt =
  | { kind: 'saved'; binding: string; settledAt: number }
  | { kind: 'unresolved'; issue: RuntimeRegistrationUnresolved }
  | { kind: 'rejected'; message: string; settledAt: number };

export function observeBinding(
  items: WorkspaceRuntimeResource[] | undefined,
  runtimeId: string,
  binding: string,
): 'matching' | 'different' | 'unavailable' {
  const current = items?.find((item) => item.runtime_id === runtimeId)?.management?.binding;
  if (!current) return 'unavailable';
  if (current.binding_id !== binding) return 'different';
  return current.revoked_at == null ? 'matching' : 'unavailable';
}

// The layout, not a child rendered below its Retry boundary, owns these volatile receipts.
// No drafts, keys or response bodies are carried across that boundary.
export class RuntimeManagementVisit {
  trust = $state.raw<TrustReceipt | null>(null);
  trustWrite = $state.raw<object | null>(null);
  registrationPending = new Set<string>();
  registrations = $state.raw(new Map<string, RegistrationReceipt>());
  enrollments = enrollmentReceipts();
  denied = $state(false);
  detailDenied = $state(false);
  // A failed identity check is not a denial. Only a later route read can replace it.
  trustAuthorityBarrier = $state<number | 'checking' | null>(null);

  constructor(readonly session: string, readonly workspaceId: string, readonly runtimeId?: string) {}

  deny({ detail = false } = {}) {
    this.denied = true;
    if (detail) {
      this.detailDenied = true;
      this.trustAuthorityBarrier = null;
    }
    this.trust = null;
    this.registrations = new Map();
    this.enrollments.clear();
  }
}

export interface RuntimeManagementScope {
  readonly visit: RuntimeManagementVisit | null;
  readonly ready: boolean;
}

export type RuntimeManagementAccess = Promise<{ session: string | null; allowed: boolean | null }>;

export function provideRuntimeManagementScope(readAccess: () => RuntimeManagementAccess) {
  let session = $state.raw(runtimeManagementSession());
  onDestroy(browserSession.subscribe(() => { session = runtimeManagementSession(); }));
  const path = $derived(page.route?.id === listRoute || page.route?.id === `${listRoute}/[runtimeId]`
    ? page.url.pathname : null);
  const workspaceId = $derived(page.params.workspaceId);
  const runtimeId = $derived(page.params.runtimeId);
  const visit = $derived(path && session && workspaceId ? new RuntimeManagementVisit(session, workspaceId, runtimeId) : null);
  let verified = $state.raw<{ visit: RuntimeManagementVisit; read: RuntimeManagementAccess } | null>(null);

  $effect(() => {
    const owner = visit;
    if (!owner) return;
    const read = readAccess();
    void read.then(({ session, allowed }) => {
      if (visit !== owner || runtimeManagementSession() !== session ||
        owner.session !== session || read !== readAccess()) return;
      if (allowed === false) owner.deny();
      verified = allowed === true ? { visit: owner, read } : null;
    });
  });

  $effect(() => {
    const owner = visit;
    if (!owner) return;
    const read = page.data?.deferredRuntimeManagementDenial as Promise<boolean> | undefined;
    void read?.then((denied) => {
      if (denied && visit === owner && runtimeManagementSession() === owner.session &&
        read === page.data?.deferredRuntimeManagementDenial) owner.deny({ detail: !!owner.runtimeId });
    });
  });

  return setContext<RuntimeManagementScope>(RUNTIME_MANAGEMENT_SCOPE, {
    get visit() { return visit?.session === runtimeManagementSession() ? visit : null; },
    get ready() {
      return verified !== null && verified.visit === visit && verified.read === readAccess() &&
        !verified.visit.denied && verified.visit.session === runtimeManagementSession() &&
        (!navigating?.to || navigating.to.url.pathname === path);
    },
  });
}
