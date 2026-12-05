// @vitest-environment happy-dom
import { cleanup, fireEvent, render, waitFor } from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import type { ChatMessage } from "#lib/generated/chat-api.ts";
import ConversationHistory from "./ConversationHistory.svelte";
import {
  conversationDraftKey,
  readConversationDraft,
  saveConversationDraft,
} from "./conversation-draft.ts";
import { conversationMessageView, type ConversationOutgoing } from "./conversation-view.ts";
import {
  captureTranscriptAnchor,
  followTranscriptTail,
  restoreTranscriptAnchor,
} from "#lib/workspace/transcript/scroll.ts";

// happy-domはWeb Animations非対応。ボタンの描画・配置はChromiumで検証する。
vi.mock("svelte/motion", () => ({ prefersReducedMotion: { current: true } }));

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  sessionStorage.clear();
});
const props = { accountId: "a", subjectName: "Companion" };
function message(n: number, text = `reply ${n}`, own = false): ChatMessage {
  return {
    id: `m${n}`,
    conversation_id: "c",
    sequence: n,
    created_at: "2026-11-01T05:30:00.000Z",
    text,
    sender: own ? { kind: "user", account_id: "a" } : { kind: "subject", subject_id: "s" },
    operation_id: `op${n}`,
    reply_to: null,
    work_ref: null,
    last_user_message_id: null,
  };
}

test("public messages use identity-based bubbles and safe shared Markdown, never sender-kind alone for ownership", async () => {
  const own = message(1, "**own**\n\n`code`", true);
  const other = { ...message(2), sender: { kind: "user" as const, account_id: "different" } };
  expect(conversationMessageView(other, props.accountId, props.subjectName).own).toBe(false);
  const ui = render(ConversationHistory, {
    ...props,
    messages: [
      own,
      other,
      message(3, "<script>alert(1)</script>\n\n[unsafe](javascript:alert(1))"),
    ],
  });
  await waitFor(() => expect(ui.container.querySelector(".own strong")?.textContent).toBe("own"));
  expect(ui.container.querySelectorAll(".chat-message.own")).toHaveLength(1);
  expect(ui.queryByText('You', { exact: true })).toBeNull();
  expect(ui.queryByText('Companion', { exact: true })).toBeNull();
  expect(ui.queryByText('Participant', { exact: true })).toBeNull();
  expect(ui.getByRole('listitem', { name: 'You' }).textContent).toContain('own');
  expect(ui.getByRole('listitem', { name: 'Companion' }).textContent).toContain('unsafe');
  expect(ui.container.querySelector(".own code")?.textContent).toBe("code");
  expect(ui.container.querySelector("script")).toBeNull();
  expect(ui.container.querySelector('a[href^="javascript:"]')).toBeNull();
});

test('delivery stays below its own bubble, retries its operation, and does not treat a saved message as delivered', async () => {
  const saved = message(1, 'identical text', true);
  const outgoing: ConversationOutgoing[] = [{
    request: { conversationId: 'c', operationId: 'pending', text: 'identical text', replyTo: null, workRef: null },
    state: 'retry',
  }];
  const onretry = vi.fn();
  const ui = render(ConversationHistory, { ...props, messages: [saved], outgoing, onretry });
  expect(ui.container.querySelectorAll('.chat-message')).toHaveLength(2);
  expect(ui.container.querySelector('[data-message-id="m1"] .chat-delivery')).toBeNull();
  const retry = ui.getByRole('button', { name: 'Retry message' });
  expect(retry.closest('[data-local]')).not.toBeNull();
  expect(retry.closest('.chat-bubble')).toBeNull();
  expect(retry.querySelector('svg')).not.toBeNull();
  expect(retry.textContent?.trim()).toBe('');
  await fireEvent.click(retry);
  expect(onretry).toHaveBeenCalledWith('pending');
  await ui.rerender({ retryDisabled: true });
  expect((retry as HTMLButtonElement).disabled).toBe(true);
  await fireEvent.click(retry);
  expect(onretry).toHaveBeenCalledTimes(1);

  const confirmed = { ...message(2, 'identical text', true), operation_id: 'pending' };
  await ui.rerender({ messages: [saved, confirmed] });
  expect(ui.container.querySelectorAll('.chat-message')).toHaveLength(2);
  expect(ui.container.querySelector('[data-local]')).toBeNull();
  expect(ui.getByRole('button', { name: 'Retry message' }).closest('li')?.dataset.messageId).toBe('m2');
  await ui.rerender({ outgoing: [{ ...outgoing[0], state: 'delivered' }] });
  const delivered = ui.getByText('delivered');
  expect(delivered.closest('li')?.dataset.messageId).toBe('m2');
  expect(delivered.closest('.chat-bubble')).toBeNull();
  expect(ui.queryByRole('button', { name: 'Retry message' })).toBeNull();
});

