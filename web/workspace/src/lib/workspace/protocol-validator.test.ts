import { deepStrictEqual as assertEquals } from 'node:assert/strict';
import type { EventSubscriptionSelector, SubscriptionFrame } from '#lib/generated/protocol.ts';
import {
  decodeSubscriptionFrame,
  MAX_SUBSCRIPTION_STRING_BYTES,
  RUST_SERIALIZED_SUBSCRIPTION_FRAME_FIXTURES,
  subscriptionFrameMatchesSelector,
} from '#lib/generated/protocol-validator.ts';

declare const Deno: {
  test(name: string, fn: () => void | Promise<void>): void;
};

function assert(condition: unknown, message: string): asserts condition {
  if (!condition) throw new Error(message);
}

function subscribedFrame(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    protocol_version: 2,
    frame: 'response',
    message: {
      result: 'subscribed',
      payload: {
        request_id: 'request-1',
        subscription_id: 'subscription-1',
        selector: { topic: 'workspace_workers' },
        snapshot: { topic: 'workers', data: { workers: [] } },
        ...overrides,
      },
    },
  };
}

function decode(value: unknown) {
  return decodeSubscriptionFrame(JSON.stringify(value));
}

Deno.test('selected Worker subscription snapshots above 16 MiB decode without bundling descendant transcripts', () => {
  const fixture = decode(RUST_SERIALIZED_SUBSCRIPTION_FRAME_FIXTURES[2]);
  assert(fixture.ok, 'Rust snapshot fixture must decode');
  const frame = fixture.value;
  assert(frame.frame === 'event' && frame.message.event === 'event', 'expected event fixture');
  const payload = frame.message.data.payload;
  assert(payload.event === 'worker_protocol', 'expected Worker protocol fixture');
  const snapshot = payload.data.event;
  assert(snapshot.event === 'snapshot', 'expected snapshot fixture');
  const child = snapshot.data.internal_workers?.[0];
  assert(child, 'expected child snapshot fixture');
  const text = 'x'.repeat(1024 * 1024);
  snapshot.data.session.entries = Array.from({ length: 18 }, (_, index) => ({
    entry_id: `entry-${index}`, timestamp: 1, derived_from: [],
    provenance: 'model_output', kind: 'message', role: 'assistant',
    content: [{ kind: 'text', text }],
  }));
  snapshot.data.internal_workers = [{ ...child, session: null, in_flight: { blocks: [], commands: [] }, internal_workers: [] }];
  const input = JSON.stringify(subscribedFrame({
    selector: { topic: 'worker_protocol', worker_id: 'worker-1', internal_session_id: child.worker.session_id },
    snapshot: { topic: 'worker_protocol', data: { worker_id: 'worker-1', events: [snapshot] } },
  }));
  assert(new TextEncoder().encode(input).byteLength > 16 * 1024 * 1024, 'fixture must exceed the old limit');
  const result = decodeSubscriptionFrame(input);
  assert(result.ok, result.ok ? '' : `large snapshot rejected: ${result.reason}`);
  assertEquals(JSON.stringify(result.value), input);
});

Deno.test('generated subscription validator accepts a current exact frame', () => {
  const result = decode(subscribedFrame());
  assert(result.ok, `expected valid frame, got ${JSON.stringify(result)}`);
  assert(result.value.frame === 'response', 'expected response frame');
});

Deno.test('Browser lane rejects Runtime-only direct replies and snapshot refreshes', () => {
  for (const message of [
    { result: 'worker_protocol_method_result', payload: {
      request_id: 'request-1', subscription_id: 'subscription-1', events: [],
    } },
    { result: 'snapshot_refreshed', payload: {
      request_id: 'request-1', subscription_id: 'subscription-1',
      snapshot: { topic: 'workers', data: { workers: [] } },
    } },
  ]) {
    assert(!decode({ protocol_version: 2, frame: 'response', message }).ok,
      'Runtime-only response was promoted into Browser input');
  }
});

Deno.test('pending submission previews accept new and legacy runtime payloads', () => {
  for (const preview of [undefined, '日本語 <b>literal</b>', null]) {
    const result = decode(subscribedFrame({
      selector: { topic: 'worker_protocol', worker_id: 'worker-1' },
      snapshot: { topic: 'worker_protocol', data: {
        worker_id: 'worker-1',
        events: [{ event: 'pending_submissions_changed', data: { pending: {
          notification_count: 0, head_id: 'queued-1',
          submissions: [{ submission_id: 'queued-1', accepted_at_ms: 1,
            segment_count: 1, byte_len: 10, ...(preview === undefined ? {} : { preview }) }],
        } } }],
      } },
    }));
    assert(result.ok, `pending preview rejected: ${JSON.stringify(result)}`);
  }
});

