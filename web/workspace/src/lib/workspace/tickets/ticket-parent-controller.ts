import { pushWorkspaceAlert } from "#lib/workspace/alerts/store.ts";
import { HttpResponseError } from "#lib/workspace/api/http.ts";
import type {
  TicketChildrenPage,
  TicketLinkSummary,
  TicketParentLink,
  TicketParentSetRequest,
} from "#lib/generated/ticket-api.ts";
import type { ObservedOperation } from "#lib/workspace/api/ticket-operations.ts";
import {
  parentOperation,
  type TicketParentClient,
} from "#lib/workspace/api/ticket-parent.ts";

export const MAX_VISIBLE_CHILDREN = 500;
type Attempt = {
  desired: string | null;
  operation: ObservedOperation;
  key: string;
  rejected: boolean;
};
export type TicketParentState = {
  workspaceId: string;
  ticketId: string;
  canSetParent: boolean;
  parent: TicketParentLink | null;
  children: TicketChildrenPage | null;
  candidates: TicketLinkSummary[];
  candidatesTruncated: boolean;
  loadingParent: boolean;
  loadingChildren: boolean;
  searching: boolean;
  saving: boolean;
  parentError: string | null;
  childrenError: string | null;
  searchError: string | null;
  operationError: string | null;
  retentionError: string | null;
  pending: Attempt | null;
  reconciled: boolean;
  saved: boolean;
};
const empty = (): TicketParentState => ({
  workspaceId: "",
  ticketId: "",
  canSetParent: false,
  parent: null,
  children: null,
  candidates: [],
  candidatesTruncated: false,
  loadingParent: false,
  loadingChildren: false,
  searching: false,
  saving: false,
  parentError: null,
  childrenError: null,
  searchError: null,
  operationError: null,
  retentionError: null,
  pending: null,
  reconciled: false,
  saved: false,
});
// Only a closed rejection from this endpoint can release a pending change
// after rereading. A status (even 409) also occurs on unreadable responses.
function rejected(cause: unknown): boolean {
  if (
    !(cause instanceof HttpResponseError) || cause.failure.kind !== "diagnostic"
  ) return false;
  return [
    "ticket_conflict",
    "ticket_locked",
    "ticket_not_found",
    "ticket_ambiguous",
    "invalid_ticket_request",
    "host_authorization_denied",
  ].includes(cause.failure.code);
}
function accessDenied(cause: unknown): boolean {
  return cause instanceof HttpResponseError &&
    (cause.status === 401 || cause.status === 403);
}
function failure(cause: unknown): string {
  if (cause instanceof HttpResponseError) {
    const context = accessDenied(cause)
      ? "Permission denied."
      : cause.status === 409
      ? "Parent update conflict."
      : "";
    return [
      context,
      cause.message,
      "No parent change is confirmed. Reread the parent to reconcile.",
    ].filter(Boolean).join(" ");
  }
  return "Outcome unavailable or unknown. No success is inferred; retain the exact request for retry.";
}

