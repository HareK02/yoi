import { deepStrictEqual as equal, match, ok } from "node:assert/strict";
import {
  type ConfigDescriptor,
  type ConfigMethod,
  type ConfigResponse,
  type ConfigState,
  modelChoices,
  modelListStatuses,
  modelListsRefreshing,
  selectedModel,
  WorkerConfigClient,
  WorkerGenericConfig,
  WorkerModelSettings,
} from "./worker-config.ts";

declare const Deno: { test(name: string, fn: () => Promise<void>): void };

const second = {
  label: "Second",
  value: "catalog/second",
  metadata: { efforts: ["low", "high"], budget_tokens: false },
};
const descriptor: ConfigDescriptor = {
  key: "core.model",
  owner: "core",
  value_schema: { oneOf: [{ type: "string" }, { type: "object" }] },
  writable: true,
  apply_at: "run_boundary",
  choices: [{ label: "First", value: "catalog/first" }, second],
};
const initial: ConfigState = {
  key: "core.model",
  state_sequence: 0,
  effective: "catalog/first",
  pending: null,
  failure: null,
};

function fixture(timeoutMs = 10000) {
  const sent: ConfigMethod[] = [];
  const client = new WorkerConfigClient((method) => {
    sent.push(method);
  }, timeoutMs);
  const alerts: string[] = [];
  let settled = Promise.withResolvers<void>();
  const model = new WorkerModelSettings(
    client,
    (snapshot) => {
      if (!snapshot.busy) settled.resolve();
    },
    (message) => alerts.push(message),
  );
  const reply = (method: ConfigMethod, result: ConfigResponse) =>
    client.receive({
      event: "config_result",
      data: { request_id: method.params.request_id, result },
    });
  async function read(state = initial, writable = true) {
    settled = Promise.withResolvers<void>();
    if (!model.snapshot().busy) void model.refresh();
    await Promise.resolve();
    reply(sent.at(-1)!, { kind: "value", state });
    reply(sent.at(-2)!, {
      kind: "listed",
      settings: [{ ...descriptor, writable }],
    });
    await settled.promise;
    await Promise.resolve();
    equal(model.snapshot().busy, false);
  }
  async function reconcile(state: ConfigState) {
    await Promise.resolve();
    const method = sent.at(-1)!;
    equal(method.method, "config_get");
    reply(method, { kind: "value", state });
  }
  return { alerts, sent, client, model, reply, read, reconcile };
}

Deno.test("correlated list/get and a successful write do not optimistically change the effective model", async () => {
  const f = fixture();
  const refreshing = f.model.refresh();
  await Promise.resolve();
  equal(f.sent.map((method) => method.method), ["config_list", "config_get"]);
  f.client.receive({
    event: "config_result",
    data: {
      request_id: "another-ui",
      result: { kind: "value", state: { ...initial, effective: "not-ours" } },
    },
  });
  equal(f.model.snapshot().current, null);
  f.reply(f.sent[1], { kind: "value", state: initial });
  equal(f.model.snapshot().ready, false);
  f.reply(f.sent[0], { kind: "listed", settings: [descriptor] });
  await refreshing;
  equal(f.model.snapshot().ready, true);
  const setting = f.model.select("catalog/second");
  await Promise.resolve();
  equal(f.model.snapshot().busy, true);
  equal(f.model.snapshot().current?.effective, "catalog/first");
  const method = f.sent.at(-1)!;
  ok(method.method === "config_set");
  equal(method.params, {
    request_id: method.params.request_id,
    key: "core.model",
    value: { ref: "catalog/second", reasoning: null },
    expected_state_sequence: 0,
  });
  f.reply(method, {
    kind: "value",
    state: { ...initial, state_sequence: 1, pending: "catalog/second" },
  });
  await f.reconcile({
    ...initial,
    state_sequence: 1,
    pending: "catalog/second",
  });
  await setting;
  equal(f.model.snapshot().ready, true);
  equal(f.model.snapshot().current?.effective, "catalog/first");
  equal(f.model.snapshot().current?.pending, "catalog/second");
});