Deno.test('pending notification previews accept new and legacy runtime payloads', () => {
  for (const previews of [undefined, [], ['通知 <b>literal</b>']]) {
    const result = decode(subscribedFrame({
      selector: { topic: 'worker_protocol', worker_id: 'worker-1' },
      snapshot: { topic: 'worker_protocol', data: {
        worker_id: 'worker-1',
        events: [{ event: 'pending_submissions_changed', data: { pending: {
          notification_count: 1, head_id: 'notification-head', submissions: [],
          ...(previews === undefined ? {} : { notification_previews: previews }),
        } } }],
      } },
    }));
    assert(result.ok, `notification previews rejected: ${JSON.stringify(result)}`);
  }
});

Deno.test('generated subscription validator accepts an external Workdir Worker', () => {
  const result = decode(subscribedFrame({
    snapshot: {
      topic: 'workers',
      data: {
        workers: [
          {
            worker_id: 'worker-1',
            runtime_id: 'runtime-1',
            resource_key: 'worker-resource-1',
            availability: 'observed',
            state: 'idle',
            has_running_internal_workers: false,
            workspace_id: 'workspace-1',
            display_name: 'Companion',
            profile: 'companion',
            workdir_attachments: [
              {
                alias: 'workspace',
                working_directory_id: 'external-workdir-1',
              },
            ],
          },
        ],
      },
    },
  }));
  assert(result.ok, `external Workdir Worker was rejected: ${JSON.stringify(result)}`);
});

Deno.test('generated Worker lifecycle validation preserves unknown observations without inferring stopped', () => {
  for (const lifecycle of [
    undefined, null, 'not_started', 'awaiting_restore', 'active', 'stopped',
    'creating', 'restoring', 'stopping', 'recovery_required',
  ]) {
    const frame = subscribedFrame({
      snapshot: { topic: 'workers', data: { workers: [{
        worker_id: 'worker-1', runtime_id: 'runtime-1', availability: 'unavailable',
        state: 'stopped', has_running_internal_workers: false,
        ...(lifecycle === undefined ? {} : { lifecycle }),
      }] } },
    });
    const result = decode(frame);
    assert(result.ok, `lifecycle observation rejected: ${JSON.stringify(result)}`);
    assertEquals(result.value, frame);
  }
  for (const lifecycle of ['unknown', 'running', 'future_lifecycle', 0, {}]) {
    const result = decode(subscribedFrame({
      snapshot: { topic: 'workers', data: { workers: [{
        worker_id: 'worker-1', availability: 'observed', state: 'stopped',
        has_running_internal_workers: false, lifecycle,
      }] } },
    }));
    assert(!result.ok, `invalid lifecycle accepted: ${JSON.stringify(lifecycle)}`);
  }
});

Deno.test('Rust-serialized compatibility fixtures satisfy the generated Browser contract', () => {
  for (const fixture of RUST_SERIALIZED_SUBSCRIPTION_FRAME_FIXTURES) {
    const result = decode(fixture);
    assert(result.ok, `Rust fixture was rejected: ${JSON.stringify(result)}`);
  }
});

