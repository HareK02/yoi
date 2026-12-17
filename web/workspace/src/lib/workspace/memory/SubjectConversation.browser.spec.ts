// @vitest-environment happy-dom
// 本番component/messaging clientと接続し、multiplexerの外側とbrowser storage障害だけを代替する。
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { EditorView } from "@codemirror/view";
import { tick } from 'svelte';
import type { MessagingCommand, MessagingEvent, MessagingResult } from "#lib/generated/chat-api.ts";
const transport = vi.hoisted(() => ({ request: vi.fn<(command: MessagingCommand) => Promise<MessagingResult>>(), deniedAtConnect: false, close: vi.fn(), listener: null as null | { onStatus(status: string, failure?: { kind: string }): void; onEvent(event: MessagingEvent): void } }));
vi.mock("#lib/workspace/multiplexer.ts", () => ({ workspaceMultiplexer: () => ({
  connectMessaging(listener: NonNullable<typeof transport.listener>) {
    transport.listener = listener;
    if (transport.deniedAtConnect) listener.onStatus('closed', { kind: 'authorization' });
    else queueMicrotask(() => listener.onStatus("open"));
    return { request: (command: MessagingCommand) => transport.request(command), close: transport.close };
  },
}) }));
import SubjectConversation from "./SubjectConversation.svelte";
import { browserSession } from "#lib/workspace/auth/session-state.ts";
import { authUser } from "#lib/workspace/auth/api.test-fixtures.ts";
import { conversationAttemptKey, readConversationAttempt, saveConversationAttempt } from "./conversation-attempt.ts";
import type { ChatMessage, ChatUserMessageRequest } from "#lib/generated/chat-api.ts";

