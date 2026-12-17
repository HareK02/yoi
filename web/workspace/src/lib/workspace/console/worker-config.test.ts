import { deepStrictEqual as equal, match, ok } from "node:assert/strict";
import {
  type ConfigDescriptor,
  type ConfigMethod,
  type ConfigResponse,
  type ConfigState,
  selectedModelRef,
  WorkerConfigClient,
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
  const model = new WorkerModelSettings(client, () => {});
  const reply = (method: ConfigMethod, result: ConfigResponse) =>
    client.receive({
      event: "config_result",
      data: { request_id: method.params.request_id, result },
    });
  async function read(state = initial, writable = true) {
    const refreshing = model.refresh();
    await Promise.resolve();
    reply(sent.at(-1)!, { kind: "value", state });
    reply(sent.at(-2)!, {
      kind: "listed",
      settings: [{ ...descriptor, writable }],
    });
    await refreshing;
  }
  async function reconcile(state: ConfigState) {
    await Promise.resolve();
    const method = sent.at(-1)!;
    equal(method.method, "config_get");
    reply(method, { kind: "value", state });
  }
  return { sent, client, model, reply, read, reconcile };
}

Deno.test("correlated list/get and a successful write gate run without optimistic effective state", async () => {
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
  equal(await f.model.beforeRun(), true);
  const setting = f.model.select("catalog/second");
  let continued = false;
  const run = f.model.beforeRun().then((ready) => {
    continued = ready;
  });
  await Promise.resolve();
  equal(continued, false);
  equal(f.model.snapshot().current?.effective, "catalog/first");
  const method = f.sent.at(-1)!;
  ok(method.method === "config_set");
  equal(method.params, {
    request_id: method.params.request_id,
    key: "core.model",
    value: "catalog/second",
    expected_state_sequence: 0,
  });
  f.reply(method, {
    kind: "value",
    state: { ...initial, state_sequence: 1, pending: "catalog/second" },
  });
  await f.reconcile({ ...initial, state_sequence: 1, pending: "catalog/second" });
  await setting;
  await run;
  equal(continued, true);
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
  equal(selectedModelRef(f.model.snapshot()), second.value);
  const setting = f.model.select(effective.ref);
  await Promise.resolve();
  equal(selectedModelRef(f.model.snapshot()), effective.ref);
  const method = f.sent.at(-1)!;
  ok(method.method === "config_set");
  equal(method.params.value, effective.ref);
  equal(method.params.expected_state_sequence, 7);
  const updated = { ...current, state_sequence: 8, pending: null };
  f.reply(method, { kind: "value", state: updated });
  await f.reconcile(updated);
  await setting;
  equal(selectedModelRef(f.model.snapshot()), effective.ref);
  equal(f.model.snapshot().current, updated);
});

Deno.test("same-ref reasoning changes survive stale reads and reconcile against the receipt sequence", async () => {
  const f = fixture();
  const effective = { ref: second.value, reasoning: "low" };
  const pending = { ref: second.value, reasoning: "high" };
  const current = { ...initial, state_sequence: 5, effective, pending };
  await f.read(current);
  equal(f.model.snapshot().current, current);
  const setting = f.model.select(second.value);
  await Promise.resolve();
  const method = f.sent.at(-1)!;
  ok(method.method === "config_set");
  equal(method.params.value, second.value);
  const accepted = { ...current, state_sequence: 6 };
  f.reply(method, { kind: "value", state: accepted });
  await f.reconcile(current);
  await setting;
  equal(await f.model.beforeRun(), false);
  match(f.model.snapshot().error!, /Stale/);
  const applied = { ...initial, state_sequence: 7, effective: pending };
  await f.read(applied);
  equal(await f.model.beforeRun(), true);
  equal(selectedModelRef(f.model.snapshot()), second.value);
  await f.read(accepted);
  equal(f.model.snapshot().current, applied);
  equal(await f.model.beforeRun(), false);
});

Deno.test("malformed model pairs do not replace a confirmed state", async () => {
  const f = fixture();
  await f.read();
  for (const invalid of [
    { ref: second.value },
    { ref: false, reasoning: null },
    { ref: second.value, reasoning: {} },
    { ref: second.value, reasoning: 1.5 },
  ]) {
    for (const field of ["effective", "pending"]) {
      await f.read({ ...initial, [field]: invalid, state_sequence: 1 });
      equal(await f.model.beforeRun(), false);
      equal(f.model.snapshot().current, initial);
      match(f.model.snapshot().error!, /Unsupported model state/);
    }
  }
});

