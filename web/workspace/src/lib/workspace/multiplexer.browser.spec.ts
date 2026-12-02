// @vitest-environment happy-dom

import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import { WorkspaceMultiplexer } from './multiplexer';
import type { Event as ProtocolEvent, InternalWorkerSnapshot } from '#lib/generated/protocol.ts';
import { createConsoleProjector, consoleWorkerViews } from './console/model.ts';
import { subscribeInternalConsole } from './console/internal-subscription.ts';

type SocketEvent = 'open' | 'message' | 'error' | 'close';
type SocketListener = (event: { data?: unknown }) => void;

class FakeWebSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSED = 3;
  static instances: FakeWebSocket[] = [];

  readyState = FakeWebSocket.CONNECTING;
  readonly sent: string[] = [];
  readonly closes: Array<[number | undefined, string | undefined]> = [];
  readonly #listeners = new Map<SocketEvent, SocketListener[]>();

  constructor(readonly url: URL) {
    FakeWebSocket.instances.push(this);
  }

  addEventListener(kind: SocketEvent, listener: SocketListener): void {
    const listeners = this.#listeners.get(kind) ?? [];
    listeners.push(listener);
    this.#listeners.set(kind, listeners);
  }

  send(value: string): void {
    this.sent.push(value);
  }

  close(code?: number, reason?: string): void {
    if (
      code !== undefined &&
      code !== 1000 &&
      (code < 3000 || code > 4999)
    ) {
      throw new DOMException('Invalid WebSocket close code', 'InvalidAccessError');
    }
    this.closes.push([code, reason]);
    if (this.readyState === FakeWebSocket.CLOSED) return;
    this.readyState = FakeWebSocket.CLOSED;
    this.#emit('close');
  }

  open(): void {
    this.readyState = FakeWebSocket.OPEN;
    this.#emit('open');
  }

  message(value: unknown): void {
    this.#emit('message', { data: value });
  }

  #emit(kind: SocketEvent, event: { data?: unknown } = {}): void {
    for (const listener of this.#listeners.get(kind) ?? []) listener(event);
  }
}

beforeEach(() => {
  FakeWebSocket.instances = [];
  vi.stubGlobal('WebSocket', FakeWebSocket);
  vi.stubGlobal('fetch', vi.fn().mockResolvedValue(new Response(null, { status: 200 })));
});

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

test('invalid inbound frame closes before dispatch and reconnects for a fresh snapshot', async () => {
  vi.useFakeTimers();
  const multiplexer = new WorkspaceMultiplexer('workspace-validation-test');
  const onFrame = vi.fn();
  const onStatus = vi.fn();
  multiplexer.subscribe({ topic: 'workspace_workers' }, { onFrame, onStatus });

  const first = FakeWebSocket.instances[0];
  expect(first).toBeDefined();
  first.open();
  expect(first.sent).toHaveLength(1);

  first.message(
    JSON.stringify({
      protocol_version: 2,
      frame: 'event',
      message: {
        event: 'subscription_closed',
        data: {
          subscription_id: 'subscription-1',
          code: 'lagged',
          message: 'untrusted detail',
          newer_field: true,
        },
      },
    }),
  );

  expect(onFrame).not.toHaveBeenCalled();
  expect(first.closes).toEqual([[4002, 'Invalid workspace protocol frame']]);
  expect(onStatus).toHaveBeenLastCalledWith('closed', {
    kind: 'protocol',
    message: 'Workspace protocol frame rejected',
  });
  expect(JSON.stringify(onStatus.mock.calls)).not.toContain('untrusted detail');

  await vi.advanceTimersByTimeAsync(500);
  const second = FakeWebSocket.instances[1];
  expect(second).toBeDefined();
  second.open();
  expect(second.sent).toHaveLength(1);
  expect(JSON.parse(second.sent[0]).message.method).toBe('subscribe_events');

  first.open();
  first.message('{"protocol_version":2,"frame":"invalid"}');
  expect(second.sent).toHaveLength(1);
  expect(second.closes).toEqual([]);
  multiplexer.dispose();
});