const props = {
  workspaceId: "w",
  subjectId: "s",
  accountId: authUser.account_id,
  subjectName: "Research companion",
};
function authenticate(account = props.accountId) {
  browserSession.snapshot = {
    kind: "ready",
    value: {
      actor: {
        ...authUser,
        account_id: account,
        auth_method: "browser_session",
      },
      authentication_reference: "fixture-session",
      session: { kind: "authenticated", expires_at: "2099-01-01T00:00:00Z" },
    },
  };
}
beforeEach(() => {
  transport.deniedAtConnect = false;
  transport.close.mockClear();
  sessionStorage.clear();
  localStorage.clear();
  authenticate();
});
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  sessionStorage.clear();
  localStorage.clear();
});
function harness(scope = props) {
  const messages: ChatMessage[] = [];
  const posts: ChatUserMessageRequest[] = [];
  let publishOnPost = true;
  let postGate: Promise<void> | null = null;
  let mode:
    | "accepted"
    | "lost"
    | "conflict"
    | "failed"
    | "no_current_body"
    | "unknown"
    | "unavailable"
    | "rejected" = "accepted";
  let readStatus = 200;
  const conversation = {
    id: "c",
    subject_id: scope.subjectId,
    participant_account_id: scope.accountId,
    last_user_message_id: null as string | null,
  };
  const page = (after = 0, before: number | null = null, limit = 100) => {
    const selected = before === null
      ? messages.filter(m => m.sequence > after)
      : messages.filter(m => m.sequence < before);
    const bounded = before === null ? selected.slice(0, limit) : selected.slice(-limit);
    return { conversation: { ...conversation }, messages: structuredClone(bounded), has_more: selected.length > limit };
  };
  transport.request.mockClear();
  transport.request.mockImplementation(async command => {
    if (command.kind === "open") return { kind: "opened", conversation: { ...conversation } };
    if (command.kind === "post") {
      const body = command.request;
      posts.push(structuredClone(body));
      if (mode === "conflict" || mode === "failed") return { kind: "rejected", status: mode === "conflict" ? 409 : 500 };
      let message = messages.find(m => m.operation_id === body.operation_id);
      if (!message) {
        message = { id: "m" + (messages.length + 1), conversation_id: "c", sequence: messages.length + 1, created_at: "2026-11-01T05:30:00.000Z",
          sender: { kind: "user", account_id: scope.accountId }, ...body, last_user_message_id: "m" + (messages.length + 1) };
        messages.push(message);
      }
      conversation.last_user_message_id = message.id;
      if (mode === "lost") throw new Error("ACK lost after persistence");
      const delivery = mode === "no_current_body" ? { state: mode } : mode === 'unavailable' ? { state: mode, detail: 'fixture' } : mode === "accepted"
        ? { state: mode, runtime_id: "r", worker_id: "w" }
        : { state: mode, runtime_id: "r", worker_id: "w", detail: "fixture" };
      if (publishOnPost) transport.listener?.onEvent({ kind: "messages", subscription_id: "sub", page: page() });
      if (postGate) await postGate;
      return { kind: "saved", response: { message, delivery } };
    }
    if (readStatus !== 200) return { kind: "rejected", status: readStatus };
    if (command.kind === "subscribe") return { kind: "subscribed", subscription_id: "sub", selector: command.selector, page: page(command.selector.after_sequence) };
    if (command.kind === "history") return { kind: "history", page: page(command.query.after_sequence ?? 0, command.query.before_sequence, command.query.limit ?? 100) };
    throw new Error("unexpected command");
  });
  function reply(text: string) {
    messages.push({
      id: `m${messages.length + 1}`,
      conversation_id: "c",
      sequence: messages.length + 1, created_at: "2026-11-01T05:30:00.000Z",
      sender: { kind: "subject", subject_id: scope.subjectId },
      text,
      reply_to: null,
      work_ref: null,
      operation_id: `reply-${messages.length + 1}`,
      last_user_message_id: conversation.last_user_message_id,
    });
  }
  return {
    messages,
    posts,
    publish: () => transport.listener?.onEvent({ kind: 'messages', subscription_id: 'sub', page: page() }),
    deferPublication: () => { publishOnPost = false; },
    holdPost: () => {
      let release!: () => void;
      postGate = new Promise<void>(resolve => { release = resolve; });
      return release;
    },
    reconnect: () => { transport.listener?.onStatus("closed"); transport.listener?.onStatus("open"); },
    reply,
    mode: (next: typeof mode) => {
      mode = next;
    },
    deny: (status: number) => {
      readStatus = status;
    },
  };
}
const requests = () => transport.request.mock.calls.map(([command]) => command.kind);
const input = () => screen.getByRole("textbox", { name: "Message to Research companion" });
const send = () => screen.getByRole("button", { name: "Send message" });
function typeDraft(text: string) {
  const editor = EditorView.findFromDOM(input())!;
  editor.dispatch({ changes: { from: 0, to: editor.state.doc.length, insert: text } });
}
async function compose(text: string) {
  typeDraft(text);
  await fireEvent.click(send());
}
async function ready() {
  await screen.findByText("No public messages yet.");
}
async function refresh() {
  await fireEvent.click(
    screen.getByRole("button", { name: "Refresh history" }),
  );
}

