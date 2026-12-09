import {
  workspaceApiJson,
  workspaceApiJsonWithBody,
  workspaceApiPath,
} from "./http.ts";
import {
  type ObservedOperation,
  observeOperation,
} from "./ticket-operations.ts";

export type ConversationIdentity =
  | { kind: "user"; account_id: string }
  | { kind: "subject"; subject_id: string };
export type ConversationCandidate = ConversationIdentity & {
  display_name: string;
};
export type ConversationCandidates = {
  candidates: ConversationCandidate[];
  next_cursor: string | null;
};
export type ConversationCommentReceipt = {
  ticket_id: string;
  event_ref: string;
  operation_key: string;
  author: ConversationIdentity;
  body: string;
  mentions: ConversationIdentity[];
  reply_to: string | null;
  at: string;
};
export type ConversationMention = ConversationIdentity & {
  display_name?: string;
};
const MAX_RESPONSE_BYTES = 256 * 1024;
// 原入力を含むreceiptは、1MiB本文のJSON escapeによる増加も受け取れる上限にする。
const MAX_RECEIPT_RESPONSE_BYTES = 8 * 1024 * 1024;

function record(value: unknown): Record<string, unknown> {
  if (!value || typeof value !== "object" || Array.isArray(value)) {
    throw new Error("Invalid conversation response");
  }
  return value as Record<string, unknown>;
}
function text(value: unknown): string {
  if (typeof value !== "string" || !value.trim()) {
    throw new Error("Invalid conversation field");
  }
  return value;
}
export function conversationIdentity(value: unknown): ConversationIdentity {
  const item = record(value);
  if (item.kind === "user") {
    return { kind: "user", account_id: text(item.account_id) };
  }
  if (item.kind === "subject") {
    return { kind: "subject", subject_id: text(item.subject_id) };
  }
  throw new Error("Invalid conversation identity");
}
export function conversationIdentityKey(
  identity: ConversationIdentity,
): string {
  return JSON.stringify([
    identity.kind,
    identity.kind === "user" ? identity.account_id : identity.subject_id,
  ]);
}
export function parseConversationCandidates(
  value: unknown,
): ConversationCandidates {
  const page = record(value);
  if (!Array.isArray(page.candidates) || page.candidates.length > 1000) {
    throw new Error("Invalid conversation candidates");
  }
  const candidates = page.candidates.map((value): ConversationCandidate => {
    const item = record(value);
    return {
      ...conversationIdentity(item),
      display_name: text(item.display_name),
    };
  });
  const keys = candidates.map(conversationIdentityKey);
  if (new Set(keys).size !== keys.length) {
    throw new Error("Duplicate conversation candidate identity");
  }
  return {
    candidates,
    next_cursor: page.next_cursor == null ? null : text(page.next_cursor),
  };
}
export function parseConversationCommentReceipt(
  value: unknown,
): ConversationCommentReceipt {
  const receipt = record(value);
  if (
    Object.keys(receipt).some((key) =>
      ![
        "ticket_id",
        "event_ref",
        "operation_key",
        "author",
        "body",
        "mentions",
        "reply_to",
        "at",
      ].includes(key)
    ) ||
    !Array.isArray(receipt.mentions) || receipt.mentions.length > 100 ||
    !(receipt.reply_to === null || typeof receipt.reply_to === "string")
  ) throw new Error("Invalid comment receipt");
  return {
    ticket_id: text(receipt.ticket_id),
    event_ref: text(receipt.event_ref),
    operation_key: text(receipt.operation_key),
    author: conversationIdentity(receipt.author),
    body: text(receipt.body),
    mentions: receipt.mentions.map(conversationIdentity),
    reply_to: receipt.reply_to === null ? null : text(receipt.reply_to),
    at: text(receipt.at),
  };
}

export function conversationCommentOperation(
  workspaceId: string,
  ticketId: string,
  operationKey: string,
  body: string,
  recipients: readonly ConversationIdentity[],
  replyTo: string | null,
): ObservedOperation {
  if (!body.trim()) throw new Error("Comment body is required");
  const identities = new Map<string, ConversationIdentity>();
  for (const recipient of recipients) {
    const identity = conversationIdentity(recipient);
    identities.set(conversationIdentityKey(identity), identity);
  }
  return observeOperation(
    `${ticketPath(workspaceId, ticketId)}/conversation-comments`,
    "POST",
    {
      operation_key: text(operationKey),
      body,
      mentions: [...identities.values()],
      reply_to: replyTo === null ? null : text(replyTo),
    },
  );
}
function ticketPath(workspaceId: string, ticketId: string): string {
  return workspaceApiPath(
    workspaceId,
    `/tickets/${encodeURIComponent(ticketId)}`,
  );
}
export function createTicketConversationClient() {
  return {
    members(workspaceId: string, ticketId: string) {
      return workspaceApiJson(
        `${ticketPath(workspaceId, ticketId)}/conversation-members`,
        parseConversationCandidates, MAX_RESPONSE_BYTES,
      );
    },
    candidates(workspaceId: string, ticketId: string, cursor: string | null) {
      const query = cursor === null
        ? ""
        : `?${new URLSearchParams({ cursor })}`;
      return workspaceApiJson(
        `${ticketPath(workspaceId, ticketId)}/conversation-candidates${query}`,
        parseConversationCandidates,
        MAX_RESPONSE_BYTES,
      );
    },
    comment(operation: ObservedOperation) {
      return workspaceApiJsonWithBody(
        operation.path,
        { method: operation.method, body: operation.body },
        parseConversationCommentReceipt,
        MAX_RECEIPT_RESPONSE_BYTES,
      );
    },
  };
}

export function conversationPostContext(attributes: Record<string, string>): {
  replyTo: string | null;
  mentions: ConversationMention[];
  invalid: boolean;
} {
  try {
    const replyTo = attributes.reply_to ? text(attributes.reply_to) : null;
    const values: unknown = attributes.mentions
      ? JSON.parse(attributes.mentions)
      : [];
    if (!Array.isArray(values) || values.length > 1000) {
      throw new Error("Invalid mentions");
    }
    const mentions = values.map((value): ConversationMention => {
      const item = record(value);
      return {
        ...conversationIdentity(item),
        ...(item.display_name === undefined
          ? {}
          : { display_name: text(item.display_name) }),
      };
    });
    return { replyTo, mentions, invalid: false };
  } catch {
    return { replyTo: null, mentions: [], invalid: true };
  }
}