test('normal disposal closes silently and never schedules a reconnect', () => {
  vi.useFakeTimers();
  const multiplexer = new WorkspaceMultiplexer('workspace-dispose-test');
  const onStatus = vi.fn();
  multiplexer.subscribe(
    { topic: 'workspace_workers' },
    { onFrame: vi.fn(), onStatus },
  );

  const socket = FakeWebSocket.instances[0];
  socket.open();
  onStatus.mockClear();
  multiplexer.dispose();

  expect(socket.closes).toEqual([[undefined, undefined]]);
  expect(onStatus).not.toHaveBeenCalled();
  vi.advanceTimersByTime(1_000);
  expect(FakeWebSocket.instances).toHaveLength(1);
});

test('terminal subscription closure does not retry or report normal socket cleanup as transport failure', () => {
  vi.useFakeTimers();
  const multiplexer = new WorkspaceMultiplexer('workspace-terminal-test');
  const onFrame = vi.fn();
  const onStatus = vi.fn();
  multiplexer.subscribe(
    { topic: 'workspace_workers' },
    { onFrame, onStatus },
  );

  const socket = FakeWebSocket.instances[0];
  socket.open();
  const request = JSON.parse(socket.sent[0]);
  socket.message(JSON.stringify({
    protocol_version: 2,
    frame: 'response',
    message: {
      result: 'subscribed',
      payload: {
        request_id: request.message.params.request_id,
        subscription_id: 'subscription-terminal',
        selector: { topic: 'workspace_workers' },
        snapshot: { topic: 'workers', data: { workers: [] } },
      },
    },
  }));
  onStatus.mockClear();
  const sentBeforeClosure = socket.sent.length;

  socket.message(JSON.stringify({
    protocol_version: 2,
    frame: 'event',
    message: {
      event: 'subscription_closed',
      data: {
        subscription_id: 'subscription-terminal',
        code: 'unauthorized',
        message: 'Workspace Worker subscription is no longer authorized',
      },
    },
  }));

  expect(onFrame).toHaveBeenCalledTimes(2);
  expect(onStatus).not.toHaveBeenCalled();
  expect(socket.sent).toHaveLength(sentBeforeClosure);
  expect(socket.closes).toEqual([[undefined, undefined]]);
  vi.advanceTimersByTime(1_000);
  expect(FakeWebSocket.instances).toHaveLength(1);
});

test('valid subscription closure remains isolated and resubscribes only its selector', () => {
  const multiplexer = new WorkspaceMultiplexer('workspace-isolation-test');
  const workersFrame = vi.fn();
  const workersStatus = vi.fn();
  const workdirsFrame = vi.fn();
  const workdirsStatus = vi.fn();
  multiplexer.subscribe(
    { topic: 'workspace_workers' },
    { onFrame: workersFrame, onStatus: workersStatus },
  );
  multiplexer.subscribe(
    { topic: 'workspace_workdirs' },
    { onFrame: workdirsFrame, onStatus: workdirsStatus },
  );

  const socket = FakeWebSocket.instances[0];
  socket.open();
  const requests = socket.sent.map((value) => JSON.parse(value));
  expect(requests).toHaveLength(2);
  for (const [index, request] of requests.entries()) {
    if (request.frame !== 'request' || request.message.method !== 'subscribe_events') {
      throw new Error('expected subscribe request');
    }
    const selector = request.message.params.selector;
    const snapshot =
      selector.topic === 'workspace_workers'
        ? { topic: 'workers', data: { workers: [] } }
        : { topic: 'workspace_workdirs', data: { workdirs: [] } };
    socket.message(
      JSON.stringify({
        protocol_version: 2,
        frame: 'response',
        message: {
          result: 'subscribed',
          payload: {
            request_id: request.message.params.request_id,
            subscription_id: `subscription-${index + 1}`,
            selector,
            snapshot,
          },
        },
      }),
    );
  }

  const sentBeforeClosure = socket.sent.length;
  socket.message(
    JSON.stringify({
      protocol_version: 2,
      frame: 'event',
      message: {
        event: 'subscription_closed',
        data: {
          subscription_id: 'subscription-1',
          code: 'lagged',
          message: 'resubscribe for a fresh snapshot',
        },
      },
    }),
  );

  expect(workersFrame).toHaveBeenCalledTimes(2);
  expect(workersStatus).toHaveBeenLastCalledWith('connecting');
  expect(workdirsFrame).toHaveBeenCalledTimes(1);
  expect(workdirsStatus).not.toHaveBeenCalledWith('connecting');
  expect(socket.sent).toHaveLength(sentBeforeClosure + 1);
  expect(JSON.parse(socket.sent.at(-1)!).message.params.selector).toEqual({
    topic: 'workspace_workers',
  });
  expect(socket.closes).toEqual([]);
  multiplexer.dispose();
});