test("acceptance allows Busy follow-up without inventing a reply; multiple and delayed publications appear only from saved pages", async () => {
  const h = harness();
  render(SubjectConversation, props);
  await ready();
  await compose("first input while working");
  await screen.findByText(
    "delivered",
  );
  expect(screen.queryByText(/Save not confirmed|Message saved|Save conflict/)).toBeNull();
  expect(requests()).toEqual(['open', 'history', 'subscribe', 'post']);
  await compose("second input before any reply");
  await waitFor(() => expect(h.posts).toHaveLength(2));
  await waitFor(() => expect(readConversationAttempt(sessionStorage, props)).toBeNull());
  await waitFor(() => expect(screen.getAllByText('delivered')).toHaveLength(1));
  expect(screen.queryByText(/Runtime accepted|Processing and replies|Retained send input|Retry uses the same ID|Resolve the retained send/)).toBeNull();
  expect(screen.queryByText("Explicit first reply")).toBeNull();
  await waitFor(() =>
    expect((screen.getByRole("button", { name: "Refresh history" }) as HTMLButtonElement).disabled)
      .toBe(false)
  );
  await refresh();
  await waitFor(() => expect(screen.getAllByRole('listitem', { name: 'You' })).toHaveLength(2));
  h.reply("Explicit first reply");
  h.reply("Explicit second reply");
  await refresh();
  await screen.findByText("Explicit second reply");
  expect(screen.queryByText('delivered')).toBeNull();
  h.reply("Later evaluated background result");
  h.reconnect();
  await screen.findByText("Later evaluated background result");
  expect(screen.queryByText("internal assistant output")).toBeNull();
  expect(screen.getAllByRole('listitem', { name: 'Research companion' }))
    .toHaveLength(3);
});

test('a reply received before the delivery ACK keeps delivered hidden after the ACK and reconnect', async () => {
  const h = harness();
  const release = h.holdPost();
  render(SubjectConversation, props);
  await ready();
  await compose('input awaiting ACK');
  await screen.findByText('sending');
  h.reply('Reply before ACK');
  h.publish();
  await screen.findByText('Reply before ACK');
  release();
  await waitFor(() => expect(readConversationAttempt(sessionStorage, props)).toBeNull());
  expect(screen.queryByText('sending')).toBeNull();
  expect(screen.queryByText('delivered')).toBeNull();
  h.reconnect();
  await screen.findByText('Conversation connection: connected');
  expect(screen.queryByText('delivered')).toBeNull();
});

test("ACK loss keeps full input across reload while the next draft stays editable; exact retry does not duplicate public rows", async () => {
  const h = harness();
  h.mode("lost");
  const view = render(SubjectConversation, props);
  await ready();
  const original = "  original input\n日本語  ";
  await compose(original);
  await screen.findByText(/Save not confirmed/);
  expect(screen.getAllByRole('listitem', { name: 'You' })).toHaveLength(1);
  expect(screen.getByRole('button', { name: 'Retry message' }).closest('li')?.dataset.local).toBe('true');
  expect(screen.queryByText('delivered')).toBeNull();
  typeDraft("edited next draft");
  expect((send() as HTMLButtonElement).disabled).toBe(true);
  expect(readConversationAttempt(sessionStorage, props)?.text).toBe(original);
  view.unmount();
  render(SubjectConversation, props);
  await screen.findByRole('button', { name: 'Retry message' });
  await waitFor(() => expect(screen.getAllByRole('listitem', { name: 'You' })).toHaveLength(1));
  expect(screen.getByRole('button', { name: 'Retry message' }).closest('li')?.dataset.messageId).toBe(h.messages[0].id);
  expect(screen.queryByText('delivered')).toBeNull();
  expect(screen.getByText(/Message saved. Delivery not confirmed/)).toBeDefined();
  expect(h.posts).toHaveLength(1);
  expect(EditorView.findFromDOM(input())!.state.doc.toString()).toBe('edited next draft');
  await waitFor(() =>
    expect(
      (screen.getByRole("button", {
        name: "Retry message",
      }) as HTMLButtonElement).disabled,
    ).toBe(false)
  );
  h.mode("accepted");
  await fireEvent.click(
    screen.getByRole("button", { name: "Retry message" }),
  );
  await screen.findByText(
    "delivered",
  );
  expect(h.posts).toHaveLength(2);
  expect(h.posts[0]).toEqual(h.posts[1]);
  expect(h.messages).toHaveLength(1);
  await waitFor(() => expect(screen.getAllByRole('listitem', { name: 'You' })).toHaveLength(1));
  expect(readConversationAttempt(sessionStorage, props)).toBeNull();
  expect(EditorView.findFromDOM(input())!.state.doc.toString()).toBe('edited next draft');
});

