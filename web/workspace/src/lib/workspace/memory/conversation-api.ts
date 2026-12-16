import { CHAT_LIMITS, chatHasText } from "#lib/generated/chat-api.ts";
import type {
  ChatConversation,
  ChatCreateConversationRequest,
  ChatDelivery,
  ChatMessage,
  ChatMessagePage,
  ChatReceiveResponse,
  ChatUserMessageRequest,
} from "#lib/generated/chat-api.ts";
import { readBoundedJson, workspaceApiPath } from "#lib/workspace/api/http.ts";
import {
  compareConversationInput,
  type ConversationAttempt,
  conversationOperationId,
  type ConversationScope,
  isConversationIdentifier,
} from "./conversation-attempt.ts";

export class ConversationApiError extends Error {
  constructor(
    readonly status: number | null,
    readonly invalidResponse = false,
  ) {
    super(
      invalidResponse
        ? "The response could not be verified. Check conversation history."
        : status === 401 || status === 403
        ? "You do not have access to this conversation."
        : status === 404
        ? "The Subject or conversation is no longer available."
        : "The request outcome could not be confirmed. Check conversation history.",
    );
  }
}

function invalid(): never {
  throw new ConversationApiError(null);
}
function object(value: unknown, keys: string[]): Record<string, unknown> {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    invalid();
  }
  const record = value as Record<string, unknown>;
  if (
    Object.keys(record).length !== keys.length ||
    keys.some((key) => !(key in record))
  ) invalid();
  return record;
}
function identifier(value: unknown): string {
  return isConversationIdentifier(value) ? value : invalid();
}
function messageText(value: unknown): string {
  if (
    typeof value !== "string" || !chatHasText(value) ||
    new TextEncoder().encode(value).length > CHAT_LIMITS.maxTextBytes
  ) invalid();
  return value;
}
function reference(value: unknown): string | null {
  return value === null ? null : identifier(value);
}

export function parseConversation(
  value: unknown,
  scope: ConversationScope,
): ChatConversation {
  const v = object(value, [
    "id",
    "subject_id",
    "participant_account_id",
    "last_user_message_id",
  ]);
  if (
    identifier(v.subject_id) !== scope.subjectId ||
    identifier(v.participant_account_id) !== scope.accountId
  ) invalid();
  return {
    id: identifier(v.id),
    subject_id: scope.subjectId,
    participant_account_id: scope.accountId,
    last_user_message_id: reference(v.last_user_message_id),
  };
}

export function parseConversationMessage(
  value: unknown,
  scope: ConversationScope,
  conversationId: string,
): ChatMessage {
  const v = object(value, [
    "id",
    "conversation_id",
    "sequence",
    "created_at",
    "sender",
    "text",
    "reply_to",
    "work_ref",
    "operation_id",
    "last_user_message_id",
  ]);
  if (
    identifier(v.conversation_id) !== conversationId ||
    typeof v.sequence !== "number" ||
    !Number.isSafeInteger(v.sequence) || v.sequence < 1 ||
    v.sequence > CHAT_LIMITS.maxCounter
  ) invalid();
  if (typeof v.sender !== "object" || v.sender === null) invalid();
  const kind = (v.sender as Record<string, unknown>).kind;
  let sender: ChatMessage["sender"];
  if (kind === "user") {
    const s = object(v.sender, ["kind", "account_id"]);
    if (
      identifier(s.account_id) !== scope.accountId ||
      v.last_user_message_id !== v.id
    ) {
      invalid();
    }
    sender = { kind, account_id: scope.accountId };
  } else if (kind === "subject") {
    const s = object(v.sender, ["kind", "subject_id"]);
    if (identifier(s.subject_id) !== scope.subjectId) invalid();
    sender = { kind, subject_id: scope.subjectId };
  } else invalid();
  if (v.created_at !== null && typeof v.created_at !== "string") invalid();
  return {
    id: identifier(v.id),
    conversation_id: conversationId,
    sequence: v.sequence,
    created_at: v.created_at,
    sender,
    text: messageText(v.text),
    reply_to: reference(v.reply_to),
    work_ref: reference(v.work_ref),
    operation_id: identifier(v.operation_id),
    last_user_message_id: reference(v.last_user_message_id),
  };
}

export function parseConversationPage(
  value: unknown,
  scope: ConversationScope,
  conversationId: string,
  after: number,
): ChatMessagePage {
  const v = object(value, ["conversation", "messages", "has_more"]);
  const conversation = parseConversation(v.conversation, scope);
  if (
    conversation.id !== conversationId || !Array.isArray(v.messages) ||
    v.messages.length > CHAT_LIMITS.maxPageLimit ||
    typeof v.has_more !== "boolean"
  ) invalid();
  const messages = v.messages.map((message) =>
    parseConversationMessage(message, scope, conversationId)
  );
  let previous = after;
  const ids = new Set<string>();
  for (const message of messages) {
    if (message.sequence <= previous || ids.has(message.id)) invalid();
    previous = message.sequence;
    ids.add(message.id);
  }
  if (v.has_more && messages.length === 0) invalid();
  return { conversation, messages, has_more: v.has_more };
}