test('messaging and Worker subscriptions share one socket and terminate independently', async () => {
  const multiplexer = new WorkspaceMultiplexer('workspace-messaging');
  const worker = multiplexer.subscribe({ topic: 'workspace_workers' }, { onFrame: vi.fn() });
  const onEvent = vi.fn(); const onStatus = vi.fn();
  const chat = multiplexer.connectMessaging({ onEvent, onStatus });
  const socket = FakeWebSocket.instances[0]; socket.open();
  expect(FakeWebSocket.instances).toHaveLength(1);
  const selector = { subject_id: 's', conversation_id: 'c', after_sequence: 0 };
  const pending = chat.request({ kind: 'subscribe', selector }, new AbortController().signal);
  const request = JSON.parse(socket.sent.at(-1)!);
  socket.message(JSON.stringify({ protocol_version: 2, frame: 'messaging_response', message: { request_id: request.message.request_id, result: { kind: 'subscribed', subscription_id: 'chat-1', selector, page: { conversation: { id: 'c', subject_id: 's', participant_account_id: 'a', last_user_message_id: null }, messages: [], has_more: false } } } }));
  expect((await pending).kind).toBe('subscribed');
  worker.close(); expect(socket.closes).toEqual([]);
  socket.message(JSON.stringify({ protocol_version: 2, frame: 'messaging_event', message: { kind: 'closed', subscription_id: 'chat-1', reason: 'lagged' } }));
  expect(onEvent).toHaveBeenCalledWith({ kind: 'closed', subscription_id: 'chat-1', reason: 'lagged' });
  expect(socket.closes).toEqual([]);
  chat.close(); expect(socket.closes).toEqual([[undefined, undefined]]);
});

test('messaging-only disconnect reconnects and an aborted late subscribe is explicitly released', async () => {
  vi.useFakeTimers();
  const multiplexer = new WorkspaceMultiplexer('messaging-reconnect');
  const chat = multiplexer.connectMessaging({ onEvent: vi.fn(), onStatus: vi.fn() });
  const first = FakeWebSocket.instances[0]; first.open(); first.close();
  await vi.advanceTimersByTimeAsync(500);
  const socket = FakeWebSocket.instances[1]; expect(socket).toBeDefined(); socket.open();
  const controller = new AbortController();
  const selector = { subject_id: 's', conversation_id: 'c', after_sequence: 0 };
  const pending = chat.request({ kind: 'subscribe', selector }, controller.signal);
  const request = JSON.parse(socket.sent.at(-1)!);
  controller.abort(); await expect(pending).rejects.toThrow('outcome unknown');
  socket.message(JSON.stringify({ protocol_version: 2, frame: 'messaging_response', message: { request_id: request.message.request_id, result: { kind: 'subscribed', subscription_id: 'orphan', selector, page: { conversation: { id: 'c', subject_id: 's', participant_account_id: 'a', last_user_message_id: null }, messages: [], has_more: false } } } }));
  expect(JSON.parse(socket.sent.at(-1)!).message.command).toEqual({ kind: 'unsubscribe', subscription_id: 'orphan' });
  chat.close();
});

