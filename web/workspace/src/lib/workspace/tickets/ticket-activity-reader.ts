import type { TicketEventDetail } from "#lib/generated/ticket-api.ts";
import { loadJson } from "#lib/workspace/api/http.ts";
import type { ActivityConversation, ActivityMember } from "./ticket-activity.ts";

type Principal = ActivityMember["principal"];
function record(value: unknown): Record<string, unknown> {
  if (!value || typeof value !== "object" || Array.isArray(value)) throw new Error("Invalid conversation object");
  return value as Record<string, unknown>;
}
function text(value: unknown): string {
  if (typeof value !== "string" || !value.trim() || /[\u0000-\u001f\u007f]/.test(value)) throw new Error("Invalid conversation text");
  return value;
}
function principal(value: unknown, labeled = false): Principal {
  const item = record(value);
  const field = item.kind === "user" ? "account_id" : item.kind === "subject" ? "subject_id" : null;
  if (!field || Object.keys(item).some(key => !["kind", field, ...(labeled ? ["display_name"] : [])].includes(key))) throw new Error("Invalid conversation principal");
  const id = text(item[field]);
  if (id !== id.trim() || new TextEncoder().encode(id).length > 256) throw new Error("Invalid conversation identity");
  return item.kind === "user" ? { kind: "user", account_id: id } : { kind: "subject", subject_id: id };
}
function key(value: Principal): string {
  return JSON.stringify([value.kind, value.kind === "user" ? value.account_id : value.subject_id]);
}

// T947公開Directoryのread-only境界。候補検索や書込を追加せず、未統合helperにも依存しない。
// membersにはcursor継続がない契約。形が変われば不完全な名簿を成功として返さない。
export function parseActivityMembers(value: unknown): ActivityMember[] {
  const page = record(value);
  if (Object.keys(page).some(field => !["candidates", "next_cursor"].includes(field)) || page.next_cursor !== null || !Array.isArray(page.candidates) || page.candidates.length > 1000) throw new Error("Invalid conversation member directory");
  const members = page.candidates.map(value => {
    const item = record(value);
    return { principal: principal(item, true), label: text(item.display_name) };
  });
  if (new Set(members.map(member => key(member.principal))).size !== members.length) throw new Error("Duplicate conversation member identity");
  return members;
}

export async function readActivityMembers(
  ticketPath: string,
  signal?: AbortSignal,
  fetcher: typeof fetch = fetch,
): Promise<ActivityMember[]> {
  const response = await loadJson(fetcher, `${ticketPath}/conversation-members`, { signal }, parseActivityMembers, {
    maxResponseBytes: 256 * 1024,
    diagnosticLabel: "Conversation members",
  });
  if (!response.data) throw new Error(response.error ?? "Conversation members unavailable");
  return response.data;
}

export function normalizeActivityConversation(
  members: readonly ActivityMember[] | null,
  events: readonly TicketEventDetail[],
): ActivityConversation {
  const posts = new Map<string, { author: Principal; replyTo: string | null }>();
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
      if (attributes.conversation_author.length > 4096) throw new Error("Invalid author");
      const author = principal(JSON.parse(attributes.conversation_author));
      let replyTo: string | null = null;
      if (attributes.reply_to !== undefined) {
        try { replyTo = text(attributes.reply_to); }
        catch { invalidPosts.add(post.event_ref); }
      }
      posts.set(post.event_ref, { author, replyTo });
    } catch {
      invalidPosts.add(post.event_ref);
    }
  }
  return { members, posts, invalidPosts };
}