Deno.test("selection projects refs without losing pairs or sending choice metadata", async () => {
  const f = fixture();
  const effective = { ref: "catalog/first", reasoning: -1 };
  const pending = { ref: second.value, reasoning: null };
  const current = { ...initial, effective, pending, state_sequence: 7 };
  await f.read(current);
  equal(f.model.snapshot().current, current);
  equal(selectedModel(f.model.snapshot())?.ref, second.value);
  const setting = f.model.select(effective.ref);
  await Promise.resolve();
  equal(selectedModel(f.model.snapshot())?.ref, effective.ref);
  const method = f.sent.at(-1)!;
  ok(method.method === "config_set");
  equal(method.params.value, { ref: effective.ref, reasoning: null });
  equal(method.params.expected_state_sequence, 7);
  const updated = { ...current, state_sequence: 8, pending: null };
  f.reply(method, { kind: "value", state: updated });
  await f.reconcile(updated);
  await setting;
  equal(selectedModel(f.model.snapshot())?.ref, effective.ref);
  equal(f.model.snapshot().current, updated);
});

Deno.test("same-ref reasoning changes survive stale reads and reconcile against the receipt sequence", async () => {
  const f = fixture();
  const effective = { ref: second.value, reasoning: "low" };
  const pending = { ref: second.value, reasoning: "high" };
  const current = { ...initial, state_sequence: 5, effective, pending };
  await f.read(current);
  equal(f.model.snapshot().current, current);
  const setting = f.model.select(second.value, "low");
  await Promise.resolve();
  const method = f.sent.at(-1)!;
  ok(method.method === "config_set");
  equal(method.params.value, effective);
  const accepted = { ...current, state_sequence: 6 };
  f.reply(method, { kind: "value", state: accepted });
  await f.reconcile(current);
  await setting;
  equal(f.model.snapshot().ready, false);
  match(f.alerts.at(-1)!, /Stale/);
  const applied = { ...initial, state_sequence: 7, effective: pending };
  await f.read(applied);
  equal(f.model.snapshot().ready, true);
  equal(selectedModel(f.model.snapshot())?.ref, second.value);
  await f.read(accepted);
  equal(f.model.snapshot().current, applied);
  equal(f.model.snapshot().ready, false);
});

Deno.test("malformed model pairs do not replace a confirmed state", async () => {
  const f = fixture();
  await f.read();
  for (
    const invalid of [
      { ref: second.value },
      { ref: false, reasoning: null },
      { ref: second.value, reasoning: {} },
      { ref: second.value, reasoning: 1.5 },
    ]
  ) {
    for (const field of ["effective", "pending"]) {
      await f.read({ ...initial, [field]: invalid, state_sequence: 1 });
      equal(f.model.snapshot().ready, false);
      equal(f.model.snapshot().current, initial);
      match(f.model.snapshot().error!, /Unsupported model state/);
    }
  }
});

Deno.test("rejected config writes notify and automatically read back without replay", async () => {
  for (
    const code of [
      "unknown_key",
      "read_only",
      "invalid_value",
      "conflict",
      "request_conflict",
      "persistence_failed",
      "unavailable",
    ] as const
  ) {
    const f = fixture();
    await f.read();
    const setting = f.model.select("catalog/second");
    await Promise.resolve();
    f.reply(f.sent.at(-1)!, {
      kind: "rejected",
      code,
      message: "Not accepted",
    });
    await setting;
    equal(f.model.snapshot().current, initial);
    match(f.alerts.at(-1)!, new RegExp(code));
    equal(f.sent.slice(-2).map((m) => m.method), ["config_list", "config_get"]);
    equal(f.model.snapshot().ready, false);
    await f.read();
    equal(f.model.snapshot().ready, true);
  }
});

Deno.test("lost config replies trigger reconciliation and late/old-connection replies cannot overwrite refreshed state", async () => {
  const f = fixture(5);
  await f.read();
  const setting = f.model.select("catalog/second");
  await Promise.resolve();
  const lost = f.sent.at(-1)!;
  await setting;
  match(f.alerts.at(-1)!, /unknown/);
  f.reply(lost, {
    kind: "value",
    state: { ...initial, state_sequence: 1, pending: "catalog/second" },
  });
  equal(f.model.snapshot().current, initial);
  const reconnected = {
    ...initial,
    state_sequence: 2,
    effective: "catalog/second",
  };
  await f.read(reconnected);
  equal(f.model.snapshot().current, reconnected);
  equal(f.model.snapshot().ready, true);
  const next = f.model.select("catalog/first");
  await Promise.resolve();
  const old = f.sent.at(-1)!;

  f.model.disconnect(true);
  const newRead = f.read(initial);
  f.reply(old, {
    kind: "value",
    state: { ...initial, state_sequence: 3, pending: "catalog/first" },
  });
  await next;

  await newRead;
  equal(f.model.snapshot().current, initial);
});

