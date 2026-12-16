declare const Deno: { test(name: string, fn: () => void | Promise<void>): void };
import { deepStrictEqual as assertEquals, rejects as assertRejects } from 'node:assert/strict';
import type { ChatMessage, ChatMessagePage, MessagingCommand, MessagingEvent, MessagingResult } from '#lib/generated/chat-api.ts';
import { ConversationMessagingClient } from './conversation-messaging.ts';

const scope = { workspaceId: 'w', subjectId: 's', accountId: 'a' };
const conversation = { id: 'c', subject_id: 's', participant_account_id: 'a', last_user_message_id: null };
function message(sequence: number): ChatMessage {
  return { id: `m-${sequence}`, conversation_id: 'c', sequence, created_at: "2026-11-01T05:30:00.000Z", sender: { kind: 'subject', subject_id: 's' }, text: `reply ${sequence}`, reply_to: null, work_ref: null, operation_id: `op-${sequence}`, last_user_message_id: null };
}
function page(messages: ChatMessage[] = []): ChatMessagePage { return { conversation, messages, has_more: false }; }
async function flush() { for (let n = 0; n < 12; n++) await Promise.resolve(); }
function fixture() {
  let listener!: { onEvent(event: MessagingEvent): void; onStatus(status: 'connecting' | 'open' | 'closed'): void };
  const commands: MessagingCommand[] = [];
  const pages: ChatMessage[][] = [];
  const olderFlags: boolean[] = [];
  let initialPage = page();
  let initialHandler: (() => Promise<MessagingResult>) | null = null;
  const errors: number[] = [];
  let closed = 0;
  let handler = async (command: MessagingCommand): Promise<MessagingResult> => {
    if (command.kind === 'open') return { kind: 'opened', conversation };
    if (command.kind === 'subscribe') return { kind: 'subscribed', subscription_id: 'sub', selector: command.selector, page: page() };
    throw new Error('unexpected command');
  };
  const controller = new AbortController();
  const client = new ConversationMessagingClient(scope, controller.signal, {
    onAccessLost: () => { throw new Error('unexpected access loss'); },
    onPage: (_, restored, hasOlder) => { pages.push(restored); olderFlags.push(hasOlder); }, onStatus: () => {}, onError: e => errors.push(e.status ?? 0),
  }, l => {
    listener = l;
    return { request: command => {
      commands.push(structuredClone(command));
      if (command.kind === 'history' && command.query.before_sequence === Number.MAX_SAFE_INTEGER) return initialHandler?.() ?? Promise.resolve({ kind: 'history', page: initialPage });
      return handler(command);
    }, close: () => { closed++; } };
  });
  return { client, controller, commands, pages, olderFlags, errors, get closed() { return closed; }, get listener() { return listener; }, set initialPage(value: ChatMessagePage) { initialPage = value; }, set initialHandler(value: () => Promise<MessagingResult>) { initialHandler = value; }, set handler(value: typeof handler) { handler = value; } };
}
Deno.test('messaging restores sparse saved sequences, deduplicates repeated pages and resumes from the last stored page', async () => {
  const f = fixture(); f.listener.onStatus('open'); await flush();
  f.listener.onEvent({ kind: 'messages', subscription_id: 'sub', page: page([message(3), message(9)]) });
  f.listener.onEvent({ kind: 'messages', subscription_id: 'sub', page: page([message(3), message(9)]) });
  assertEquals(f.pages.at(-1)?.map(m => m.sequence), [3, 9]);
  f.listener.onStatus('closed'); f.listener.onStatus('open'); await flush();
  assertEquals(f.commands.at(-1), { kind: 'subscribe', selector: { subject_id: 's', conversation_id: 'c', after_sequence: 9 } });
  f.listener.onEvent({ kind: 'closed', subscription_id: 'sub', reason: 'lagged' }); await flush();
  assertEquals(f.commands.at(-1)?.kind, 'subscribe');
  assertEquals(f.errors, []); f.client.close();
});
Deno.test('saved ACK never skips an unobserved reply and post retry retains the complete request', async () => {
  const f = fixture(); f.listener.onStatus('open'); await flush();
  const attempt = { conversationId: 'c', operationId: 'retry-op', text: 'same input', replyTo: null, workRef: null };
  const saved = { ...message(10), last_user_message_id: 'm-10', sender: { kind: 'user' as const, account_id: 'a' }, operation_id: attempt.operationId, text: attempt.text };
  f.handler = async command => {
    if (command.kind === 'post') return { kind: 'saved', response: { message: saved, delivery: { state: 'no_current_body' } } };
    throw new Error('not subscribed');
  };
  await f.client.post(attempt); await f.client.post(attempt);
  assertEquals(f.commands.at(-1), f.commands.at(-2));
  assertEquals(f.pages.at(-1), []);
  f.listener.onEvent({ kind: 'messages', subscription_id: 'sub', page: page([message(7), saved]) });
  assertEquals(f.pages.at(-1)?.map(m => m.sequence), [7, 10]); f.client.close();
});
Deno.test('a late subscription result after abort cannot adopt another Account history', async () => {
  const f = fixture(); let release!: (result: MessagingResult) => void;
  f.handler = command => command.kind === 'open' ? Promise.resolve({ kind: 'opened', conversation }) : new Promise(resolve => { release = resolve; });
  f.listener.onStatus('open'); await flush(); f.controller.abort();
  release({ kind: 'subscribed', subscription_id: 'sub', selector: { subject_id: 's', conversation_id: 'c', after_sequence: 0 }, page: page([message(1)]) }); await flush();
  assertEquals(f.pages, [[]]); assertEquals(f.closed, 1);
  await assertRejects(() => f.client.post({ conversationId: 'c', operationId: 'op', text: 'text', replyTo: null, workRef: null }));
});
Deno.test('Subject or Account mismatch and revoked access withdraw only this conversation', async () => {
  for (const kind of ['subject', 'account', 'revoked']) {
    const f = fixture(); f.listener.onStatus('open'); await flush();
    if (kind === 'revoked') f.listener.onEvent({ kind: 'closed', subscription_id: 'sub', reason: 'access_revoked' });
    else f.listener.onEvent({ kind: 'messages', subscription_id: 'sub', page: { ...page([message(1)]), conversation: { ...conversation, ...(kind === 'subject' ? { subject_id: 'other' } : { participant_account_id: 'other' }) } } });
    assertEquals(f.pages.at(-1), []); assertEquals(f.errors.length, 1); f.client.close();
  }
});