Deno.test('generated subscription validator rejects malformed and newer shapes', () => {
  const cases: Array<[string, unknown]> = [
    ['malformed json', '{'],
    ['invalid discriminator', { ...subscribedFrame(), frame: 'future' }],
    ['missing required field', { frame: 'response', message: subscribedFrame().message }],
    ['unknown root field', { ...subscribedFrame(), secret: 'must-not-reflect' }],
    [
      'unknown nested field',
      subscribedFrame({ snapshot: { topic: 'workers', data: { workers: [], future: true } } }),
    ],
    ['wrong field type', { ...subscribedFrame(), protocol_version: '2' }],
    ['unsafe integer', { ...subscribedFrame(), protocol_version: Number.MAX_SAFE_INTEGER + 1 }],
    [
      'missing serialized Worker defaults',
      subscribedFrame({
        snapshot: {
          topic: 'workers',
          data: {
            workers: [
              { worker_id: 'worker-1', state: 'idle' },
            ],
          },
        },
      }),
    ],
    ['unsupported version', { ...subscribedFrame(), protocol_version: 1 }],
    [
      'newer Worker event',
      {
        protocol_version: 2,
        frame: 'event',
        message: {
          event: 'event',
          data: {
            subscription_id: 'subscription-1',
            payload: {
              event: 'worker_protocol',
              data: { worker_id: 'worker-1', event: { event: 'future_event' } },
            },
          },
        },
      },
    ],
    [
      'out-of-range Rust u32',
      {
        protocol_version: 2,
        frame: 'event',
        message: {
          event: 'event',
          data: {
            subscription_id: 'subscription-1',
            payload: {
              event: 'worker_protocol',
              data: {
                worker_id: 'worker-1',
                event: {
                  event: 'llm_retry',
                  data: {
                    llm_call: 1,
                    failed_attempt: 4_294_967_296,
                    max_attempts: 2,
                    wait_ms: 1,
                    elapsed_ms: 1,
                    error: 'retry',
                  },
                },
              },
            },
          },
        },
      },
    ],
  ];

  for (const [name, value] of cases) {
    const result = typeof value === 'string' ? decodeSubscriptionFrame(value) : decode(value);
    assert(!result.ok, `${name} unexpectedly passed`);
    assert(!JSON.stringify(result).includes('must-not-reflect'), `${name} reflected frame content`);
  }
});

Deno.test('generated subscription validator enforces Rust semantic bounds and selector pairing', () => {
  const oversizedIds = Array.from({ length: 257 }, (_, index) => `worker-${index}`);
  const cases: Array<[string, unknown]> = [
    [
      'oversized correlation id',
      subscribedFrame({ subscription_id: 'x'.repeat(129) }),
    ],
    [
      'oversized rejection message',
      {
        protocol_version: 2,
        frame: 'response',
        message: {
          result: 'subscription_rejected',
          payload: {
            request_id: 'request-1',
            code: 'invalid_request',
            message: 'x'.repeat(1025),
          },
        },
      },
    ],
    [
      'oversized selector collection',
      subscribedFrame({
        selector: { topic: 'worker_lifecycle', worker_ids: oversizedIds },
      }),
    ],
    [
      'selector snapshot mismatch',
      subscribedFrame({
        selector: { topic: 'worker_protocol', worker_id: 'worker-1' },
      }),
    ],
    [
      'duplicate snapshot worker',
      subscribedFrame({
        snapshot: {
          topic: 'workers',
          data: {
            workers: [
              {
                worker_id: 'worker-1',
                runtime_id: 'runtime-1',
                availability: 'observed',
                state: 'idle',
                has_running_internal_workers: false,
              },
              {
                worker_id: 'worker-1',
                runtime_id: 'runtime-1',
                availability: 'observed',
                state: 'running',
                has_running_internal_workers: false,
              },
            ],
          },
        },
      }),
    ],
    [
      'server-to-Browser direction mismatch',
      {
        protocol_version: 2,
        frame: 'request',
        message: {
          method: 'unsubscribe_events',
          params: { request_id: 'request-1', subscription_id: 'subscription-1' },
        },
      },
    ],
  ];

  for (const [name, value] of cases) {
    const result = decode(value);
    assert(!result.ok, `${name} unexpectedly passed`);
  }
});

Deno.test('aggregate limits include keys in unconstrained Worker JSON values', () => {
  const oversizedKey = 'k'.repeat(MAX_SUBSCRIPTION_STRING_BYTES + 1);
  const result = decode({
    protocol_version: 2,
    frame: 'event',
    message: {
      event: 'event',
      data: {
        subscription_id: 'subscription-1',
        payload: {
          event: 'worker_protocol',
          data: {
            worker_id: 'worker-1',
            event: {
              event: 'system_item',
              data: { item: { [oversizedKey]: true } },
            },
          },
        },
      },
    },
  });
  assert(!result.ok && result.reason === 'aggregate_limit', 'oversized object key passed');
});