Deno.test("reselection uses accepted state_sequence and choosing effective requests pending cancellation, not application", async () => {
  const f = fixture();
  await f.read();
  for (
    const [value, state_sequence, pending] of [[
      "catalog/second",
      0,
      "catalog/second",
    ], ["catalog/first", 1, null]] as const
  ) {
    const setting = f.model.select(value);
    await Promise.resolve();
    const method = f.sent.at(-1)!;
    ok(method.method === "config_set");
    equal(method.params.expected_state_sequence, state_sequence);
    equal(method.params.value, { ref: value, reasoning: null });
    f.reply(method, {
      kind: "value",
      state: { ...initial, state_sequence: state_sequence + 1, pending },
    });
    await f.reconcile({
      ...initial,
      state_sequence: state_sequence + 1,
      pending,
    });
    await setting;
    equal(f.model.snapshot().current?.effective, "catalog/first");
    equal(f.model.snapshot().current?.pending, pending);
  }
});

Deno.test("read-only/catalog restrictions prevent local writes; owner failures notify and unsafe sequences block edits", async () => {
  const f = fixture();
  await f.read(initial, false);
  const length = f.sent.length;
  await f.model.select("catalog/second");
  equal(f.sent.length, length);
  equal(f.model.snapshot().ready, true);
  await f.read();
  const afterRead = f.sent.length;
  await f.model.select("invented-model");
  equal(f.sent.length, afterRead);
  await f.read({ ...initial, failure: "Client preparation failed" });
  equal(f.model.snapshot().ready, true);
  equal(f.model.snapshot().current?.failure, "Client preparation failed");
  equal(f.model.snapshot().current?.effective, "catalog/first");
  match(f.alerts.at(-1)!, /preparation failed/);
  await f.read({ ...initial, failure: "" });
  equal(f.model.snapshot().ready, true);
  equal(f.model.snapshot().current?.failure, "");
  await f.read({ ...initial, state_sequence: Number.MAX_SAFE_INTEGER + 1 });
  equal(f.model.snapshot().ready, false);
  match(f.model.snapshot().error!, /state sequence/);
});

Deno.test("a committed change during a write triggers a fresh read after reconciliation", async () => {
  const f = fixture();
  await f.read();
  const setting = f.model.select("catalog/second");
  await Promise.resolve();
  const writing = f.sent.at(-1)!;
  void f.model.refresh();
  f.reply(writing, {
    kind: "value",
    state: { ...initial, state_sequence: 1, pending: "catalog/second" },
  });
  await f.reconcile({
    ...initial,
    state_sequence: 1,
    pending: "catalog/second",
  });
  await setting;
  // The event-triggered read follows the write.
  await Promise.resolve();
  f.reply(f.sent.at(-1)!, {
    kind: "value",
    state: { ...initial, state_sequence: 2, effective: "catalog/second" },
  });
  f.reply(f.sent.at(-2)!, { kind: "listed", settings: [descriptor] });
  await Promise.resolve();
  await Promise.resolve();
  equal(f.model.snapshot().ready, true);
  equal(f.model.snapshot().current?.effective, "catalog/second");
  equal(f.model.snapshot().current?.pending, null);
});

