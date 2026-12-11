import { deepStrictEqual as assertEquals } from "node:assert/strict";
declare const Deno: { test(name: string, fn: () => void): void };
import { editMentions, mentionQuery, mentionRecipients, type DraftMention } from "./mention-draft.ts";
const user = { kind: "user" as const, account_id: "account-a", display_name: "Mika" };
const subject = { kind: "subject" as const, subject_id: "subject-a", display_name: "Mika" };
const first: DraftMention = { start: 0, end: 5, text: "@Mika", candidate: user };
const second: DraftMention = { start: 6, end: 11, text: "@Mika", candidate: subject };

Deno.test("mention edits shift unaffected identities and remove only the edited occurrence, including equal names", () => {
  const body = "@Mika @Mika";
  assertEquals(editMentions(body, "See " + body, [first, second], { start: 0, end: 0 }).map(({ start, candidate }) => [start, candidate]), [[4, user], [10, subject]]);
  assertEquals(editMentions(body, " @Mika", [first, second], { start: 0, end: 5 }), [{ ...second, start: 1, end: 6 }]);
  assertEquals(editMentions(body, "@Mika ", [first, second], { start: 6, end: 11 }), [first]);
  assertEquals(editMentions(body, "@Mi @Mika", [first, second], { start: 3, end: 5 }), [{ ...second, start: 4, end: 9 }]);
  assertEquals(editMentions(body, body, [first, second], { start: 0, end: 5 }), [second]);
});
Deno.test("only selected spans produce typed recipients; repeated identity deduplicates but same-name identities do not", () => {
  assertEquals(mentionRecipients([first, second, { ...first, start: 12, end: 17 }]), [user, subject]);
  assertEquals(mentionRecipients(editMentions("@Mika", "@Mika @Mika", [first], { start: 5, end: 5 })), [user]);
  assertEquals(mentionRecipients([]), []);
});
Deno.test("mention queries respect caret, email boundaries and confirmed spans", () => {
  assertEquals(mentionQuery("Hello @Mi later", 9, []), { start: 6, end: 9, query: "mi" });
  assertEquals(mentionQuery("mail@Mi", 7, []), null);
  assertEquals(mentionQuery("@Mika", 5, [first]), null);
  assertEquals(mentionQuery("@Mika\nordinary", 14, []), null);
  assertEquals(mentionQuery("@山", 2, []), { start: 0, end: 2, query: "山" });
});