Deno.test('explicit refresh recovers failed Open and Subscribe without a socket reconnect or a retry loop', async () => {
  for (const failure of ['open-timeout', 'subscribe-timeout', 'open-rejected', 'subscribe-rejected']) {
    const f = fixture();
    let fail = true;
    f.handler = async command => {
      if (fail && command.kind === (failure.startsWith('open') ? 'open' : 'subscribe')) {
        if (failure.endsWith('timeout')) throw new Error('ACK outcome unknown');
        return { kind: 'rejected', status: 503 };
      }
      if (command.kind === 'open') return { kind: 'opened', conversation };
      if (command.kind === 'subscribe') return { kind: 'subscribed', subscription_id: 'recovered', selector: command.selector, page: page([message(3)]) };
      throw new Error('must reinstall subscription, not just retrieve history');
    };
    f.listener.onStatus('open'); await flush();
    assertEquals(f.errors.length, 1);
    const count = f.commands.length; await flush(); assertEquals(f.commands.length, count);
    fail = false; await f.client.refresh();
    assertEquals(f.commands.at(-1)?.kind, 'subscribe');
    f.listener.onEvent({ kind: 'messages', subscription_id: 'recovered', page: page([message(9)]) });
    assertEquals(f.pages.at(-1)?.map(m => m.sequence), [3, 9]);
    f.client.close();
  }
});

Deno.test('abort during explicit recovery cannot revive a detached subscription', async () => {
  const f = fixture(); f.handler = async () => { throw new Error('open timeout'); };
  f.listener.onStatus('open'); await flush();
  let release!: (result: MessagingResult) => void;
  f.handler = () => new Promise(resolve => { release = resolve; });
  const recovery = f.client.refresh(); await flush(); f.controller.abort();
  release({ kind: 'opened', conversation }); await recovery;
  assertEquals(f.commands.map(c => c.kind), ['open', 'open']);
  assertEquals(f.pages, []); assertEquals(f.closed, 1);
});

