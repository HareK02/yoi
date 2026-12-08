// @vitest-environment happy-dom
import { cleanup, render, waitFor } from "@testing-library/svelte";
import { afterEach, expect, test } from "vitest";
import type { ChatMessage } from "#lib/generated/chat-api.ts";
import ConversationHistory from "./ConversationHistory.svelte";
import { conversationTime } from "./conversation-time.ts";

const saved = "2026-11-01T05:30:00.000Z";
function message(
  id: string,
  own: boolean,
  created_at: string | null = saved,
): ChatMessage {
  return {
    id,
    conversation_id: "c",
    sequence: own ? 1 : 2,
    created_at,
    sender: own
      ? { kind: "user", account_id: "a" }
      : { kind: "subject", subject_id: "s" },
    text: "same message text",
    operation_id: id,
    reply_to: null,
    work_ref: null,
    last_user_message_id: own ? id : "user",
  };
}
afterEach(cleanup);

test("saved timestamps stay beside each identity across additional history and rerender", async () => {
  const user = message("user", true);
  const subject = message("subject", false, "2026-11-01T06:30:00.000Z");
  const ui = render(ConversationHistory, {
    messages: [user],
    accountId: "a",
    subjectName: "Companion",
  });
  const original = ui.container.querySelector('[data-message-id="user"] time');
  expect(original?.getAttribute("datetime")).toBe(saved);
  await ui.rerender({ messages: [user, subject] });
  await waitFor(() =>
    expect(ui.container.querySelectorAll("time")).toHaveLength(2)
  );
  expect(ui.container.querySelector('[data-message-id="user"] time')).toBe(
    original,
  );
  for (const m of [user, subject]) {
    const row = ui.container.querySelector(
      `[data-message-id="${m.id}"] .chat-message-row`,
    )!;
    const time = row.querySelector("time")!;
    const expected = conversationTime(m.created_at)!;
    expect(time.getAttribute("datetime")).toBe(m.created_at);
    expect(time.textContent).toBe(expected.short);
    expect(time.getAttribute("title")).toBe(expected.full);
    expect(time.getAttribute("aria-label")).toBe(expected.full);
    // DOM順序と画面順序を揃え、本文の外側（自分は左、相手は右）へ置く。
    expect(row.firstElementChild === time).toBe(m.sender.kind === "user");
  }
  await ui.rerender({ messages: structuredClone([user, subject]) });
  expect(ui.container.querySelector('[data-message-id="user"] time')).toBe(
    original,
  );
  expect(original?.getAttribute("datetime")).toBe(saved);
});

test("missing invalid and unsaved timestamps never manufacture the current time", () => {
  const ui = render(ConversationHistory, {
    accountId: "a",
    subjectName: "Companion",
    messages: [
      message("missing", true, null),
      message("invalid", false, "not a date"),
    ],
    outgoing: [{
      request: {
        conversationId: "c",
        operationId: "pending",
        text: "pending",
        replyTo: null,
        workRef: null,
      },
      state: "sending",
    }],
  });
  expect(ui.container.querySelectorAll(".chat-message")).toHaveLength(3);
  expect(ui.container.querySelectorAll("time")).toHaveLength(0);
  for (
    const value of [
      null,
      undefined,
      "",
      "invalid",
      "2026-99-01T00:00:00Z",
      "2026-11-01T05:30:00",
      "2026-02-30T00:00:00Z",
      "2026-02-29T00:00:00Z",
      "2026-11-01T24:00:00Z",
      "2026-11-01T00:00:00+24:00",
    ]
  ) {
    expect(conversationTime(value)).toBeNull();
  }
});

test("explicit offsets retain their instant rather than interpreting them as local wall time", () => {
  const a = conversationTime(saved)!;
  const b = conversationTime("2026-11-01T01:30:00.000-04:00")!;
  expect(a.short).toBe(b.short);
  expect(a.full).toBe(b.full);
  expect(b.datetime).toBe("2026-11-01T01:30:00.000-04:00");
});