test('a timed-out messaging subscribe cleans up its late ACK and a fresh subscribe remains live beside Workers', async () => {
  vi.useFakeTimers();
  const mux = new WorkspaceMultiplexer('workspace-messaging-timeout');
  const workerFrames = vi.fn();
  mux.subscribe({ topic: 'workspace_workers' }, { onFrame: workerFrames, onStatus: vi.fn() });
  const events = vi.fn();
  const lane = mux.connectMessaging({ onEvent: events, onStatus: vi.fn() });
  const socket = FakeWebSocket.instances[0]; socket.open();
  const selector = { subject_id: 's', conversation_id: 'c', after_sequence: 0 };
  const expired = lane.request({ kind: 'subscribe', selector }, new AbortController().signal);
  const outcome = expect(expired).rejects.toThrow('Messaging outcome unknown');
  const old = JSON.parse(socket.sent.at(-1)!);
  await vi.advanceTimersByTimeAsync(15001); await outcome;
  const page = { conversation: { id: 'c', subject_id: 's', participant_account_id: 'a', last_user_message_id: null }, messages: [], has_more: false };
  const subscribed = (request_id: string, subscription_id: string) => ({ protocol_version: 2, frame: 'messaging_response', message: { request_id, result: { kind: 'subscribed', selector, subscription_id, page } } });
  socket.message(JSON.stringify(subscribed(old.message.request_id, 'orphan')));
  expect(JSON.parse(socket.sent.at(-1)!).message.command).toEqual({ kind: 'unsubscribe', subscription_id: 'orphan' });
  const fresh = lane.request({ kind: 'subscribe', selector }, new AbortController().signal);
  const next = JSON.parse(socket.sent.at(-1)!);
  socket.message(JSON.stringify(subscribed(next.message.request_id, 'fresh'))); await fresh;
  socket.message(JSON.stringify({ protocol_version: 2, frame: 'messaging_event', message: { kind: 'messages', subscription_id: 'fresh', page } }));
  expect(events).toHaveBeenCalledOnce();
  expect(socket.closes).toEqual([]); expect(FakeWebSocket.instances).toHaveLength(1);
  const workers = JSON.parse(socket.sent[0]);
  socket.message(JSON.stringify({ protocol_version: 2, frame: 'response', message: { result: 'subscribed', payload: { request_id: workers.message.params.request_id, subscription_id: 'workers', selector: { topic: 'workspace_workers' }, snapshot: { topic: 'workers', data: { workers: [] } } } } }));
  expect(workerFrames).toHaveBeenCalledOnce();
  mux.dispose();
});

for (const status of [401, 403, 404]) {
  test(`WS failure followed by HTTP ${status} stops retries and exposes access failure`, async () => {
    vi.useFakeTimers();
    const fetcher = vi.fn().mockResolvedValue(new Response(null, { status }));
    vi.stubGlobal('fetch', fetcher);
    const mux = new WorkspaceMultiplexer('workspace-a');
    const onStatus = vi.fn();
    mux.subscribe({ topic: 'workspace_workers' }, { onFrame: vi.fn(), onStatus });
    FakeWebSocket.instances[0].close();
    await vi.advanceTimersByTimeAsync(10000);
    expect(fetcher).toHaveBeenCalledTimes(1);
    expect(fetcher.mock.calls[0][0]).toBe('/api/w/workspace-a/workspace');
    expect(onStatus.mock.lastCall?.[1].kind).toBe('authorization');
    expect(FakeWebSocket.instances).toHaveLength(1);
    mux.subscribe({ topic: 'workspace_workers' }, { onFrame: vi.fn(), onStatus });
    expect(FakeWebSocket.instances).toHaveLength(1);
    mux.dispose();
  });
}

for (const response of ['server-error', 'offline'] as const) {
  test(`${response} during access check does not invent a permission denial`, async () => {
    vi.useFakeTimers();
    vi.stubGlobal('fetch', response === 'offline'
      ? vi.fn().mockRejectedValue(new TypeError('offline'))
      : vi.fn().mockResolvedValue(new Response(null, { status: 500 })));
    const mux = new WorkspaceMultiplexer('workspace-a');
    const onStatus = vi.fn();
    mux.subscribe({ topic: 'workspace_workers' }, { onFrame: vi.fn(), onStatus });
    FakeWebSocket.instances[0].close();
    await vi.advanceTimersByTimeAsync(1000);
    expect(FakeWebSocket.instances).toHaveLength(2);
    expect(onStatus.mock.calls.some(call => call[1]?.kind === 'authorization')).toBe(false);
    mux.dispose();
  });
}

test('disposed connection ignores late access check and cannot reconnect', async () => {
  vi.useFakeTimers();
  let resolve!: (response: Response) => void;
  vi.stubGlobal('fetch', () => new Promise(r => { resolve = r; }));
  const mux = new WorkspaceMultiplexer('workspace-a');
  const onStatus = vi.fn();
  mux.subscribe({ topic: 'workspace_workers' }, { onFrame: vi.fn(), onStatus });
  FakeWebSocket.instances[0].close();
  mux.dispose();
  resolve(new Response(null, { status: 403 }));
  await vi.advanceTimersByTimeAsync(10000);
  expect(FakeWebSocket.instances).toHaveLength(1);
  expect(onStatus.mock.calls.some(call => call[1]?.kind === 'authorization')).toBe(false);
});