export class TicketParentController {
  private value = empty();
  private listeners = new Set<(state: TicketParentState) => void>();
  private attempts = new Map<string, Attempt | null>();
  private epoch = 0;
  private searchEpoch = 0;
  private identity = "";
  constructor(
    private client: TicketParentClient,
    private storage?: Pick<Storage, "getItem" | "setItem" | "removeItem">,
  ) {}
  private storageKey(): string {
    return `yoi.ticket-parent-attempt:${this.identity}`;
  }
  private retain(attempt: Attempt | null): void {
    // タブ保存が使えなくても、同じ画面内の二重送信防止と確定済みの結果を優先する。
    this.attempts.set(this.identity, attempt);
    try {
      if (attempt) {
        this.storage?.setItem(this.storageKey(), JSON.stringify(attempt));
      } else {
        this.storage?.removeItem(this.storageKey());
        this.attempts.delete(this.identity);
      }
    } catch {
      this.patch({
        retentionError: "Parent request recovery across reloads is unavailable.",
      });
    }
  }
  private restore(workspaceId: string, ticketId: string): Attempt | null {
    const memory = this.attempts.get(this.identity);
    if (memory !== undefined) return memory;
    const raw = this.storage?.getItem(this.storageKey());
    if (!raw) return null;
    if (raw.length > 16_384) throw new Error("Invalid retained request");
    const value = JSON.parse(raw);
    if (
      !value || typeof value !== "object" ||
      typeof value.operation?.body !== "string" ||
      typeof value.rejected !== "boolean"
    ) throw new Error("Invalid retained request");
    const body = JSON.parse(value.operation.body);
    const nullable = (item: unknown) =>
      item === null || typeof item === "string";
    if (
      !body || typeof body !== "object" ||
      typeof body.operation_key !== "string" || !body.operation_key ||
      !nullable(body.parent) || !body.expected ||
      !nullable(body.expected.parent_ticket_id) ||
      !nullable(body.expected.last_operation_key)
    ) throw new Error("Invalid retained request");
    const request: TicketParentSetRequest = {
      expected: {
        parent_ticket_id: body.expected.parent_ticket_id,
        last_operation_key: body.expected.last_operation_key,
      },
      parent: body.parent,
      operation_key: body.operation_key,
    };
    const operation = parentOperation(
      workspaceId,
      { ticket_id: ticketId, observation: request.expected, parent: null },
      request.parent,
      request.operation_key,
    );
    if (
      operation.path !== value.operation.path ||
      operation.method !== value.operation.method ||
      operation.body !== value.operation.body ||
      value.key !== request.operation_key
    ) throw new Error("Invalid retained request");
    const attempt: Attempt = {
      operation,
      desired: request.parent,
      key: request.operation_key,
      rejected: value.rejected,
    };
    this.attempts.set(this.identity, attempt);
    if (!attempt.rejected) this.unknownKeys.add(attempt.key);
    return attempt;
  }
  subscribe = (listener: (state: TicketParentState) => void): () => void => {
    this.listeners.add(listener);
    listener(this.value);
    return () => {
      this.listeners.delete(listener);
    };
  };
  private patch(update: Partial<TicketParentState>): void {
    this.value = { ...this.value, ...update };
    for (const listener of this.listeners) listener(this.value);
  }
  async select(
    workspaceId: string,
    ticketId: string,
    initial: TicketParentLink,
    canSetParent: boolean,
  ): Promise<void> {
    ++this.epoch;
    ++this.searchEpoch;
    this.identity = JSON.stringify([workspaceId, ticketId]);
    this.value = empty();
    let pending: Attempt | null = null;
    let retentionError: string | null = null;
    try {
      pending = this.restore(workspaceId, ticketId);
    } catch {
      retentionError =
        "Previous parent request could not be read. Check the current parent before changing it.";
    }
    this.patch({
      workspaceId,
      ticketId,
      parent: !pending && initial.ticket_id === ticketId ? initial : null,
      canSetParent,
      pending,
      retentionError,
    });
    await Promise.all([this.readParent(), this.readChildren()]);
  }
  suspend(): void {
    ++this.epoch;
    ++this.searchEpoch;
    this.identity = "";
    this.value = empty();
    this.patch({});
  }
  setEligibility(canSetParent: boolean): void {
    if (this.value.canSetParent !== canSetParent) {
      ++this.searchEpoch;
      this.patch({ canSetParent, candidates: [], searching: false });
    }
  }
  async readParent(): Promise<void> {
    if (this.value.loadingParent || this.value.saving) return;
    const epoch = this.epoch;
    const { workspaceId, ticketId } = this.value;
    this.patch({ loadingParent: true, parentError: null, reconciled: false });
    try {
      const link = await this.client.parent(workspaceId, ticketId);
      if (epoch !== this.epoch) return;
      if (link.ticket_id !== ticketId) {
        throw new Error("Wrong parent response identity");
      }
      const pending = this.value.pending;
      const saved = pending !== null &&
        link.observation.last_operation_key === pending.key &&
        link.observation.parent_ticket_id === pending.desired;
      // 初回の正式拒否なら、通常の再取得でも新しい観測から編集できる。
      const resolved = pending && (saved || pending.rejected);
      if (resolved) {
        this.retain(null);
        this.unknownKeys.delete(pending.key);
      }
      this.patch({
        parent: link,
        reconciled: true,
        ...(resolved ? { pending: null, saved, operationError: null } : {}),
      });
    } catch (cause) {
      if (epoch === this.epoch) {
        pushWorkspaceAlert("error", cause instanceof HttpResponseError ? cause.message : "Could not load parent.");
        this.patch({
          parentError: failure(cause),
          ...(accessDenied(cause)
            ? {
              canSetParent: false,
              parent: null,
              candidates: [],
              saved: false,
            }
            : {}),
        });
      }
    } finally {
      if (epoch === this.epoch) this.patch({ loadingParent: false });
    }
  }
  async readChildren(more = false): Promise<void> {
    if (this.value.loadingChildren) return;
    const previous = this.value.children;
    let cursor: string | null = null;
    if (more) {
      const nextCursor = previous?.next_cursor;
      if (
        !previous?.has_more || typeof nextCursor !== "string" ||
        nextCursor.length === 0 || previous.items.length >= MAX_VISIBLE_CHILDREN
      ) return;
      cursor = nextCursor;
    }
    const epoch = this.epoch;
    const { workspaceId, ticketId } = this.value;
    this.patch({ loadingChildren: true, childrenError: null });
    try {
      const page = await this.client.children(workspaceId, ticketId, cursor);
      if (epoch !== this.epoch) return;
      if (
        page.parent_ticket_id !== ticketId || page.items.length > 50 ||
        (page.has_more && page.next_cursor === cursor)
      ) {
        throw new Error("Invalid children response identity or cursor");
      }
      const items = more && previous
        ? [
          ...new Map(
            [...previous.items, ...page.items].map((item) => [item.id, item]),
          ).values(),
        ]
        : page.items;
      this.patch({ children: { ...page, items } });
    } catch (cause) {
      if (epoch === this.epoch) this.patch({ childrenError: failure(cause) });
    } finally {
      if (epoch === this.epoch) this.patch({ loadingChildren: false });
    }
  }
  async search(input: string, reference = false): Promise<void> {
    if (!this.value.canSetParent || this.value.pending || !input.trim()) return;
    const epoch = this.epoch;
    const searchEpoch = ++this.searchEpoch;
    const { workspaceId, ticketId } = this.value;
    this.patch({
      searching: true,
      candidates: [],
      candidatesTruncated: false,
      searchError: null,
    });
    try {
      const result = reference
        ? {
          items: [await this.client.resolve(workspaceId, input.trim())],
          hasMore: false,
        }
        : await this.client.search(workspaceId, input.trim());
      if (epoch !== this.epoch || searchEpoch !== this.searchEpoch) return;
      this.patch({
        candidates: result.items.filter((item) => item.id !== ticketId),
        candidatesTruncated: result.hasMore,
      });
    } catch (cause) {
      if (epoch === this.epoch && searchEpoch === this.searchEpoch) {
        this.patch({ searchError: failure(cause) });
      }
    } finally {
      if (epoch === this.epoch && searchEpoch === this.searchEpoch) {
        this.patch({ searching: false });
      }
    }
  }
  async change(
    parent: TicketLinkSummary | null,
    operationKey: string,
  ): Promise<void> {
    const state = this.value;
    if (
      !state.canSetParent || !state.parent ||
      state.parentError || state.loadingParent || state.saving ||
      state.pending ||
      parent?.id === state.ticketId
    ) return;
    const desired = parent?.id ?? null;
    if (desired === state.parent.observation.parent_ticket_id) return;
    const attempt: Attempt = {
      operation: parentOperation(
        state.workspaceId,
        state.parent,
        desired,
        operationKey,
      ),
      desired,
      key: operationKey,
      rejected: false,
    };
    await this.run(attempt);
  }
  async retry(): Promise<void> {
    if (
      this.value.pending && this.value.canSetParent && this.value.parent &&
      !this.value.parentError
    ) {
      await this.run(this.value.pending);
    }
  }
  private async run(attempt: Attempt): Promise<void> {
    if (this.value.saving || this.value.loadingParent) return;
    this.retain({ ...attempt, rejected: false });
    const epoch = this.epoch;
    const previouslyUnknown = this.unknownKeys.has(attempt.key);
    this.unknownKeys.add(attempt.key);
    ++this.searchEpoch;
    this.patch({
      saving: true,
      searching: false,
      pending: attempt,
      saved: false,
      operationError: null,
      reconciled: false,
    });
    try {
      const result = await this.client.set(attempt.operation);
      if (epoch !== this.epoch) return;
      if (
        result.ticket_id !== this.value.ticketId ||
        result.observation.last_operation_key !== attempt.key ||
        result.observation.parent_ticket_id !== attempt.desired
      ) throw new Error("Wrong mutation response identity");
      this.retain(null);
      this.unknownKeys.delete(attempt.key);
      this.patch({ pending: null, saved: true, candidates: [] });
    } catch (cause) {
      if (epoch === this.epoch) {
        // 後の拒否応答では、先行する応答消失時の保存有無を否定できない。
        const updated = {
          ...attempt,
          rejected: rejected(cause) && !previouslyUnknown,
        };
        if (updated.rejected) this.unknownKeys.delete(attempt.key);
        this.retain(updated);
        const operationError = failure(cause);
        pushWorkspaceAlert("error", operationError, { title: "Parent change" });
        this.patch({
          pending: updated,
          operationError,
          ...(accessDenied(cause)
            ? {
              canSetParent: false,
              parent: null,
              candidates: [],
              saved: false,
            }
            : {}),
        });
      }
    } finally {
      if (epoch === this.epoch) this.patch({ saving: false });
    }
    // 完全一致再送の保存済み応答を現在の親の観測として使わず、別に再読する。
    if (epoch === this.epoch && !this.value.pending) await this.readParent();
  }
  private unknownKeys = new Set<string>();
  dispose(): void {
    ++this.epoch;
    ++this.searchEpoch;
    this.listeners.clear();
  }
}