import whitespace from '../../../../../../crates/subjektiv-api/fixtures/chat-whitespace.json' with { type: 'json' };
import { chatHasText } from '#lib/generated/chat-api.ts';
import { decodeSubscriptionFrame } from '#lib/generated/protocol-validator.ts';
import { parseConversationMessage } from './conversation-api.ts';
import { saveConversationAttempt, readConversationAttempt } from './conversation-attempt.ts';
Deno.test('the shared Unicode corpus passes Rust-compatible frame, conversation parser and retry storage admission', () => {
  for (const { text, nonblank } of whitespace) {
    assertEquals(chatHasText(text), nonblank);
    const saved = { ...message(1), text };
    const frame = { protocol_version: 2, frame: 'messaging_event', message: { kind: 'messages', subscription_id: 'sub', page: page([saved]) } };
    assertEquals(decodeSubscriptionFrame(JSON.stringify(frame)).ok, nonblank);
    if (!nonblank) continue;
    assertEquals(parseConversationMessage(saved, scope, 'c').text, text);
    const entries = new Map<string, string>();
    const storage = { getItem: (key: string) => entries.get(key) ?? null, setItem: (key: string, value: string) => { entries.set(key, value); }, removeItem: (key: string) => { entries.delete(key); } };
    const attempt = { conversationId: 'c', operationId: 'unicode', text, replyTo: null, workRef: null };
    saveConversationAttempt(storage, scope, attempt);
    assertEquals(readConversationAttempt(storage, scope), attempt);
  }
});

Deno.test('saved identity retains its timestamp across live, additional page, reconnect and conflicting duplicates', async () => {
  const f = fixture();
  const first = message(1);
  const second = { ...message(2), created_at: '2026-11-01T06:30:00.000Z' };
  const third = { ...message(3), created_at: null };
  f.handler = async command => {
    if (command.kind === 'open') return { kind: 'opened', conversation };
    if (command.kind === 'subscribe') return { kind: 'subscribed', subscription_id: 'sub', selector: command.selector, page: page(command.selector.after_sequence ? [] : [first]) };
    if (command.kind === 'history') return { kind: 'history', page: page([third]) };
    throw new Error('unexpected command');
  };
  f.listener.onStatus('open'); await flush();
  f.listener.onEvent({ kind: 'messages', subscription_id: 'sub', page: page([first, second]) });
  await f.client.refresh();
  assertEquals(f.pages.at(-1), [first, second, third]);
  f.listener.onStatus('closed'); f.listener.onStatus('open'); await flush();
  assertEquals(f.pages.at(-1), [first, second, third]);
  f.listener.onEvent({ kind: 'messages', subscription_id: 'sub', page: page([{ ...first, created_at: second.created_at }]) });
  assertEquals(f.errors.length, 1);
  assertEquals(f.pages.at(-1), [first, second, third]);
  f.client.close();
});

Deno.test('the real consumer opens empty, small and multi-page conversations at the latest bounded page, then walks older without changing live cursor', async () => {
  for (const count of [0, 3, 237]) {
    const f = fixture();
    const all = Array.from({ length: count }, (_, n) => message((n + 1) * 3));
    f.initialPage = { ...page(all.slice(-100)), has_more: count > 100 };
    f.handler = async command => {
      if (command.kind === 'open') return { kind: 'opened', conversation };
      if (command.kind === 'subscribe') return { kind: 'subscribed', subscription_id: 'sub', selector: command.selector, page: page(all.filter(m => m.sequence > command.selector.after_sequence)) };
      if (command.kind === 'history') {
        const older = all.filter(m => m.sequence < command.query.before_sequence!);
        return { kind: 'history', page: { ...page(older.slice(-100)), has_more: older.length > 100 } };
      }
      throw new Error('unexpected command');
    };
    f.listener.onStatus('open'); await flush();
    assertEquals(f.commands.map(c => c.kind), ['open', 'history', 'subscribe']);
    assertEquals(f.pages.at(-1), all.slice(-100));
    const latest = all.at(-1)?.sequence ?? 0;
    assertEquals(f.commands.at(-1), { kind: 'subscribe', selector: { subject_id: 's', conversation_id: 'c', after_sequence: latest } });
    while (f.olderFlags.at(-1)) await f.client.loadOlder();
    assertEquals(f.pages.at(-1), all);
    f.listener.onStatus('closed'); f.listener.onStatus('open'); await flush();
    assertEquals(f.commands.at(-1), { kind: 'subscribe', selector: { subject_id: 's', conversation_id: 'c', after_sequence: latest } });
    assertEquals(f.errors, []); f.client.close();
  }
});

