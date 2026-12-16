// 会話の正本や配送queueではなく、同じtabでの明示再送に必要な全入力だけを保持する。
// 送信結果が不明な間は次の要求で上書きせず、本文の後続編集とは分離する。
import { chatHasText, type ChatMessage } from '#lib/generated/chat-api.ts';

export type ConversationScope = Readonly<{
  workspaceId: string;
  subjectId: string;
  accountId: string;
}>;

export type ConversationAttempt = Readonly<{
  conversationId: string;
  operationId: string;
  text: string;
  replyTo: string | null;
  workRef: string | null;
}>;

// 検証済みの同一Workspace・Subject内で、保存側と同じ送信者別の操作キーと全入力を照合する。
// ACKでは完全一致だけを採用し、競合の確定には正本の履歴を使う。
export function compareConversationInput(
  message: ChatMessage,
  accountId: string,
  request: ConversationAttempt,
): 'unrelated' | 'match' | 'conflict' {
  if (message.sender.kind !== 'user' || message.sender.account_id !== accountId ||
      message.conversation_id !== request.conversationId || message.operation_id !== request.operationId) {
    return 'unrelated';
  }
  return message.text === request.text && message.reply_to === request.replyTo && message.work_ref === request.workRef
    ? 'match' : 'conflict';
}

type AttemptStorage = Pick<Storage, "getItem" | "setItem" | "removeItem">;

export function conversationOperationId(subjectId: string): string {
  // createのoperationはAccount/Workspaceに束縛される。再訪・別tabでも同じ会話を解決する。
  return `web-subject-conversation/v1/${subjectId}`;
}

export function conversationAttemptKey(scope: ConversationScope): string {
  return `yoi.conversation-attempt:${
    JSON.stringify([scope.workspaceId, scope.subjectId, scope.accountId])
  }`;
}

function record(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function exact(value: Record<string, unknown>, keys: string[]): boolean {
  return Object.keys(value).length === keys.length &&
    keys.every((key) => key in value);
}

export function isConversationIdentifier(value: unknown): value is string {
  return typeof value === "string" && chatHasText(value) &&
    new TextEncoder().encode(value).length <= 512 &&
    !/[\u0000-\u001f\u007f-\u009f]/u.test(value);
}

function nullableId(value: unknown): value is string | null {
  return value === null || isConversationIdentifier(value);
}

export function readConversationAttempt(
  storage: Pick<AttemptStorage, "getItem">,
  scope: ConversationScope,
): ConversationAttempt | null {
  const raw = storage.getItem(conversationAttemptKey(scope));
  if (raw === null) return null;
  const value: unknown = JSON.parse(raw);
  if (
    !record(value) || !exact(value, ["version", "scope", "attempt"]) ||
    value.version !== 1 ||
    !record(value.scope) ||
    !exact(value.scope, ["workspaceId", "subjectId", "accountId"]) ||
    value.scope.workspaceId !== scope.workspaceId ||
    value.scope.subjectId !== scope.subjectId ||
    value.scope.accountId !== scope.accountId || !record(value.attempt)
  ) {
    throw new Error(
      "Saved send input cannot be read. Do not replace it with a new send.",
    );
  }
  const attempt = value.attempt;
  if (
    !exact(attempt, [
      "conversationId",
      "operationId",
      "text",
      "replyTo",
      "workRef",
    ]) ||
    !isConversationIdentifier(attempt.conversationId) || !isConversationIdentifier(attempt.operationId) ||
    typeof attempt.text !== "string" ||
    !chatHasText(attempt.text) || !nullableId(attempt.replyTo) ||
    !nullableId(attempt.workRef)
  ) {
    throw new Error(
      "Saved send input is invalid. Do not replace it with a new send.",
    );
  }
  return Object.freeze({
    conversationId: attempt.conversationId,
    operationId: attempt.operationId,
    text: attempt.text,
    replyTo: attempt.replyTo,
    workRef: attempt.workRef,
  });
}

function sameAttempt(a: ConversationAttempt, b: ConversationAttempt): boolean {
  return a.conversationId === b.conversationId &&
    a.operationId === b.operationId &&
    a.text === b.text && a.replyTo === b.replyTo && a.workRef === b.workRef;
}

export function saveConversationAttempt(
  storage: AttemptStorage,
  scope: ConversationScope,
  attempt: ConversationAttempt,
): void {
  const saved = readConversationAttempt(storage, scope);
  if (saved !== null && !sameAttempt(saved, attempt)) {
    throw new Error("Resolve the saved send before starting another send.");
  }
  storage.setItem(
    conversationAttemptKey(scope),
    JSON.stringify({ version: 1, scope, attempt }),
  );
}

export function clearConversationAttempt(
  storage: AttemptStorage,
  scope: ConversationScope,
  expected: ConversationAttempt,
): void {
  const saved = readConversationAttempt(storage, scope);
  if (saved !== null && !sameAttempt(saved, expected)) {
    throw new Error("The saved send changed. It has not been cleared.");
  }
  storage.removeItem(conversationAttemptKey(scope));
}
