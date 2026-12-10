import type {
  TicketAssignmentPrincipalSnapshot,
  TicketDetail,
  TicketEventDetail,
} from "#lib/generated/ticket-api.ts";

type ConversationPrincipal = Extract<
  TicketAssignmentPrincipalSnapshot,
  { kind: "user" | "subject" }
>;
function activityMemberKey(principal: ConversationPrincipal): string {
  return JSON.stringify([
    principal.kind,
    principal.kind === "user" ? principal.account_id : principal.subject_id,
  ]);
}

// APIの別wire型ではなく、認可済み会話readerから表示へ渡す接点。
// 表示名や旧Worker投稿からUser/Subjectのidentityを逆算しない。
export type ActivityMember = {
  principal: ConversationPrincipal;
  label: string;
};
export type ActivityConversation = {
  members: readonly ActivityMember[] | null;
  invalidPosts?: ReadonlySet<string>;
  posts: ReadonlyMap<
    string,
    { author: ConversationPrincipal; replyTo: string | null }
  >;
};
export type ActivitySource = {
  key: string;
  actor: string;
  actorKind: "user" | "subject" | "worker" | "recorded";
  kind: "comment" | "reply" | "self_report" | "report" | "participation";
  at: string | null;
  editedAt: string | null;
  excerpt: string;
  postRef: string | null;
  replyTo: string | null;
  historical: boolean;
};

function excerpt(value: string | null | undefined): string {
  const text = (value ?? "").replace(/\s+/g, " ").trim();
  const chars = Array.from(text);
  return chars.length > 180 ? `${chars.slice(0, 180).join("")}…` : text;
}

function recordedAuthor(
  post: Pick<TicketEventDetail, "author" | "author_worker_key">,
): {
  label: string;
  kind: ActivitySource["actorKind"];
} {
  if (post.author?.startsWith("worker:")) {
    return {
      label: post.author_worker_key && /^W-[0-9]+$/.test(post.author_worker_key)
        ? post.author_worker_key
        : "Worker (reference unavailable)",
      kind: "worker",
    };
  }
  return { label: post.author || "Unknown author", kind: "recorded" };
}

// 投稿は観測できた会話・結果の出典であり、現在の実行や成果の充足を証明しない。
// Worker関与履歴・生存・配送ACKはこのprojectionへの入力にしない。
export function projectTicketActivity(
  ticket: TicketDetail,
  posts: readonly TicketEventDetail[],
  conversation?: ActivityConversation,
): ActivitySource[] {
  const members = new Map(
    conversation?.members?.map(
      (member) => [activityMemberKey(member.principal), member],
    ),
  );
  const authors = new Set<string>();
  const sources: ActivitySource[] = [];
  const seen = new Set<string>();
  for (const post of posts) {
    if (seen.has(post.event_ref) || post.is_initial) continue;
    seen.add(post.event_ref);
    if (post.kind !== "comment" && post.kind !== "implementation_report") {
      continue;
    }
    const context = conversation?.posts.get(post.event_ref);
    const member = context
      ? members.get(activityMemberKey(context.author))
      : undefined;
    if (member) authors.add(activityMemberKey(member.principal));
    const author = recordedAuthor(post);
    sources.push({
      key: `post:${post.event_ref}`,
      actor: member?.label ?? author.label,
      actorKind: context?.author.kind ?? author.kind,
      kind: post.kind === "implementation_report"
        ? "report"
        : context?.replyTo
        ? "reply"
        : "comment",
      at: post.at ?? null,
      editedAt: post.edited_at ?? null,
      excerpt: excerpt(post.body),
      postRef: post.event_ref,
      replyTo: context?.replyTo ?? null,
      historical: false,
    });
  }
  // detailの結果抜粋は最新履歴の取得範囲外にもある。本文・現在活動の補完はしない。
  for (const report of ticket.implementation_reports) {
    if (seen.has(report.event_ref)) continue;
    seen.add(report.event_ref);
    const author = recordedAuthor({
      author: report.author,
      author_worker_key: null,
    });
    sources.push({
      key: `post:${report.event_ref}`,
      actor: author.label,
      actorKind: author.kind,
      kind: "report",
      at: report.at ?? null,
      editedAt: null,
      excerpt: excerpt(report.excerpt),
      postRef: report.event_ref,
      replyTo: null,
      historical: false,
    });
  }
  for (const row of ticket.assignment_tracking) {
    // 他Ticketの行を現在画面の申告として表示しない。
    if (row.ticket_id !== ticket.id || !row.tracking) continue;
    const member = row.principal.kind === "subject"
      ? members.get(activityMemberKey(row.principal))
      : undefined;
    sources.push({
      key: `handling:${row.assignment_id}`,
      actor: member?.label ??
        (row.principal.kind === "subject"
          ? "Assigned Subject"
          : "Legacy assignee"),
      actorKind: row.principal.kind === "subject" ? "subject" : "recorded",
      kind: "self_report",
      at: row.updated_at ?? null,
      editedAt: null,
      excerpt: `${row.tracking.status} — ${
        excerpt(
          row.tracking.progress || row.tracking.result ||
            row.tracking.waiting_reason || row.tracking.next_action,
        ) || "No report text"
      }`,
      postRef: null,
      replyTo: null,
      historical: !row.current || row.release != null,
    });
  }
  for (const member of members.values()) {
    if (authors.has(activityMemberKey(member.principal))) continue;
    sources.push({
      key: `member:${activityMemberKey(member.principal)}`,
      actor: member.label,
      actorKind: member.principal.kind,
      kind: "participation",
      at: null,
      editedAt: null,
      excerpt:
        "No authored post in the loaded conversation. Current activity unknown.",
      postRef: null,
      replyTo: null,
      historical: false,
    });
  }
  return sources.sort((a, b) => {
    const time = (source: ActivitySource) =>
      source.at && Number.isFinite(Date.parse(source.at))
        ? Date.parse(source.at)
        : -Infinity;
    return time(b) - time(a) || a.key.localeCompare(b.key);
  });
}

export function activityKindLabel(source: ActivitySource): string {
  switch (source.kind) {
    case "comment":
      return "Comment saved";
    case "reply":
      return "Reply saved";
    case "report":
      return "Report saved (not independently verified)";
    case "self_report":
      return source.historical
        ? "Past delegation · last self-report"
        : "Last self-report (not live activity)";
    case "participation":
      return "Participation only";
  }
}