Deno.test("an old acceptance receipt cannot replace newer state before a fresh get", async () => {
  const f = fixture();
  await f.read({ ...initial, state_sequence: 4 });
  const setting = f.model.select("catalog/second");
  await Promise.resolve();
  f.reply(f.sent.at(-1)!, {
    kind: "value",
    state: { ...initial, state_sequence: 1, pending: "catalog/second" },
  });
  await Promise.resolve();
  equal(f.model.snapshot().current?.state_sequence, 4);
  equal(f.model.snapshot().ready, false);
  equal(f.model.snapshot().busy, true);
  await f.reconcile({
    ...initial,
    state_sequence: 5,
    effective: "catalog/second",
  });
  await setting;
  equal(f.model.snapshot().ready, true);
  equal(f.model.snapshot().current?.state_sequence, 5);
  equal(f.model.snapshot().current?.effective, "catalog/second");
});
Deno.test("switching carries only supported pending reasoning and never converts a budget to effort", async () => {
  for (
    const [previous, expected] of [["high", "high"], ["other", null], [
      -1,
      null,
    ], [null, null]] as const
  ) {
    const f = fixture();
    await f.read({
      ...initial,
      pending: { ref: "catalog/first", reasoning: previous },
    });
    await f.model.select(second.value, "high");
    const setting = f.model.select(second.value);
    await Promise.resolve();
    const method = f.sent.at(-1)!;
    ok(method.method === "config_set");
    const pending = { ref: second.value, reasoning: expected };
    equal(method.params.value, pending);
    const state = { ...initial, pending, state_sequence: 1 };
    f.reply(method, { kind: "value", state });
    await f.reconcile(state);
    await setting;
    await f.model.select(second.value, "invented");
    equal(f.sent.filter((m) => m.method === "config_set").length, 1);
  }
});

function genericFixture() {
  const sent: ConfigMethod[] = [];
  const client = new WorkerConfigClient((method) => {
    sent.push(method);
  });
  const reply = (method: ConfigMethod, result: ConfigResponse) =>
    client.receive({
      event: "config_result",
      data: { request_id: method.params.request_id, result },
    });
  async function untilSent(count: number) {
    for (let i = 0; i < 50 && sent.length < count; i++) {
      await Promise.resolve();
    }
    equal(sent.length, count);
  }
  return { sent, reply, untilSent, generic: new WorkerGenericConfig(client) };
}

const compactionDescriptor: ConfigDescriptor = {
  key: "core.compaction",
  owner: "core",
  value_schema: {},
  writable: true,
  apply_at: "run_boundary",
  choices: [],
};

Deno.test("generic config lists settings and shows one value", async () => {
  const f = genericFixture();
  const listing = f.generic.run({ kind: "list" });
  await f.untilSent(1);
  equal(f.sent[0].method, "config_list");
  f.reply(f.sent[0], {
    kind: "listed",
    settings: [compactionDescriptor, descriptor],
  });
  equal(
    await listing,
    "Config settings:\ncore.compaction (core, writable, run_boundary)\ncore.model (core, writable, run_boundary)",
  );

  const showing = f.generic.run({ kind: "show", key: "core.compaction" });
  await f.untilSent(2);
  f.reply(f.sent[1], {
    kind: "value",
    state: {
      key: "core.compaction",
      state_sequence: 3,
      effective: { enabled: true, threshold: 100 },
      pending: null,
      failure: null,
    },
  });
  equal(await showing, 'core.compaction: {"enabled":true,"threshold":100}');
});

Deno.test("generic config set reads sequence, writes, and reconciles", async () => {
  const f = genericFixture();
  const current: ConfigState = {
    key: "core.compaction",
    state_sequence: 3,
    effective: { enabled: true, threshold: 100 },
    pending: null,
    failure: null,
  };
  const setting = f.generic.run({
    kind: "set",
    key: "core.compaction",
    value: { threshold: 300 },
  });
  await f.untilSent(1);
  equal(f.sent[0].method, "config_get");
  f.reply(f.sent[0], { kind: "value", state: current });
  await f.untilSent(2);
  equal(f.sent[1].method, "config_set");
  equal(f.sent[1].params, {
    request_id: f.sent[1].params.request_id,
    key: "core.compaction",
    value: { threshold: 300 },
    expected_state_sequence: 3,
  });
  const applied: ConfigState = {
    ...current,
    state_sequence: 4,
    pending: { threshold: 300 },
  };
  f.reply(f.sent[1], { kind: "value", state: applied });
  await f.untilSent(3);
  equal(f.sent[2].method, "config_get");
  f.reply(f.sent[2], { kind: "value", state: applied });
  equal(
    await setting,
    'core.compaction: {"enabled":true,"threshold":100}; pending: {"threshold":300}',
  );
});

Deno.test("generic config refuses core.model writes", async () => {
  const f = genericFixture();
  let message = "";
  try {
    await f.generic.run({ kind: "set", key: "core.model", value: "x" });
  } catch (error) {
    message = error instanceof Error ? error.message : String(error);
  }
  equal(message, "Use the model picker to change core.model.");
  equal(f.sent.length, 0);
});