test('only the latest own input shows delivered, until a Subject reply observes it', async () => {
  const first = message(1, 'first input', true);
  const latest = message(2, 'latest input', true);
  const outgoing: ConversationOutgoing[] = [first, latest].map(input => ({
    request: { conversationId: 'c', operationId: input.operation_id, text: input.text, replyTo: null, workRef: null },
    state: 'delivered',
  }));
  const ui = render(ConversationHistory, { ...props, messages: [first, latest], outgoing });
  expect(ui.getAllByText('delivered')).toHaveLength(1);
  expect(ui.getByText('delivered').closest('li')?.dataset.messageId).toBe(latest.id);
  const olderReply = { ...message(3), last_user_message_id: first.id, reply_to: first.id };
  await ui.rerender({ messages: [first, latest, olderReply] });
  expect(ui.getByText('delivered').closest('li')?.dataset.messageId).toBe(latest.id);
  const currentReply = { ...message(4), last_user_message_id: latest.id, reply_to: first.id };
  await ui.rerender({ messages: [first, latest, olderReply, currentReply] });
  expect(ui.queryByText('delivered')).toBeNull();
  await ui.rerender({ messages: [first, latest, olderReply, currentReply, message(5, 'new input', true)] });
  expect(ui.queryByText('delivered')).toBeNull();
});

test('a newer local send hides older delivered labels without hiding sending or retry', async () => {
  const first = message(1, 'first input', true);
  const delivered: ConversationOutgoing = {
    request: { conversationId: 'c', operationId: first.operation_id, text: first.text, replyTo: null, workRef: null },
    state: 'delivered',
  };
  const pending: ConversationOutgoing = {
    request: { ...delivered.request, operationId: 'new-input', text: 'new input' }, state: 'sending',
  };
  const ui = render(ConversationHistory, { ...props, messages: [first], outgoing: [delivered, pending] });
  expect(ui.queryByText('delivered')).toBeNull();
  expect(ui.getByText('sending').closest('li')?.dataset.local).toBe('true');
  await ui.rerender({ outgoing: [delivered, { ...pending, state: 'retry' }] });
  expect(ui.queryByText('delivered')).toBeNull();
  expect(ui.getByRole('button', { name: 'Retry message' })).toBeDefined();
  await ui.rerender({ outgoing: [delivered, { ...pending, state: 'delivered' }] });
  expect(ui.getAllByText('delivered')).toHaveLength(1);
  expect(ui.getByText('delivered').closest('li')?.dataset.local).toBe('true');
});

test('delivery matching requires the same conversation and owning account, not operation alone', () => {
  const outgoing: ConversationOutgoing[] = [{
    request: { conversationId: 'c', operationId: 'op1', text: 'pending own message', replyTo: null, workRef: null },
    state: 'sending',
  }];
  const ui = render(ConversationHistory, {
    ...props, outgoing,
    messages: [
      message(1),
      { ...message(2, 'other account', true), operation_id: 'op1', sender: { kind: 'user', account_id: 'other' } },
      { ...message(3, 'other conversation', true), operation_id: 'op1', conversation_id: 'other' },
    ],
  });
  expect(ui.container.querySelectorAll('.chat-message')).toHaveLength(4);
  expect(ui.getByText('sending').closest('[data-local]')).not.toBeNull();
  expect(ui.container.querySelectorAll('.chat-delivery')).toHaveLength(1);
});