Deno.test('stateful selector validation fences a routed event before projection', () => {
  const frame: SubscriptionFrame = {
    protocol_version: 2,
    frame: 'event',
    message: {
      event: 'event',
      data: {
        subscription_id: 'subscription-1',
        payload: {
          event: 'worker_protocol',
          data: { worker_id: 'worker-2', event: { event: 'thinking_start' } },
        },
      },
    },
  };
  const decoded = decode(frame);
  assert(decoded.ok, `expected structurally valid event, got ${JSON.stringify(decoded)}`);
  const selector: EventSubscriptionSelector = {
    topic: 'worker_protocol',
    worker_id: 'worker-1',
  };
  assert(
    !subscriptionFrameMatchesSelector(decoded.value, selector),
    'mismatched Worker event crossed its subscription selector',
  );
});

Deno.test('generated subscription schema accepts invocation descriptors, context and typed user segments', () => {
  const descriptor = { identity: 'test/run', name: 'run', aliases: ['execute'], display_name: 'Run', description: 'Test',
    syntax: 'parenthesized', client_adapter: null, arguments: [{ name: 'count', position: 0, required: true,
      value_type: { kind: 'integer' }, completion: { kind: 'static', values: ['1', '2'] } }] };
  const frame = (events: unknown[]) => subscribedFrame({
    selector: { topic: 'worker_protocol', worker_id: 'worker-1' },
    snapshot: { topic: 'worker_protocol', data: { worker_id: 'worker-1', events } },
  });
  const completion = { event: 'completions', data: { kind: 'feature_argument', prefix: '1',
    context: { invocation: 'test/run', argument: 'count' },
    entries: [{ value: '1', is_dir: false, invocation: descriptor }] } };
  const segment = { kind: 'feature_invoke', invocation: { invocation_id: 'invoke-1', identity: 'test/run', name: 'run',
    arguments: [{ name: 'count', value: { kind: 'integer', value: 1 } }] } };
  const valid = decode(frame([completion, { event: 'user_message', data: { segments: [segment] } }]));
  assert(valid.ok, `invocation schema mismatch: ${JSON.stringify(valid)}`);
  const invalid = decode(frame([{ event: 'user_message', data: { segments: [{ ...segment, invocation: {
    ...segment.invocation, arguments: [{ name: 'count', value: { kind: 'integer', value: 9007199254740992 } }],
  } }] } }]));
  assert(!invalid.ok, 'generated invocation schema must reject unsafe wire integers');
  const newer = decode(frame([{ ...completion, data: { ...completion.data, entries: [
    { value: '1', is_dir: false, invocation: { ...descriptor, client_adapter: 'newer_adapter' } },
  ] } }]));
  assert(!newer.ok, 'unknown adapter capabilities must fail closed');
});

Deno.test('messaging pages use generated structural validation and bounded matching Subject identities', () => {
  const conversation = { id: 'c', subject_id: 's', participant_account_id: 'a', last_user_message_id: null };
  const message = { id: 'm', conversation_id: 'c', sequence: 7, created_at: "2026-11-01T05:30:00.000Z", sender: { kind: 'subject', subject_id: 's' }, text: 'public', reply_to: null, work_ref: null, operation_id: 'publish', last_user_message_id: null };
  const frame = { protocol_version: 2, frame: 'messaging_response', message: { request_id: 'r', result: { kind: 'subscribed', subscription_id: 'sub', selector: { subject_id: 's', conversation_id: 'c', after_sequence: 3 }, page: { conversation, messages: [message], has_more: false } } } };
  assertEquals(decodeSubscriptionFrame(JSON.stringify(frame)).ok, true);
  for (const mutate of [
    (v: typeof frame) => { v.message.result.selector.subject_id = 'other'; },
    (v: typeof frame) => { v.message.result.page.messages[0].sequence = Number.MAX_SAFE_INTEGER + 1; },
    (v: typeof frame) => { v.message.result.page.messages[0].text = 'é'.repeat(8193); },
    (v: typeof frame) => { v.message.result.page.messages[0].sender.subject_id = 'other'; },
    (v: typeof frame) => { v.message.result.page.messages[0].operation_id = 'control\u0000'; },
    (v: typeof frame) => { v.message.result.page.messages.push(v.message.result.page.messages[0]); },
  ]) {
    const invalid = structuredClone(frame); mutate(invalid);
    assertEquals(decodeSubscriptionFrame(JSON.stringify(invalid)).ok, false);
  }
  const missing = JSON.parse(JSON.stringify(frame)); delete missing.message.result.page.messages[0].reply_to;
  assertEquals(decodeSubscriptionFrame(JSON.stringify(missing)).ok, false);
  const extra = JSON.parse(JSON.stringify(frame)); extra.message.result.page.internal_session = [];
  assertEquals(decodeSubscriptionFrame(JSON.stringify(extra)).ok, false);
});