for (
  const mode of [
    "no_current_body",
    "unknown",
    "unavailable",
    "rejected",
    "conflict",
    "failed",
  ] as const
) {
  test(`${mode} retains original input and never shows an accepted or processed result`, async () => {
    const h = harness();
    h.mode(mode);
    render(SubjectConversation, props);
    await ready();
    await compose("retained");
    await waitFor(() =>
      expect(
        (screen.getByRole("button", {
          name: "Retry message",
        }) as HTMLButtonElement).disabled,
      ).toBe(false)
    );
    expect(readConversationAttempt(sessionStorage, props)?.text).toBe(
      "retained",
    );
    expect(
      screen.queryByText(
        "delivered",
      ),
    ).toBeNull();
    const retry = screen.getByRole('button', { name: 'Retry message' });
    expect(retry.closest('li')?.textContent).toContain('retained');
    expect(retry.querySelector('svg')).not.toBeNull();
    expect(retry.textContent?.trim()).toBe('');
    expect(screen.getAllByText('retained', { exact: true })).toHaveLength(1);
    expect(screen.queryByText(/Runtime accepted|same ID|original request|Retained send input/)).toBeNull();
    typeDraft("do not replace");
    expect((send() as HTMLButtonElement).disabled).toBe(true);
    await fireEvent.click(
      screen.getByRole("button", { name: "Retry message" }),
    );
    await waitFor(() => expect(h.posts).toHaveLength(2));
    expect(h.posts[0]).toEqual(h.posts[1]);
  });
}

test("storage write refusal dispatches nothing, preserves the draft and can be rechecked without sending", async () => {
  const h = harness();
  render(SubjectConversation, props);
  await ready();
  const originalStorage = sessionStorage;
  vi.stubGlobal("sessionStorage", {
    getItem: originalStorage.getItem.bind(originalStorage),
    setItem: () => {
      throw new Error("quota");
    },
    removeItem: originalStorage.removeItem.bind(originalStorage),
  });
  await compose("unsent draft");
  await screen.findByText(
    "Message could not be saved in this tab. Nothing was sent.",
  );
  expect(h.posts).toHaveLength(0);
  expect(EditorView.findFromDOM(input())!.state.doc.toString()).toBe("unsent draft");
  vi.stubGlobal("sessionStorage", originalStorage);
  await fireEvent.click(
    screen.getByRole("button", { name: "Recheck local storage" }),
  );
  expect(h.posts).toHaveLength(0);
  await fireEvent.click(send());
  await screen.findByText(
    "delivered",
  );
});

test("accepted clear failure blocks new input; local recheck clears only the matching retry record without redelivery", async () => {
  const h = harness();
  render(SubjectConversation, props);
  await ready();
  const originalStorage = sessionStorage;
  vi.stubGlobal("sessionStorage", {
    getItem: originalStorage.getItem.bind(originalStorage),
    setItem: originalStorage.setItem.bind(originalStorage),
    removeItem: () => {
      throw new Error("blocked");
    },
  });
  await compose("accepted once");
  await screen.findByText('Local storage could not be updated. Sending is paused.');
  expect(screen.getByText('delivered').closest('li')?.dataset.messageId).toBe(h.messages[0].id);
  expect(screen.queryByText(/Save conflict|Save not confirmed|Delivery not confirmed/)).toBeNull();
  expect(requests()).toEqual(['open', 'history', 'subscribe', 'post']);
  expect(screen.queryByRole('button', { name: 'Retry message' })).toBeNull();
  expect(readConversationAttempt(sessionStorage, props)).not.toBeNull();
  expect(h.posts).toHaveLength(1);
  vi.stubGlobal("sessionStorage", originalStorage);
  await fireEvent.click(
    screen.getByRole("button", { name: "Recheck local storage" }),
  );
  expect(readConversationAttempt(sessionStorage, props)).toBeNull();
  expect(h.posts).toHaveLength(1);
});