function discovery(sessionId: string, children: InternalWorkerSnapshot[] = []): InternalWorkerSnapshot {
  return {
    worker: { session_id: sessionId, parent_session_id: 'root-session', name: 'same-name', kind: 'sub_worker' },
    session: null,
    state: null,
    status: 'stopped',
    in_flight: { blocks: [], commands: [], compaction: null },
    internal_workers: children,
  };
}

function consoleSnapshot(text: string, children: InternalWorkerSnapshot[] = []): ProtocolEvent {
  return {
    event: 'snapshot', data: {
      session: {
        entries: [{ kind: 'message', role: 'assistant', content: [{ kind: 'text', text }],
          entry_id: 'answer-1', timestamp: 1, provenance: 'model_output', derived_from: [] }],
        pending_submissions: { notification_count: 0, head_id: null, submissions: [] },
      },
      greeting: { worker_name: 'worker-a', cwd: '/repo', provider: 'test', model: 'test',
        scope_summary: 'test', tools: [], context_window: 1000, context_tokens: 1 },
      state: { state_sequence: 0, last_command_id: 0, state: { kind: 'idle' }, flow: { kind: 'none' } },
      in_flight: { blocks: [], commands: [] }, internal_workers: children,
    },
  };
}

function selectedSnapshot(sessionId: string, text: string, children: InternalWorkerSnapshot[] = []): ProtocolEvent {
  const root = consoleSnapshot(text) as Extract<ProtocolEvent, { event: "snapshot" }>;
  return { event: "internal_worker_snapshot", data: { snapshot: {
    ...discovery(sessionId, children), session: root.data.session, greeting: null, state: null,
  } } };
}

function subscribeRequests(socket: FakeWebSocket) {
  return socket.sent.map(value => JSON.parse(value)).filter(frame =>
    frame.frame === 'request' && frame.message.method === 'subscribe_events');
}

function acceptConsole(socket: FakeWebSocket, request: ReturnType<typeof subscribeRequests>[number],
  subscriptionId: string, snapshot: ProtocolEvent) {
  socket.message(JSON.stringify({
    protocol_version: 2, frame: 'response', message: { result: 'subscribed', payload: {
      request_id: request.message.params.request_id, subscription_id: subscriptionId,
      selector: request.message.params.selector,
      snapshot: { topic: 'worker_protocol', data: { worker_id: 'worker-a', events: [snapshot] } },
    } },
  }));
}

function consoleEvent(socket: FakeWebSocket, subscriptionId: string, event: ProtocolEvent) {
  socket.message(JSON.stringify({ protocol_version: 2, frame: 'event', message: { event: 'event', data: {
    subscription_id: subscriptionId, payload: { event: 'worker_protocol', data: { worker_id: 'worker-a', event } },
  } } }));
}