Deno.test("rejected config writes cannot release a waiting run; refresh explicitly reconciles", async () => {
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
    const run = f.model.beforeRun();
    await Promise.resolve();
    f.reply(f.sent.at(-1)!, {
      kind: "rejected",
      code,
      message: "Not accepted",
    });
    await setting;
    equal(await run, false);
    equal(f.model.snapshot().current, initial);
    match(f.model.snapshot().error!, new RegExp(code));
    equal(await f.model.beforeRun(), false);
    await f.read();
    equal(await f.model.beforeRun(), true);
  }
});

Deno.test("lost config replies block runs and late/old-connection replies cannot overwrite refreshed state", async () => {
  const f = fixture(5);
  await f.read();
  const setting = f.model.select("catalog/second");
  await Promise.resolve();
  const lost = f.sent.at(-1)!;
  const run = f.model.beforeRun();
  await setting;
  equal(await run, false);
  match(f.model.snapshot().error!, /unknown/);
  f.reply(lost, {
    kind: "value",
    state: { ...initial, state_sequence: 1, pending: "catalog/second" },
  });
  equal(f.model.snapshot().current, initial);
  const reconnected = { ...initial, state_sequence: 2, effective: "catalog/second" };
  await f.read(reconnected);
  equal(f.model.snapshot().current, reconnected);
  equal(await f.model.beforeRun(), true);
  const next = f.model.select("catalog/first");
  await Promise.resolve();
  const old = f.sent.at(-1)!;
  const waiting = f.model.beforeRun();
  f.model.disconnect(true);
  const newRead = f.read(initial);
  f.reply(old, {
    kind: "value",
    state: { ...initial, state_sequence: 3, pending: "catalog/first" },
  });
  await next;
  equal(await waiting, false);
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
    equal(method.params.value, value);
    f.reply(method, {
      kind: "value",
      state: { ...initial, state_sequence: state_sequence + 1, pending },
    });
    await f.reconcile({ ...initial, state_sequence: state_sequence + 1, pending });
    await setting;
    equal(f.model.snapshot().current?.effective, "catalog/first");
    equal(f.model.snapshot().current?.pending, pending);
  }
});

Deno.test("read-only/catalog restrictions prevent local writes; owner failures and unsafe state sequences block runs", async () => {
  const f = fixture();
  await f.read(initial, false);
  const length = f.sent.length;
  await f.model.select("catalog/second");
  equal(f.sent.length, length);
  equal(await f.model.beforeRun(), true);
  await f.read();
  const afterRead = f.sent.length;
  await f.model.select("invented-model");
  equal(f.sent.length, afterRead);
  await f.read({ ...initial, failure: "Client preparation failed" });
  equal(await f.model.beforeRun(), false);
  equal(f.model.snapshot().current?.effective, "catalog/first");
  await f.read({ ...initial, failure: "" });
  equal(await f.model.beforeRun(), false);
  await f.read({ ...initial, state_sequence: Number.MAX_SAFE_INTEGER + 1 });
  equal(await f.model.beforeRun(), false);
  match(f.model.snapshot().error!, /state sequence/);
});

Deno.test("a committed change during a write triggers a fresh read before continuing", async () => {
  const f = fixture();
  await f.read();
  const setting = f.model.select("catalog/second");
  await Promise.resolve();
  const writing = f.sent.at(-1)!;
  void f.model.refresh();
  const run = f.model.beforeRun();
  f.reply(writing, {
    kind: "value",
    state: { ...initial, state_sequence: 1, pending: "catalog/second" },
  });
  await f.reconcile({ ...initial, state_sequence: 1, pending: "catalog/second" });
  await setting;
  // The event-triggered read follows the write and must settle before a run.
  await Promise.resolve();
  f.reply(f.sent.at(-1)!, {
    kind: "value",
    state: { ...initial, state_sequence: 2, effective: "catalog/second" },
  });
  f.reply(f.sent.at(-2)!, { kind: "listed", settings: [descriptor] });
  equal(await run, true);
  equal(f.model.snapshot().current?.effective, "catalog/second");
  equal(f.model.snapshot().current?.pending, null);
});

Deno.test("an old acceptance receipt cannot replace newer state or release a run before a fresh get", async () => {
  const f = fixture();
  await f.read({ ...initial, state_sequence: 4 });
  const setting = f.model.select("catalog/second");
  let ready: boolean | undefined;
  const run = f.model.beforeRun().then((value) => {
    ready = value;
  });
  await Promise.resolve();
  f.reply(f.sent.at(-1)!, {
    kind: "value",
    state: { ...initial, state_sequence: 1, pending: "catalog/second" },
  });
  await Promise.resolve();
  equal(f.model.snapshot().current?.state_sequence, 4);
  equal(ready, undefined);
  await f.reconcile({ ...initial, state_sequence: 5, effective: "catalog/second" });
  await setting;
  await run;
  equal(ready, true);
  equal(f.model.snapshot().current?.state_sequence, 5);
  equal(f.model.snapshot().current?.effective, "catalog/second");
});