test("recent history loads older saved messages in sequence, reconnect adds only unseen messages, and permission loss removes composer/history", async () => {
  const h = harness();
  for (let i = 1; i <= 105; ++i) h.reply(`Public reply ${i}`);
  render(SubjectConversation, props);
  await screen.findByText("Public reply 105");
  expect(screen.getByText("Public reply 6", { exact: true })).not.toBeNull();
  expect(screen.queryByText("Public reply 5", { exact: true })).toBeNull();
  expect(screen.getAllByRole('listitem', { name: 'Research companion' }))
    .toHaveLength(100);
  expect(transport.request).toHaveBeenCalledWith({
    kind: 'history',
    selector: { subject_id: props.subjectId, conversation_id: 'c', after_sequence: 0 },
    query: { after_sequence: null, before_sequence: Number.MAX_SAFE_INTEGER, limit: 100 },
  });
  await fireEvent.click(
    screen.getByRole("button", { name: "Load older messages" }),
  );
  await screen.findByText("Public reply 1", { exact: true });
  expect(transport.request).toHaveBeenCalledWith({
    kind: 'history',
    selector: { subject_id: props.subjectId, conversation_id: 'c', after_sequence: 105 },
    query: { after_sequence: null, before_sequence: 6, limit: 100 },
  });
  expect(screen.getAllByRole('listitem', { name: 'Research companion' })
    .map(row => row.dataset.messageId)).toEqual(h.messages.map(message => message.id));
  expect(screen.queryByRole('button', { name: 'Load older messages' })).toBeNull();
  h.reply('Public reply 106');
  h.reconnect();
  await screen.findByText('Public reply 106');
  await waitFor(() =>
    expect(screen.getAllByRole('listitem', { name: 'Research companion' })
      .map(row => row.dataset.messageId)).toEqual(h.messages.map(message => message.id))
  );
  expect(transport.request).toHaveBeenLastCalledWith({
    kind: 'subscribe',
    selector: { subject_id: props.subjectId, conversation_id: 'c', after_sequence: 105 },
  });
  h.deny(403);
  await refresh();
  await screen.findByText("You do not have access to this conversation.");
  expect(screen.queryByRole("textbox")).toBeNull();
  expect(screen.queryByRole('region', { name: 'Conversation history' })).toBeNull();
  expect(screen.queryByText("Public reply 1", { exact: true })).toBeNull();
  expect(screen.queryByText("Public reply 106", { exact: true })).toBeNull();
});

test("corrupt or mismatched stored input fails closed rather than silently issuing a new operation", async () => {
  const h = harness();
  sessionStorage.setItem(conversationAttemptKey(props), "corrupt");
  render(SubjectConversation, props);
  await ready();
  await compose("must not send");
  expect(h.posts).toHaveLength(0);
  expect((send() as HTMLButtonElement).disabled).toBe(true);
  expect(sessionStorage.getItem(conversationAttemptKey(props))).toBe("corrupt");
});

