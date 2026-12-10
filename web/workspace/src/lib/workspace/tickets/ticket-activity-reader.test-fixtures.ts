import { activityFixture } from "./ticket-activity.test-fixtures.ts";

// 公開HTTP contractのfixture。Tool ShowTicketや実Backendの認可/保存を代替した証拠ではない。
export function activityWireFixture() {
  const { ticket, conversation } = activityFixture();
  const members = conversation.members!;
  const directory = {
    candidates: members.map((member) => ({
      ...member.principal,
      display_name: member.label,
    })),
    next_cursor: null,
  };
  ticket.events = ticket.events.map((post) => {
    const context = conversation.posts.get(post.event_ref);
    const member = members.find((member) =>
      JSON.stringify(member.principal) === JSON.stringify(context?.author)
    );
    return context
      ? {
        ...post,
        author: member?.label ?? "Unavailable author",
        attributes: {
          conversation_author: JSON.stringify(context.author),
          ...(context.replyTo ? { reply_to: context.replyTo } : {}),
          mentions: JSON.stringify([]),
        },
      }
      : post;
  });
  return { ticket, directory };
}