export function appendConversationMessages(
  saved: ChatMessage[],
  incoming: ChatMessage[],
): ChatMessage[] {
  let previous = saved.at(-1)?.sequence ?? 0;
  const ids = new Set(saved.map((message) => message.id));
  for (const message of incoming) {
    if (message.sequence <= previous || ids.has(message.id)) invalid();
    previous = message.sequence;
    ids.add(message.id);
  }
  return [...saved, ...incoming];
}

function parseDelivery(value: unknown): ChatDelivery {
  if (typeof value !== "object" || value === null) invalid();
  const state = (value as Record<string, unknown>).state;
  if (state === "no_current_body") {
    object(value, ["state"]);
    return { state };
  }
  if (state === "unavailable") {
    const v = object(value, ["state", "detail"]);
    return {
      state,
      detail: typeof v.detail === "string" ? v.detail : invalid(),
    };
  }
  if (state !== "accepted" && state !== "rejected" && state !== "unknown") {
    invalid();
  }
  const v = object(
    value,
    state === "accepted"
      ? ["state", "runtime_id", "worker_id"]
      : ["state", "runtime_id", "worker_id", "detail"],
  );
  const target = {
    runtime_id: identifier(v.runtime_id),
    worker_id: identifier(v.worker_id),
  };
  if (state === "accepted") return { state, ...target };
  return {
    state,
    ...target,
    detail: typeof v.detail === "string" ? v.detail : invalid(),
  };
}

async function request<T>(
  fetchFn: typeof fetch,
  path: string,
  signal: AbortSignal,
  parse: (value: unknown) => T,
  body?: unknown,
): Promise<T> {
  let response: Response;
  try {
    response = await fetchFn(path, {
      signal,
      credentials: "same-origin",
      cache: "no-store",
      redirect: "error",
      ...(body === undefined ? {} : {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body),
      }),
    });
  } catch {
    throw new ConversationApiError(null);
  }
  try {
    // 100件×16KiBの有効な本文はJSON escapeで6倍になり得る。
    const value = await readBoundedJson(response, 16 * 1024 * 1024);
    if (response.status === 200) return parse(value);
    // Chatの汎用エラーに操作identityはない。409でも本文やstatusから保存競合を推定しない。
    const error = object(value, ["error", "message", "diagnostics"]);
    if (
      response.ok || typeof error.error !== "string" ||
      typeof error.message !== "string" ||
      !Array.isArray(error.diagnostics)
    ) invalid();
  } catch {
    throw new ConversationApiError(response.status, true);
  }
  throw new ConversationApiError(response.status);
}

function base(scope: ConversationScope): string {
  return workspaceApiPath(scope.workspaceId, "/chat/conversations");
}
export async function openSubjectConversation(
  fetchFn: typeof fetch,
  scope: ConversationScope,
  signal: AbortSignal,
): Promise<ChatConversation> {
  const body: ChatCreateConversationRequest = {
    operation_id: conversationOperationId(scope.subjectId),
    subject_id: scope.subjectId,
  };
  return request(
    fetchFn,
    base(scope),
    signal,
    (value) => parseConversation(value, scope),
    body,
  );
}
export async function getConversationPage(
  fetchFn: typeof fetch,
  scope: ConversationScope,
  conversationId: string,
  after: number,
  signal: AbortSignal,
): Promise<ChatMessagePage> {
  const query = new URLSearchParams({
    after_sequence: String(after),
    limit: String(CHAT_LIMITS.maxPageLimit),
  });
  return request(
    fetchFn,
    `${base(scope)}/${encodeURIComponent(conversationId)}/messages?${query}`,
    signal,
    (value) => parseConversationPage(value, scope, conversationId, after),
  );
}
export async function sendConversationInput(
  fetchFn: typeof fetch,
  scope: ConversationScope,
  attempt: ConversationAttempt,
  signal: AbortSignal,
): Promise<ChatReceiveResponse> {
  const body: ChatUserMessageRequest = {
    operation_id: attempt.operationId,
    text: attempt.text,
    reply_to: attempt.replyTo,
    work_ref: attempt.workRef,
  };
  return request(
    fetchFn,
    `${base(scope)}/${encodeURIComponent(attempt.conversationId)}/messages`,
    signal,
    (value) => parseConversationReceive(value, scope, attempt),
    body,
  );
}

export function parseConversationReceive(
  value: unknown,
  scope: ConversationScope,
  attempt: ConversationAttempt,
): ChatReceiveResponse {
  const v = object(value, ["message", "delivery"]);
  const message = parseConversationMessage(
    v.message,
    scope,
    attempt.conversationId,
  );
  if (compareConversationInput(message, scope.accountId, attempt) !== "match") {
    invalid();
  }
  return { message, delivery: parseDelivery(v.delivery) };
}