Deno.test('initial snapshot-to-subscribe boundary and delayed older page merge with live arrivals exactly once', async () => {
  const f = fixture();
  f.initialPage = { ...page([message(30), message(40)]), has_more: true };
  let older!: (result: MessagingResult) => void;
  f.handler = command => {
    if (command.kind === 'open') return Promise.resolve({ kind: 'opened', conversation });
    if (command.kind === 'subscribe') return Promise.resolve({ kind: 'subscribed', subscription_id: 'sub', selector: command.selector, page: page([message(50)]) });
    if (command.kind === 'history') return new Promise(resolve => { older = resolve; });
    throw new Error('unexpected command');
  };
  f.listener.onStatus('open'); await flush();
  assertEquals(f.pages.at(-1)?.map(m => m.sequence), [30, 40, 50]);
  assertEquals(f.olderFlags.at(-1), true); // live has_more=false is not the older boundary
  const loading = f.client.loadOlder(); await f.client.loadOlder();
  assertEquals(f.commands.at(-1), { kind: 'history', selector: { subject_id: 's', conversation_id: 'c', after_sequence: 50 }, query: { after_sequence: null, before_sequence: 30, limit: 100 } });
  f.listener.onEvent({ kind: 'messages', subscription_id: 'sub', page: page([message(50), message(60)]) });
  older({ kind: 'history', page: page([message(10), message(20)]) }); await loading;
  assertEquals(f.pages.at(-1)?.map(m => m.sequence), [10, 20, 30, 40, 50, 60]);
  assertEquals(f.olderFlags.at(-1), false);
  assertEquals(f.errors, []); f.client.close();
});

Deno.test('aborted initial history and stale older result after reconnect cannot contaminate a new subscription', async () => {
  const initial = fixture(); let release!: (result: MessagingResult) => void;
  initial.initialHandler = () => new Promise(resolve => { release = resolve; });
  initial.listener.onStatus('open'); await flush(); initial.controller.abort();
  release({ kind: 'history', page: page([message(9)]) }); await flush();
  assertEquals(initial.pages, []);
  assertEquals(initial.commands.map(c => c.kind), ['open', 'history']);

  const f = fixture(); f.initialPage = { ...page([message(30)]), has_more: true };
  f.listener.onStatus('open'); await flush();
  f.handler = command => command.kind === 'history' ? new Promise(resolve => { release = resolve; }) : Promise.resolve({ kind: 'subscribed', subscription_id: 'sub', selector: { subject_id: 's', conversation_id: 'c', after_sequence: 30 }, page: page([message(40)]) });
  const loading = f.client.loadOlder();
  f.listener.onStatus('closed'); f.listener.onStatus('open'); await flush();
  release({ kind: 'history', page: page([message(10)]) }); await loading;
  assertEquals(f.pages.at(-1)?.map(m => m.sequence), [30, 40]);
  assertEquals(f.olderFlags.at(-1), true); f.client.close();
});

Deno.test('refresh while the initial subscription ACK is pending does not create competing subscriptions', async () => {
  const f = fixture(); let release!: (result: MessagingResult) => void;
  f.initialPage = page([message(30)]);
  f.handler = command => command.kind === 'open' ? Promise.resolve({ kind: 'opened', conversation }) : new Promise(resolve => { release = resolve; });
  f.listener.onStatus('open'); await flush();
  await f.client.refresh();
  assertEquals(f.commands.map(c => c.kind), ['open', 'history', 'subscribe']);
  release({ kind: 'subscribed', subscription_id: 'sub', selector: { subject_id: 's', conversation_id: 'c', after_sequence: 30 }, page: page([message(40)]) }); await flush();
  assertEquals(f.pages.at(-1)?.map(m => m.sequence), [30, 40]);
  assertEquals(f.errors, []); f.client.close();
});

Deno.test('two user rows claiming the same operation cannot establish history evidence', async () => {
  const f = fixture();
  f.listener.onStatus('open');
  await flush();
  const rows = [1, 2].map(n => ({
    ...message(n), sender: { kind: 'user' as const, account_id: 'a' },
    operation_id: 'same', last_user_message_id: `m-${n}`,
  }));
  f.listener.onEvent({ kind: 'messages', subscription_id: 'sub', page: page(rows) });
  assertEquals(f.errors, [0]);
  assertEquals(f.pages.at(-1), []);
  f.client.close();
});