for (const order of ['page-first', 'response-first'] as const) {
  test(`${order} reconciles the sending bubble by operation without losing the next draft or duplicating saved messages`, async () => {
    const h = harness();
    h.deferPublication();
    const release = h.holdPost();
    const ui = render(SubjectConversation, props);
    await ready();
    await compose('pending input');
    const sending = await screen.findByText('sending');
    expect(sending.closest('li')?.dataset.local).toBe('true');
    expect(sending.closest('li')?.textContent).toContain('pending input');
    expect(screen.queryByRole('button', { name: 'Retry message' })).toBeNull();
    typeDraft('next draft stays');
    if (order === 'page-first') {
      h.publish();
      await waitFor(() => expect(screen.getByText('sending').closest('li')?.dataset.messageId).toBe(h.messages[0].id));
      expect(screen.queryByText('delivered')).toBeNull();
      expect(ui.container.querySelector('[data-local]')).toBeNull();
    }
    release();
    const delivered = await screen.findByText('delivered');
    expect(readConversationAttempt(sessionStorage, props)).toBeNull();
    if (order === 'response-first') {
      expect(delivered.closest('li')?.dataset.local).toBe('true');
      h.publish();
    }
    await waitFor(() => expect(screen.getByText('delivered').closest('li')?.dataset.messageId).toBe(h.messages[0].id));
    expect(screen.getAllByText('pending input', { exact: true })).toHaveLength(1);
    expect(ui.container.querySelector('[data-local]')).toBeNull();
    expect(EditorView.findFromDOM(input())!.state.doc.toString()).toBe('next draft stays');
    expect((send() as HTMLButtonElement).disabled).toBe(false);
    expect(screen.queryByText(/read|processed|Processing and replies/i, { selector: '.chat-delivery' })).toBeNull();
  });
}

test('a second send does not replace an accepted bubble awaiting its saved page', async () => {
  const h = harness();
  h.deferPublication();
  const ui = render(SubjectConversation, props);
  await ready();
  await compose('first unpublished');
  await screen.findByText('delivered');
  await compose('second unpublished');
  await waitFor(() => expect(screen.getAllByText('delivered')).toHaveLength(1));
  expect(ui.container.querySelectorAll('[data-local]')).toHaveLength(2);
  h.publish();
  await waitFor(() => expect(ui.container.querySelectorAll('[data-local]')).toHaveLength(0));
  expect(screen.getAllByText('delivered')).toHaveLength(1);
  expect([...ui.container.querySelectorAll('[data-message-id]')].map(row => row.getAttribute('data-message-id'))).toEqual(h.messages.map(message => message.id));
});

for (const boundary of ['accountId', 'workspaceId', 'subjectId'] as const) {
  test(`${boundary} change fences local bubbles and a late accepted response without clearing the original retry`, async () => {
    const h = harness();
    h.deferPublication();
    const release = h.holdPost();
    const ui = render(SubjectConversation, props);
    await ready();
    await compose('old pending input');
    await screen.findByText('sending');
    typeDraft('old next draft');
    const original = readConversationAttempt(sessionStorage, props);
    const next = { ...props, [boundary]: 'another' };
    if (boundary === 'accountId') authenticate(next.accountId);
    const other = harness(next);
    await ui.rerender(next);
    await ready();
    release();
    // 応答のPromise継続とSvelte描画を処理し、旧contextの遅延結果が混入しないことを確認する。
    await tick();
    expect(screen.queryByText('old pending input')).toBeNull();
    expect(screen.queryByText('delivered')).toBeNull();
    expect(screen.queryByRole('button', { name: 'Retry message' })).toBeNull();
    expect(EditorView.findFromDOM(input())!.state.doc.toString()).toBe('');
    expect(readConversationAttempt(sessionStorage, props)).toEqual(original);
    expect(readConversationAttempt(sessionStorage, next)).toBeNull();
    await compose('new conversation input');
    await screen.findByText('delivered');
    expect(other.posts).toHaveLength(1);
    expect(other.posts[0].operation_id).not.toBe(original?.operationId);
    expect(readConversationAttempt(sessionStorage, props)).toEqual(original);
  });
}