test("new messages follow only at the tail and jump-to-latest resumes following", async () => {
  let height = 1000;
  vi.spyOn(HTMLElement.prototype, "scrollHeight", "get").mockImplementation(() => height);
  vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(200);
  const ui = render(ConversationHistory, { ...props, messages: [message(1)] });
  const scroll = ui.getByRole("region", { name: "Conversation history" });
  await waitFor(() => expect(scroll.scrollTop).toBe(1000));
  scroll.scrollTop = 200;
  await fireEvent.scroll(scroll);
  height = 1400;
  await ui.rerender({ messages: [message(1), message(2)] });
  expect(scroll.scrollTop).toBe(200);
  const jump = ui.getByRole("button", { name: "Jump to latest" });
  expect(jump.querySelector('svg')).not.toBeNull();
  expect(jump.textContent?.trim()).toBe('');
  await fireEvent.click(jump);
  await waitFor(() => expect(scroll.scrollTop).toBe(1400));
  height = 1600;
  await ui.rerender({ messages: [message(1), message(2), message(3)] });
  await waitFor(() => expect(scroll.scrollTop).toBe(1600));
});

test("shared scroll preserves a retained row across prepend and fences a pending tail-follow", async () => {
  const container = document.createElement("div");
  const row = document.createElement("div");
  row.dataset.messageId = "first";
  container.append(row);
  document.body.append(container);
  let top = 20;
  vi.spyOn(row, "getBoundingClientRect").mockImplementation(() => ({ top }) as DOMRect);
  const anchor = captureTranscriptAnchor(container, "[data-message-id]", "messageId");
  container.scrollTop = 100;
  top = 220;
  restoreTranscriptAnchor(container, '[data-message-id="first"]', anchor);
  expect(container.scrollTop).toBe(300);
  let current = true;
  const pending = followTranscriptTail(container, () => current);
  current = false;
  expect(await pending).toBe(false);
  expect(container.scrollTop).toBe(300);
  container.remove();
});

test("draft storage isolates all identity boundaries and rejects corrupt data without replacing it", () => {
  const scope = { accountId: "a", workspaceId: "w", subjectId: "s" };
  const key = conversationDraftKey(scope, "c");
  const text = "  draft\r\n日本語  ";
  saveConversationDraft(sessionStorage, key, text);
  expect(readConversationDraft(sessionStorage, key)).toBe(text);
  for (
    const other of [{ ...scope, accountId: "b" }, { ...scope, workspaceId: "other" }, {
      ...scope,
      subjectId: "other",
    }]
  ) {
    expect(readConversationDraft(sessionStorage, conversationDraftKey(other, "c"))).toBe("");
  }
  expect(readConversationDraft(sessionStorage, conversationDraftKey(scope, "other"))).toBe("");
  sessionStorage.setItem(key, "{bad");
  expect(() => readConversationDraft(sessionStorage, key)).toThrow();
  expect(sessionStorage.getItem(key)).toBe("{bad");
});

test('older-page insertion keeps the visible saved bubble anchored even when a new live message is appended', async () => {
  vi.spyOn(HTMLElement.prototype, 'scrollHeight', 'get').mockReturnValue(1000);
  vi.spyOn(HTMLElement.prototype, 'clientHeight', 'get').mockReturnValue(200);
  const ui = render(ConversationHistory, { ...props, messages: [message(3), message(4)], hasOlder: true });
  const scroll = ui.getByRole('region', { name: 'Conversation history' });
  await waitFor(() => expect(scroll.scrollTop).toBe(1000));
  scroll.scrollTop = 10;
  await fireEvent.scroll(scroll);
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockImplementation(function(this: HTMLElement) {
    const index = [...ui.container.querySelectorAll('[data-message-id]')].indexOf(this);
    const top = index < 0 ? 0 : index * 100 - scroll.scrollTop;
    return { top, bottom: top + 100 } as DOMRect;
  });
  await ui.rerender({ messages: [message(1), message(2), message(3), message(4), message(5)], hasOlder: false });
  await waitFor(() => expect(scroll.scrollTop).toBe(210));
  expect(ui.container.querySelector('[data-message-id="m3"]')!.getBoundingClientRect().top).toBe(-10);
  expect(ui.queryByRole('button', { name: 'Load older messages' })).toBeNull();
  expect(ui.getByRole('button', { name: 'Jump to latest' })).toBeDefined();
});