Deno.test('generated validator accepts common config results, unsolicited state and durable application/notification resume', () => {
  const state = { key: 'core.model', state_sequence: 3, effective: 'catalog/first', pending: 'catalog/second', failure: null };
  const frame = (event: unknown) => subscribedFrame({
    selector: { topic: 'worker_protocol', worker_id: 'worker-1' },
    snapshot: { topic: 'worker_protocol', data: { worker_id: 'worker-1', events: [event] } },
  });
  for (const request_id of ['request-1', '']) {
    for (const result of [
      { kind: 'listed', settings: [{ key: 'feature.fixture.enabled', owner: 'feature.fixture', value_schema: { type: 'boolean' }, writable: true, apply_at: 'immediate', choices: [{ label: 'Enabled', value: true }] }] },
      { kind: 'listed', settings: [{
        key: 'core.model', owner: 'core', value_schema: {}, writable: true, apply_at: 'run_boundary',
        choices: [{ label: 'First', value: 'catalog/first', metadata: { efforts: ['low', 'high'], budget_tokens: false } }],
      }] },
      { kind: 'value', state },
      { kind: 'value', state: {
        ...state, effective: { ref: 'catalog/first', reasoning: null }, pending: { ref: 'catalog/first', reasoning: 'high' },
      } },
      { kind: 'value', state: { ...state, state_sequence: 4, pending: null, failure: 'Preparation failed' } },
      { kind: 'rejected', code: 'conflict', message: 'Refresh state' },
    ]) {
      const value = frame({ event: 'config_result', data: { request_id, result } });
      const resultFrame = decode(value);
      assert(resultFrame.ok, `config rejected: ${JSON.stringify(resultFrame)}`);
      assertEquals(resultFrame.value, value);
    }
  }
  for (const entry of [
    { kind: 'config_applied', key: 'core.model', previous: 'catalog/first', value: 'catalog/second' },
    { kind: 'config_applied', key: 'core.model', previous: { ref: 'catalog/first', reasoning: null }, value: { ref: 'catalog/first', reasoning: 1024 } },
    { kind: 'config_applied', key: 'feature.fixture.enabled', previous: false, value: { count: 2 } },
    { kind: 'run_resumed', source: 'notification', active_run_turn_count: 1 },
  ]) {
    const value = frame({ event: 'session_entry_committed', data: { entry: {
      entry_id: 'entry-1', timestamp: 1, provenance: 'legacy_unknown', ...entry,
    } } });
    assert(decode(value).ok, `entry rejected: ${JSON.stringify(value)}`);
  }
  for (const invalid of [
    { event: 'config_result', data: { request_id: '', result: { kind: 'value', state: { ...state, state_sequence: -1 } } } },
    { event: 'config_result', data: { request_id: '', result: { kind: 'rejected', code: 'invented', message: 'No' } } },
    { event: 'config_result', data: { result: { kind: 'value', state } } },
  ]) assert(!decode(frame(invalid)).ok, 'invalid config result accepted');
});

Deno.test('personal notification snapshots and invalidations route only to the personal selector', () => {
  const selector: EventSubscriptionSelector = { topic: 'user_notifications' };
  const snapshot = decode(subscribedFrame({ selector, snapshot: { topic: 'user_notifications' } }));
  assert(snapshot.ok, 'personal subscribed barrier must decode');
  assert(subscriptionFrameMatchesSelector(snapshot.value, selector), 'personal barrier was not routed');
  assert(!subscriptionFrameMatchesSelector(snapshot.value, { topic: 'workspace_workers' }), 'personal barrier crossed into Worker projection');
  const event = decode({ protocol_version: 2, frame: 'event', message: { event: 'event', data: {
    subscription_id: 'subscription-1', payload: { event: 'user_notifications_changed' },
  } } });
  assert(event.ok, 'personal invalidation must decode');
  assert(subscriptionFrameMatchesSelector(event.value, selector), 'personal invalidation was not routed');
  assert(!subscriptionFrameMatchesSelector(event.value, { topic: 'workspace_workers' }), 'personal invalidation crossed into Worker projection');
  assert(!decode(subscribedFrame({ selector, snapshot: { topic: 'workers', data: { workers: [] } } })).ok, 'Worker snapshot accepted for personal selector');
});