Deno.test("model list statuses parse descriptor metadata defensively", async () => {
  equal(modelListStatuses(null), []);
  equal(modelListStatuses(descriptor), []);
  const statuses = modelListStatuses({
    ...descriptor,
    metadata: {
      model_lists: {
        fixture: { state: "ok", count: 3 },
        gone: { state: "empty" },
        broken: { state: "error", message: "timed out" },
        weird: { state: "mystery" },
        bad: "nope",
      },
    },
  });
  equal(statuses, [
    { provider: "fixture", state: "ok", count: 3 },
    { provider: "gone", state: "empty" },
    { provider: "broken", state: "error", message: "timed out" },
  ]);
  equal(modelListsRefreshing(statuses), false);
  equal(
    modelListsRefreshing(modelListStatuses({
      ...descriptor,
      metadata: { model_lists: { fixture: { state: "loading" } } },
    })),
    true,
  );
  const [fetched] = modelChoices({
    ...descriptor,
    choices: [{
      label: "Fetched",
      value: "catalog/fetched",
      metadata: { dynamic: true },
    }],
  });
  equal(fetched.dynamic, true);
  equal(fetched.label, "Fetched");
});

Deno.test("model list refresh polls until loading clears", async () => {
  const f = fixture();
  await f.read();
  const refreshing = f.model.refreshModelLists();
  await Promise.resolve();
  const start = f.sent.at(-1)!;
  equal(start.method, "model_list_refresh");
  f.reply(start, {
    kind: "listed",
    settings: [{
      ...descriptor,
      metadata: { model_lists: { fixture: { state: "loading" } } },
    }],
  });
  await Promise.resolve();
  await Promise.resolve();
  const get = f.sent.at(-1)!;
  equal(get.method, "config_get");
  f.reply(get, { kind: "value", state: initial });
  await Promise.resolve();
  // The poll re-reads after its interval; wait for those sends to appear.
  const beforePoll = f.sent.length;
  for (let i = 0; i < 100 && f.sent.length <= beforePoll; i++) {
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  ok(f.sent.length > beforePoll, "expected a polling re-read");
  const fetched = {
    ...descriptor,
    choices: [
      ...descriptor.choices,
      { label: "Fetched", value: "catalog/fetched", metadata: { dynamic: true } },
    ],
    metadata: { model_lists: { fixture: { state: "ok", count: 1 } } },
  };
  f.reply(f.sent.at(-1)!, { kind: "value", state: initial });
  f.reply(f.sent.at(-2)!, { kind: "listed", settings: [fetched] });
  await refreshing;
  equal(f.model.snapshot().ready, true);
  // A successful refresh stays silent: no notification is raised.
  equal(f.alerts, []);
  equal(modelListStatuses(f.model.snapshot().descriptor), [
    { provider: "fixture", state: "ok", count: 1 },
  ]);
  ok(
    f.model.snapshot().descriptor?.choices.some((c) => c.value === "catalog/fetched"),
  );
});

Deno.test("model list refresh failures notify per provider without failing the read", async () => {
  const f = fixture();
  await f.read();
  const refreshing = f.model.refreshModelLists();
  await Promise.resolve();
  const start = f.sent.at(-1)!;
  equal(start.method, "model_list_refresh");
  f.reply(start, {
    kind: "listed",
    settings: [{
      ...descriptor,
      metadata: { model_lists: { fixture: { state: "loading" } } },
    }],
  });
  await Promise.resolve();
  await Promise.resolve();
  const get = f.sent.at(-1)!;
  equal(get.method, "config_get");
  f.reply(get, { kind: "value", state: initial });
  await Promise.resolve();
  const beforePoll = f.sent.length;
  for (let i = 0; i < 100 && f.sent.length <= beforePoll; i++) {
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  ok(f.sent.length > beforePoll, "expected a polling re-read");
  const failed = {
    ...descriptor,
    metadata: {
      model_lists: {
        fixture: {
          state: "error",
          message: "model list endpoint returned HTTP 403",
        },
      },
    },
  };
  f.reply(f.sent.at(-1)!, { kind: "value", state: initial });
  f.reply(f.sent.at(-2)!, { kind: "listed", settings: [failed] });
  await refreshing;
  equal(f.model.snapshot().ready, true);
  equal(f.model.snapshot().error, null);
  equal(f.alerts, [
    "Model list update failed for fixture: model list endpoint returned HTTP 403",
  ]);
});
