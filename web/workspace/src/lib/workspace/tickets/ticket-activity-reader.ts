import type { TicketEventDetail } from "#lib/generated/ticket-api.ts";
import { loadJson } from "#lib/workspace/api/http.ts";
import {
  conversationIdentity,
  parseConversationCandidates,
} from "#lib/workspace/api/ticket-conversation.ts";
import type {
  ActivityConversation,
  ActivityMember,
} from "./ticket-activity.ts";

function record(value: unknown): Record<string, unknown> {
  if (!value || typeof value !== "object" || Array.isArray(value)) {
    throw new Error("Invalid conversation object");
  }
  return value as Record<string, unknown>;
}
function text(value: unknown): string {
  if (
    typeof value !== "string" || !value.trim() ||
    /[\u0000-\u001f\u007f]/.test(value)
  ) throw new Error("Invalid conversation text");
  return value;
}

// 名簿のcursor継続はない。共通parserでwireを読み、不完全な名簿を空の成功にしない。
export function parseActivityMembers(value: unknown): ActivityMember[] {
  const page = record(value);
  if (page.next_cursor !== null) {
    throw new Error("Invalid conversation member directory");
  }
  return parseConversationCandidates(page).candidates.map((item) => ({
    principal: conversationIdentity(item),
    label: item.display_name,
  }));
}

export async function readActivityMembers(
  ticketPath: string,
  signal?: AbortSignal,
  fetcher: typeof fetch = fetch,
): Promise<ActivityMember[]> {
  const response = await loadJson(
    fetcher,
    `${ticketPath}/conversation-members`,
    { signal },
    parseActivityMembers,
    {
      maxResponseBytes: 256 * 1024,
      diagnosticLabel: "Conversation members",
    },
  );
  if (!response.data) {
    throw new Error(response.error ?? "Conversation members unavailable");
  }
  return response.data;
}

export function normalizeActivityConversation(
  members: readonly ActivityMember[] | null,
  events: readonly TicketEventDetail[],
): ActivityConversation {
  const posts = new Map<
    string,
    { author: ActivityMember["principal"]; replyTo: string | null }
  >();
  const invalidPosts = new Set<string>();
  for (const post of events) {
    if (post.kind !== "comment") continue;
    const attributes = post.attributes;
    // label、旧Worker、mentionsや内部原入力からauthorを復元しない。
    if (!attributes.conversation_author) {
      if (attributes.reply_to !== undefined) invalidPosts.add(post.event_ref);
      continue;
    }
    try {
      if (attributes.conversation_author.length > 4096) {
        throw new Error("Invalid author");
      }
      const author = conversationIdentity(
        JSON.parse(attributes.conversation_author),
      );
      let replyTo: string | null = null;
      if (attributes.reply_to !== undefined) {
        try {
          replyTo = text(attributes.reply_to);
        } catch {
          invalidPosts.add(post.event_ref);
        }
      }
      posts.set(post.event_ref, { author, replyTo });
    } catch {
      invalidPosts.add(post.event_ref);
    }
  }
  return { members, posts, invalidPosts };
}
