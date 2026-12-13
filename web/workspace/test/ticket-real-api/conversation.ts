import { parseTicketDetail } from "#lib/workspace/api/ticket-browser.ts";
import {
  conversationIdentity,
  conversationIdentityKey,
  conversationPostContext,
  parseConversationCandidates,
  parseConversationCommentReceipt,
} from "#lib/workspace/api/ticket-conversation.ts";
import {
  notificationHref,
  parseNotificationPage,
} from "#lib/workspace/notifications/api.ts";

// 通常Rust testの成功ログをstdinで受ける。bodyは隔離DBの認可済みrouter応答の
// 生文字列であり、欠落したfeedをfixture JSONや既定値で補完しない。
// 認証情報・DBパスを含めず、稼働Workspaceの応答を保存/再利用しない。
function assert(value: unknown, message: string): asserts value {
  if (!value) throw new Error(message);
}
function body(wire: Record<string, unknown>, key: string): unknown {
  const raw = wire[key];
  assert(typeof raw === "string", `Missing actual HTTP body: ${key}`);
  return JSON.parse(raw);
}

export function assertConversationResponses(wire: Record<string, unknown>) {
  assert(typeof wire.workspace_id === "string", "Missing Workspace scope");
  assert(typeof wire.expected_reply_to === "string", "Missing saved reply ref");
  assert(
    typeof wire.expected_member_notice === "string",
    "Missing saved mixed-mention ref",
  );
  const detail = parseTicketDetail(body(wire, "detail"));
  const members = parseConversationCandidates(body(wire, "members"));
  const receipt = parseConversationCommentReceipt(body(wire, "receipt"));
  const ownerFeed = parseNotificationPage(body(wire, "owner_feed"));
  const memberFeed = parseNotificationPage(body(wire, "member_feed"));
  assert(receipt.ticket_id === detail.id, "Receipt/Ticket mismatch");
  assert(receipt.reply_to === wire.expected_reply_to, "Reply context lost");
  const post = detail.events.find((event) =>
    event.event_ref === receipt.event_ref
  );
  assert(post, "Persisted reply missing from real HTTP detail");
  assert(post.body === receipt.body, "Receipt/persisted reply text mismatch");
  assert(
    conversationIdentityKey(conversationIdentity(
      JSON.parse(post.attributes.conversation_author),
    )) === conversationIdentityKey(receipt.author),
    "Stable post author lost in public projection",
  );
  const context = conversationPostContext(post.attributes);
  assert(
    !context.invalid,
    "Production mention/reply parser rejected real post",
  );
  assert(context.replyTo === receipt.reply_to, "Public reply ref lost");
  assert(
    JSON.stringify(context.mentions.map(conversationIdentityKey)) ===
      JSON.stringify(receipt.mentions.map(conversationIdentityKey)),
    "Public mention identities differ from admitted input",
  );
  const observed = new Set<string>();
  for (const event of detail.events) {
    if (!event.attributes.conversation_author) continue;
    observed.add(conversationIdentityKey(conversationIdentity(
      JSON.parse(event.attributes.conversation_author),
    )));
    const parsed = conversationPostContext(event.attributes);
    assert(!parsed.invalid, "Invalid persisted conversation context");
    for (const mention of parsed.mentions) {
      observed.add(conversationIdentityKey(mention));
    }
    assert(
      !("conversation_comment_input" in event.attributes),
      "Private original input leaked into public projection",
    );
  }
  const memberKeys = members.candidates.map(conversationIdentityKey);
  assert(memberKeys.length === 4, "Expected both Users and both Subjects");
  assert(
    memberKeys.length === observed.size &&
      memberKeys.every((key) => observed.has(key)),
    "Member directory differs from saved stable authors/mentions",
  );
  assert(
    ownerFeed.items.length === 2,
    "Missing User-only Subject notifications",
  );
  assert(
    memberFeed.items.length === 1,
    "Missing mixed User/Subject notification",
  );
  assert(
    memberFeed.items[0].target.event_ref === wire.expected_member_notice &&
      ownerFeed.items[0].target.event_ref === wire.expected_reply_to,
    "Personal feed does not retain addressed source posts",
  );
  const ownerRefs = new Set(
    ownerFeed.items.map((item) => item.target.event_ref),
  );
  assert(
    memberFeed.items.every((item) => !ownerRefs.has(item.target.event_ref)),
    "One User received the other User's personal notification",
  );
  for (const feed of [ownerFeed, memberFeed]) {
    assert(feed.workspace_id === wire.workspace_id, "Feed Workspace mismatch");
    assert(feed.next_cursor === null, "Unexpected incomplete fixture feed");
    for (const item of feed.items) {
      assert(
        item.target.ticket_ref === detail.resource_key,
        "Feed Ticket mismatch",
      );
      const href = new URL(
        notificationHref(wire.workspace_id, item),
        "https://fixture.invalid",
      );
      assert(
        href.searchParams.get("post") === item.target.event_ref,
        "Post link lost",
      );
    }
  }
}

if (import.meta.main) {
  const log = await new Response(Deno.stdin.readable).text();
  const marker = log.includes("USER_NOTIFICATION_HTTP_CONTRACT=")
    ? "USER_NOTIFICATION_HTTP_CONTRACT="
    : "T947_CONVERSATION_CONTRACT=";
  const records = log.split("\n").filter((line) => line.includes(marker));
  assert(
    records.length === 1,
    "Expected exactly one actual HTTP fixture record",
  );
  const line = records[0];
  const wire = JSON.parse(line.slice(line.indexOf(marker) + marker.length));
  if (marker === "USER_NOTIFICATION_HTTP_CONTRACT=") {
    const feed = parseNotificationPage(wire.feed);
    assert(
      feed.workspace_id === wire.workspace_id && feed.items.length === 1,
      "Actual personal feed missing",
    );
    const item = feed.items[0];
    assert(
      item.target.event_ref === wire.post.event_ref,
      "Saved notification and fetched post differ",
    );
    const href = new URL(
      notificationHref(wire.workspace_id, item),
      "https://fixture.invalid",
    );
    assert(
      href.searchParams.get("post") === wire.post.event_ref,
      "Production notification navigation lost the post",
    );
  } else {
    assertConversationResponses(wire);
  }
  console.log(
    "real conversation/notification HTTP bodies → production Web parsers passed",
  );
}