// Only the socket boundary is simulated: generated decode/selector validation,
// multiplexer routing, selected-session client and recursive console projection are real.
test('selected child and grandchild streams isolate bodies, failures and unsubscribe from parent and other consoles', () => {
  const mux = new WorkspaceMultiplexer('selected-child');
  const projector = createConsoleProjector();
  let rootSequence = 0;
  mux.subscribe({ topic: 'worker_protocol', runtime_id: 'runtime-a', worker_id: 'worker-a' }, {
    onFrame(frame) {
      if (frame.frame === 'response' && frame.message.result === 'subscribed' && frame.message.payload.snapshot.topic === 'worker_protocol') {
        projector.append(frame.message.payload.snapshot.data.events.map(event => ({ eventId: `root-${++rootSequence}`, event })));
      } else if (frame.frame === 'event' && frame.message.event === 'event' && frame.message.data.payload.event === 'worker_protocol') {
        projector.append([{ eventId: `root-${++rootSequence}`, event: frame.message.data.payload.data.event }]);
      }
    },
  });
  try {
    const socket = FakeWebSocket.instances[0];
    socket.open();
    const grandchild = discovery('grandchild');
    grandchild.worker.parent_session_id = 'child-a';
    const children = [discovery('child-a', [grandchild]), discovery('child-b')];
    acceptConsole(socket, subscribeRequests(socket)[0], 'root', consoleSnapshot('root body', children));
    expect(consoleWorkerViews(projector.snapshot()).map(view => view.sessionId)).toEqual([null, 'child-a', 'grandchild', 'child-b']);
    expect(projector.snapshot().internalWorkers[0].console.lines).toEqual([]);
    expect(subscribeRequests(socket)).toHaveLength(1); // discovery never auto-subscribes

    const childState = vi.fn();
    const closeA = subscribeInternalConsole(mux, { worker_id: 'worker-a', runtime_id: 'runtime-a' }, 'child-a', {
      onEvents: events => { projector.append(events); }, onState: childState,
    });
    const otherConsole = createConsoleProjector();
    otherConsole.append([{ eventId: 'discovery', event: consoleSnapshot('other root', children) }]);
    const closeOther = subscribeInternalConsole(mux, { worker_id: 'worker-a', runtime_id: 'runtime-a' }, 'child-a', {
      onEvents: events => { otherConsole.append(events); }, onState: vi.fn(),
    });
    const requests = subscribeRequests(socket);
    expect(requests[1].message.params.selector).toEqual({ topic: 'worker_protocol', worker_id: 'worker-a', runtime_id: 'runtime-a', internal_session_id: 'child-a' });
    acceptConsole(socket, requests[1], 'child-a-stream', selectedSnapshot('child-a', 'child body', [grandchild]));
    acceptConsole(socket, requests[2], 'other-console-stream', selectedSnapshot('child-a', 'other child body', [grandchild]));
    consoleEvent(socket, 'child-a-stream', { event: 'text_done', data: { text: 'only first console' } });
    expect(childState).toHaveBeenLastCalledWith({ kind: 'ready', source: 'live' });
    expect(projector.snapshot().lines.map(line => line.body)).toEqual(['root body']);
    expect(projector.snapshot().internalWorkers[0].console.lines.map(line => line.body)).toEqual(['child body', 'only first console']);
    expect(otherConsole.snapshot().internalWorkers[0].console.lines.map(line => line.body)).toEqual(['other child body']);

    closeA();
    const unsubs = socket.sent.map(value => JSON.parse(value)).filter(frame => frame.message?.method === 'unsubscribe_events');
    expect(unsubs.map(frame => frame.message.params.subscription_id)).toEqual(['child-a-stream']);
    consoleEvent(socket, 'child-a-stream', { event: 'text_done', data: { text: 'late ignored' } });
    const closeGrandchild = subscribeInternalConsole(mux, { worker_id: 'worker-a', runtime_id: 'runtime-a' }, 'grandchild', {
      onEvents: events => { projector.append(events); }, onState: vi.fn(),
    });
    acceptConsole(socket, subscribeRequests(socket).at(-1), 'grandchild-stream', selectedSnapshot('grandchild', 'grandchild retained body'));
    expect(consoleWorkerViews(projector.snapshot()).find(view => view.sessionId === 'grandchild')?.console.lines[0].body).toBe('grandchild retained body');
    const failedState = vi.fn();
    subscribeInternalConsole(mux, { worker_id: 'worker-a', runtime_id: 'runtime-a' }, 'child-b', {
      onEvents: events => { projector.append(events); }, onState: failedState,
    });
    socket.message(JSON.stringify({ protocol_version: 2, frame: 'response', message: { result: 'subscription_rejected', payload: {
      request_id: subscribeRequests(socket).at(-1).message.params.request_id, code: 'resource_not_found', message: 'Session unavailable',
    } } }));
    expect(failedState).toHaveBeenLastCalledWith({ kind: 'unavailable', reason: 'Session unavailable' });
    expect(socket.closes).toEqual([]);
    consoleEvent(socket, 'root', consoleSnapshot('root refreshed', children));
    expect(consoleWorkerViews(projector.snapshot()).find(view => view.sessionId === 'grandchild')?.console.lines[0].body).toBe('grandchild retained body');
    expect(projector.snapshot().internalWorkers[0].console.lines.some(line => line.body === 'late ignored')).toBe(false);
    consoleEvent(socket, 'other-console-stream', { event: 'text_done', data: { text: 'still subscribed' } });
    expect(otherConsole.snapshot().internalWorkers[0].console.lines.at(-1)?.body).toBe('still subscribed');
    closeOther();
    closeGrandchild();
  } finally { mux.dispose(); }
});