for (const field of ['text', 'work_ref', 'reply_to'] as const) {
  test(`409 alone stays unknown; a saved ${field} mismatch isolates the conflict without another post`, async () => {
    const h = harness();
    h.mode('conflict');
    render(SubjectConversation, props);
    await ready();
    await compose('local input');
    expect((await screen.findByText('Save not confirmed. Do not resend to check.')).getAttribute('role')).toBe('alert');
    expect(requests()).toEqual(['open', 'history', 'subscribe', 'post']);
    const retained = readConversationAttempt(sessionStorage, props);
    h.reply('unrelated reply');
    h.messages[0].operation_id = retained!.operationId;
    h.publish();
    await screen.findByText('unrelated reply');
    expect(screen.queryByText(/Save conflict/)).toBeNull();
    h.messages.push({
      ...h.messages[0], id: 'm2', sequence: 2, last_user_message_id: 'm2',
      sender: { kind: 'user', account_id: props.accountId }, text: 'local input', [field]: 'different',
    });
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh history' }));
    expect((await screen.findByText(/Save conflict/)).getAttribute('role')).toBe('alert');
    expect(screen.queryByText('conflict', { exact: true })).toBeNull();
    expect(requests()).toEqual(['open', 'history', 'subscribe', 'post', 'history']);
    expect(screen.getAllByRole('listitem', { name: 'You' })).toHaveLength(2);
    expect(document.querySelector('[data-local]')?.textContent).toContain('local input');
    expect(screen.queryByRole('button', { name: 'Retry message' })).toBeNull();
    expect(h.posts).toHaveLength(1);
    expect(readConversationAttempt(sessionStorage, props)).toEqual(retained);
  });
}

test.each(['match', 'conflict'] as const)('verified %s resolves save uncertainty even while local storage blocks posting', async result => {
  const h = harness();
  const retained = { conversationId: 'c', operationId: 'retained-op', text: 'retained private input', replyTo: null, workRef: null };
  const originalStorage = sessionStorage;
  const { workspaceId, subjectId, accountId } = props;
  saveConversationAttempt(originalStorage, { workspaceId, subjectId, accountId }, retained);
  render(SubjectConversation, props);
  const retry = await screen.findByRole('button', { name: 'Retry message' });
  vi.stubGlobal('sessionStorage', {
    getItem: originalStorage.getItem.bind(originalStorage),
    setItem: () => { throw new DOMException('quota', 'QuotaExceededError'); },
    removeItem: originalStorage.removeItem.bind(originalStorage),
  });
  await fireEvent.click(retry);
  const storageError = 'Local storage could not be updated. Sending is paused.';
  await screen.findByText(storageError);
  expect(requests()).toEqual(['open', 'history', 'subscribe']);
  expect(screen.getByText('Save not confirmed. Do not resend to check.').getAttribute('role')).toBe('alert');
  expect(screen.queryByText(/Save conflict|Delivery not confirmed/)).toBeNull();

  h.messages.push({
    id: 'confirmed', sequence: 1, conversation_id: retained.conversationId, operation_id: retained.operationId,
    text: result === 'match' ? retained.text : 'different saved input', sender: { kind: 'user', account_id: props.accountId },
    reply_to: null, work_ref: null, last_user_message_id: 'confirmed', created_at: null,
  });
  h.publish();
  const notices = await screen.findAllByText(result === 'conflict' ? /Save conflict/ : /Delivery not confirmed/);
  expect(notices).toHaveLength(1);
  expect(notices[0].getAttribute('role')).toBe(result === 'conflict' ? 'alert' : 'status');
  expect(screen.queryByText(/Save not confirmed/)).toBeNull();
  expect(screen.getByText(storageError).getAttribute('role')).toBe('alert');
  expect(screen.queryByText('conflict', { exact: true })).toBeNull();
  if (result === 'conflict') expect(screen.queryByRole('button', { name: 'Retry message' })).toBeNull();
  else expect((screen.getByRole('button', { name: 'Retry message' }) as HTMLButtonElement).disabled).toBe(true);
  expect((send() as HTMLButtonElement).disabled).toBe(true);
  expect(screen.getAllByRole('listitem', { name: 'You' })).toHaveLength(result === 'conflict' ? 2 : 1);
  expect(requests()).toEqual(['open', 'history', 'subscribe']);

  transport.listener!.onEvent({ kind: 'closed', subscription_id: 'sub', reason: 'access_revoked' });
  await screen.findByText('You do not have access to this conversation.');
  expect(screen.queryByText(/Save conflict|Save not confirmed|Delivery not confirmed|Sending is paused|retained private input|different saved input/)).toBeNull();
  expect(screen.queryByRole('textbox')).toBeNull();
  expect(screen.queryByRole('button', { name: 'Recheck local storage' })).toBeNull();
  expect(h.posts).toHaveLength(0);
  expect(requests()).toEqual(['open', 'history', 'subscribe']);
  expect(readConversationAttempt(originalStorage, props)).toEqual(retained);
});

