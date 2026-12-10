import { conversationIdentityKey, type ConversationCandidate } from "../api/ticket-conversation.ts";

export type DraftMention = {
  start: number;
  end: number;
  text: string;
  candidate: ConversationCandidate;
};
export type DraftEdit = { start: number; end: number };

export function mentionIdentityLabel(candidate: ConversationCandidate): string {
  return `${candidate.kind === "user" ? "User" : "Subject"} · ${candidate.kind === "user" ? candidate.account_id : candidate.subject_id}`;
}

// 本文の変更範囲に触れた確定mentionは解除する。似た表示名や貼付文字列からidentityを再推測しない。
export function editMentions(previous: string, next: string, mentions: DraftMention[], edit?: DraftEdit): DraftMention[] {
  if (previous === next && !edit) return mentions;
  let start = edit?.start ?? 0;
  let end = edit?.end ?? previous.length;
  if (!edit) {
    while (start < previous.length && start < next.length && previous[start] === next[start]) start++;
    while (end > start && end + next.length - previous.length > start && previous[end - 1] === next[end + next.length - previous.length - 1]) end--;
  }
  const delta = next.length - previous.length;
  return mentions.flatMap((mention) => {
    if (mention.end <= start) return [mention];
    if (mention.start >= end) return [{ ...mention, start: mention.start + delta, end: mention.end + delta }];
    return [];
  }).filter((mention) => next.slice(mention.start, mention.end) === mention.text);
}

export function mentionQuery(body: string, caret: number, mentions: DraftMention[]): { start: number; end: number; query: string } | null {
  if (mentions.some((mention) => caret > mention.start && caret <= mention.end)) return null;
  const prefix = body.slice(0, caret);
  const match = /(?:^|[\s([{])@([^@\n]{0,80})$/.exec(prefix);
  if (!match) return null;
  const start = caret - match[1].length - 1;
  if (mentions.some((mention) => start < mention.end && caret > mention.start)) return null;
  return { start, end: caret, query: match[1].toLocaleLowerCase() };
}

export function mentionRecipients(mentions: DraftMention[]): ConversationCandidate[] {
  return [...new Map(mentions.map((mention) => [conversationIdentityKey(mention.candidate), mention.candidate])).values()];
}