test('pending selected subscribe is released on late acceptance and internal methods never reach the socket', () => {
  const mux = new WorkspaceMultiplexer('selected-pending');
  mux.subscribe({ topic: 'worker_protocol', worker_id: 'worker-a' }, { onFrame: vi.fn() });
  try {
    const socket = FakeWebSocket.instances[0]; socket.open();
    const listener = { onFrame: vi.fn() };
    const selected = mux.subscribe({ topic: 'worker_protocol', worker_id: 'worker-a', internal_session_id: 'child-a' }, listener);
    expect(() => selected.sendWorkerMethod({ method: 'pause', params: { command: { command_id: 1 } } })).toThrow('read-only');
    const request = subscribeRequests(socket).at(-1);
    selected.close();
    acceptConsole(socket, request, 'late-child-stream', consoleSnapshot('never render'));
    expect(listener.onFrame).not.toHaveBeenCalled();
    expect(socket.sent.map(value => JSON.parse(value)).filter(frame => frame.message?.method === 'unsubscribe_events')
      .map(frame => frame.message.params.subscription_id)).toEqual(['late-child-stream']);
    expect(socket.sent.some(value => JSON.parse(value).frame === 'worker_protocol')).toBe(false);
  } finally { mux.dispose(); }
});

test('selected child reconnect replaces its snapshot before live without duplicating committed or in-flight lines', async () => {
  vi.useFakeTimers();
  const mux = new WorkspaceMultiplexer('selected-reconnect');
  const projector = createConsoleProjector();
  projector.append([{ eventId: 'root', event: consoleSnapshot('root body', [discovery('child-a')]) }]);
  const state = vi.fn();
  subscribeInternalConsole(mux, { worker_id: 'worker-a', runtime_id: 'runtime-a' }, 'child-a', {
    onEvents: events => { projector.append(events); }, onState: state,
  });
  try {
    const first = FakeWebSocket.instances[0]; first.open();
    acceptConsole(first, subscribeRequests(first)[0], 'old-stream', selectedSnapshot('child-a', 'child body'));
    consoleEvent(first, 'old-stream', { event: 'text_delta', data: { text: 'unfinished' } });
    expect(projector.snapshot().internalWorkers[0].console.lines.at(-1)?.streaming).toBe(true);
    first.close();
    expect(state.mock.lastCall?.[0].kind).toBe('stale');
    await vi.advanceTimersByTimeAsync(500);
    const second = FakeWebSocket.instances[1]; second.open();
    expect(subscribeRequests(second)[0].message.params.selector.internal_session_id).toBe('child-a');
    acceptConsole(second, subscribeRequests(second)[0], 'new-stream', selectedSnapshot('child-a', 'fresh child body'));
    consoleEvent(first, 'old-stream', { event: 'text_done', data: { text: 'old socket ignored' } });
    consoleEvent(second, 'new-stream', { event: 'text_done', data: { text: 'new live body' } });
    expect(projector.snapshot().internalWorkers[0].console.lines.map(line => line.body)).toEqual(['fresh child body', 'new live body']);
    expect(projector.snapshot().internalWorkers[0].console.observationUnavailable).toBe(true);
    expect(projector.snapshot().lines.map(line => line.body)).toEqual(['root body']);
  } finally { mux.dispose(); }
});

for (const initial of [
  consoleSnapshot('old initial event'),
  selectedSnapshot('different-saved-id', 'wrong session'),
  { event: 'internal_worker_snapshot', data: { snapshot: discovery('selected-id') } } as ProtocolEvent,
]) {
  test(`selected stream rejects incomplete or mismatched initial snapshot: ${JSON.stringify(initial).slice(0, 100)}`, () => {
    const onEvents = vi.fn();
    const onState = vi.fn();
    const fake = { subscribe(_selector: unknown, listener: { onFrame(frame: unknown): void }) {
      listener.onFrame({ frame: 'response', message: { result: 'subscribed', payload: {
        snapshot: { topic: 'worker_protocol', data: { events: [initial] } },
      } } });
      return { close: vi.fn() };
    } } as unknown as WorkspaceMultiplexer;
    subscribeInternalConsole(fake, { worker_id: 'worker-a', runtime_id: 'runtime-a' }, 'selected-id', { onEvents, onState });
    expect(onEvents).not.toHaveBeenCalled();
    expect(onState.mock.lastCall?.[0].kind).toBe('unavailable');
  });
}