test('a verified save with unconfirmed delivery has one status with no additional request', async () => {
  const h = harness();
  h.mode('unknown');
  h.deferPublication();
  render(SubjectConversation, props);
  await ready();
  await compose('input saved without a delivery receipt');
  const notice = await screen.findByText('Message saved. Delivery not confirmed.');
  expect(notice.getAttribute('role')).toBe('status');
  expect(screen.queryByText(/Save not confirmed|Save conflict|delivered|fixture/)).toBeNull();
  expect(requests()).toEqual(['open', 'history', 'subscribe', 'post']);
  h.publish();
  await waitFor(() => expect(document.querySelector('[data-local]')).toBeNull());
  expect(screen.getAllByRole('listitem', { name: 'You' })).toHaveLength(1);
  expect(screen.getAllByText('Message saved. Delivery not confirmed.')).toHaveLength(1);
  expect(requests()).toEqual(['open', 'history', 'subscribe', 'post']);
});

test('after ACK loss a read alone confirms saving, and access loss withdraws that evidence', async () => {
  const h = harness();
  h.mode('lost');
  render(SubjectConversation, props);
  await ready();
  await compose('keep private');
  await screen.findByText(/Save not confirmed/);
  const retained = readConversationAttempt(sessionStorage, props);
  await refresh();
  await screen.findByText(/Message saved. Delivery not confirmed/);
  expect(screen.queryByText('delivered')).toBeNull();
  expect(screen.queryByText(/Save not confirmed/)).toBeNull();
  h.deny(403);
  await refresh();
  await screen.findByText('You do not have access to this conversation.');
  expect(screen.queryByText(/keep private|Message saved|Save not confirmed/)).toBeNull();
  expect(h.posts).toHaveLength(1);
  expect(readConversationAttempt(sessionStorage, props)).toEqual(retained);
});

test('shared authorization loss withdraws save evidence but a transport failure does not', async () => {
  const h = harness();
  h.mode('lost');
  render(SubjectConversation, props);
  await ready();
  await compose('private input');
  await screen.findByText(/Save not confirmed/);
  await refresh();
  await screen.findByText(/Message saved/);
  const retained = readConversationAttempt(sessionStorage, props);
  transport.listener!.onStatus('closed', { kind: 'transport' });
  await screen.findByText(/disconnected/);
  expect(screen.getByText(/Message saved/)).toBeDefined();
  transport.listener!.onStatus('closed', { kind: 'authorization' });
  await screen.findByText(/Workspace access is unavailable/);
  h.publish();
  await tick();
  expect(screen.queryByText(/Message saved|private input/)).toBeNull();
  expect(screen.queryByRole('textbox')).toBeNull();
  expect(screen.queryByRole('button', { name: 'Retry message' })).toBeNull();
  expect(h.posts).toHaveLength(1);
  expect(readConversationAttempt(sessionStorage, props)).toEqual(retained);
  expect(transport.close).toHaveBeenCalledTimes(1);
});

test('shared authorization loss during connect closes the returned handle without requesting history', async () => {
  harness();
  transport.deniedAtConnect = true;
  render(SubjectConversation, props);
  await screen.findByText(/Workspace access is unavailable/);
  expect(transport.close).toHaveBeenCalledTimes(1);
  expect(transport.request).not.toHaveBeenCalled();
  expect(screen.queryByRole('textbox')).toBeNull();
});
