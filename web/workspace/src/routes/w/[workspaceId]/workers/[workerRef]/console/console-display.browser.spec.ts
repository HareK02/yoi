// @vitest-environment happy-dom

import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/svelte";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import type {
  Event as ProtocolEvent,
  FeatureInvocationDescriptor,
  Method,
  SessionConversationTurn,
  SessionSnapshot,
} from "#lib/generated/protocol.ts";
import type { Worker } from "#lib/workspace/sidebar/types.ts";
import { EditorView } from "@codemirror/view";
import * as attachmentsApi from "#lib/workspace/console/composer-attachments.ts";
import { undo } from "@codemirror/commands";
import * as alerts from "#lib/workspace/alerts/store.ts";
import * as consoleModel from "#lib/workspace/console/model.ts";
import ConsolePage from "./PageContent.svelte";
import { controlProblem, controlProblemResponse } from "#lib/workspace/failure/runtime-control.test-fixtures.ts";

// happy-dom does not implement Web Animations. Motion itself is covered in Chromium.
vi.mock("svelte/motion", () => ({ prefersReducedMotion: { current: true } }));

const multiplexer = vi.hoisted(() => {
  type Listener = {
    onFrame(frame: unknown): void;
    onStatus?(
      status: "connecting" | "open" | "closed",
      failure?: { kind: "protocol" | "transport"; message: string },
    ): void;
  };
  const listeners: Listener[] = [];
  return {
    listeners,
    close: vi.fn(),
    actionMethod: vi.fn<(method: Method) => void>(),
    readModelConfig: vi.fn<(method: Method) => void>(),
    subscribe: vi.fn((_selector: unknown, listener: Listener) => {
      listeners.push(listener);
      listener.onStatus?.("connecting");
      return {
        close: multiplexer.close,
        sendWorkerMethod(method: Method) {
          // モデル設定の自動読取りと操作を分ける。config_set は操作として検査する。
          if (method.method === "config_list" ||
            (method.method === "config_get" && method.params.key === "core.model")) {
            multiplexer.readModelConfig(method);
          } else {
            multiplexer.actionMethod(method);
          }
        },
      };
    }),
  };
});

vi.mock("#lib/workspace/multiplexer.ts", () => ({
  workspaceMultiplexer: () => ({ subscribe: multiplexer.subscribe }),
}));

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

function worker(workerId = "worker-a", runtimeId = "runtime-a"): Worker {
  return {
    worker_id: workerId,
    runtime_id: runtimeId,
    resource_key: `worker:${workerId}`,
    display_name: workerId,
    label: workerId,
    state: "idle",
    host_id: "host-a",
    profile: "default",
    tags: [],
    diagnostics: [],
    workspace: { visibility: "workspace", identity: "workspace-a" },
    implementation: { kind: "builtin", display_hint: "test" },
    workdir_attachments: [],
  } as unknown as Worker;
}

function pageData(workerId = "worker-a", runtimeId = "runtime-a") {
  return {
    workspaceId: "workspace-a",
    runtimeId,
    workerId,
    worker: worker(workerId, runtimeId),
    workerError: null,
  };
}

function emptySession(): SessionSnapshot {
  return {
    pending_submissions: {

      notification_count: 0,
      head_id: null,
      submissions: [],
    },
    entries: [],
  };
}

function sessionWithUserMessage(content: string): SessionSnapshot {
  return {
    ...emptySession(),
    entries: [{
      kind: "user_input",
      segments: [{ kind: "text", content }],
      entry_id: `entry-${content}`,
      timestamp: 1,
      provenance: "human_input",
      derived_from: [],
    }],
  };
}

function emptyHistoryPage() {
  return {
    subject: { kind: "runtime_worker", runtime_id: "runtime-a", worker_id: "worker-a" },
    availability: "page",
    page: {
      session_id: "session-a",
      lineage_id: "lineage-a",
      compact_ancestor_lineage_ids: [],
      turns: [],
      next_cursor: null,
      has_more: false,
    },
  };
}

function historyPage(
  indices: number[],
  cursor: string | null,
  lineageId = "lineage-a",
  parentLineage?: {
    lineage_id: string;
    adopted_through_turn?: SessionConversationTurn | null;
  },
) {
  return {
    subject: { kind: "runtime_worker", runtime_id: "runtime-a", worker_id: "worker-a" },
    availability: "page",
    page: {
      session_id: "session-a",
      lineage_id: lineageId,
      compact_ancestor_lineage_ids: [],
      parent_lineage: parentLineage,
      turns: indices.map((index) => ({
        turn_id: `user-${index}`,
        entries: [
          {
            entry_id: `user-${index}`,
            timestamp: index,
            provenance: "human_input",
            kind: "message",
            role: "user",
            content: [{ kind: "text", text: `question ${index}` }],
          },
          {
            entry_id: `assistant-${index}`,
            timestamp: index,
            provenance: "model_output",
            kind: "message",
            role: "assistant",
            content: [{ kind: "text", text: `done ${index}` }],
          },
        ],
      })),
      next_cursor: cursor,
      has_more: cursor !== null,
    },
  };
}

function snapshotEvent(session = emptySession()): ProtocolEvent {
  return {
    event: "snapshot",
    data: {
      session,
      greeting: {
        worker_name: "worker-a",
        cwd: "",
        provider: "test",
        model: "test",
        scope_summary: "test",
        tools: [],
        context_window: 0,
        context_tokens: 0,
      },
      state: { flow: { kind: "none" }, state_sequence: 0, last_command_id: 0, state: { kind: "idle" } },
      in_flight: { blocks: [], commands: [], compaction: null },
      internal_workers: [],
    },
  };
}

function subscribedFrame(session = emptySession()) {
  return {
    frame: "response",
    message: {
      result: "subscribed",
      payload: {
        snapshot: {
          topic: "worker_protocol",
          data: { events: [snapshotEvent(session)] },
        },
      },
    },
  };
}

function latestListener() {
  const listener = multiplexer.listeners.at(-1);
  if (!listener) throw new Error("missing Worker protocol listener");
  return listener;
}

function protocolEvent(event: ProtocolEvent) {
  latestListener().onFrame({ frame: "event", message: { event: "event", data: { payload: {
    event: "worker_protocol", data: { worker_id: "worker-a", event },
  } } } });
}

async function settleMicrotasks() {
  await Promise.resolve();
  await Promise.resolve();
}

const runDescriptor: FeatureInvocationDescriptor = {
  identity: "feature:test/run", name: "run", aliases: [], display_name: "Run", description: "Run",
  syntax: "parenthesized", arguments: [{ name: "path", position: 0, required: true,
    value_type: { kind: "worker_file" }, completion: { kind: "worker_file" } }],
};

async function liveComposer() {
  const fetchMock = vi.fn(async (input: RequestInfo | URL, _init?: RequestInit) => Response.json(String(input).includes("/session/history") ? emptyHistoryPage() : { availability: "live_protocol" }));
  vi.stubGlobal("fetch", fetchMock);
  const view = render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onFrame(subscribedFrame());
  await screen.findByText("No conversation to display");
  const cm = EditorView.findFromDOM(view.container.querySelector(".cm-editor") as HTMLElement)!;
  const form = view.container.querySelector(".console-composer") as HTMLFormElement;
  return { view, cm, form, fetchMock };
}

function completionRequest(): Extract<Method, { method: "list_completions" }> {
  const method = multiplexer.actionMethod.mock.calls.at(-1)![0] as Method;
  if (method.method !== "list_completions") throw new Error("Expected completion request");
  return method;
}
function completionReply(method: Extract<Method, { method: "list_completions" }>, value: string, invocation?: FeatureInvocationDescriptor) {
  protocolEvent({ event: "completions", data: { ...method.params, entries: [{ value, invocation, is_dir: false }] } });
}
async function selectRun(cm: EditorView) {
  cm.focus();
  cm.dispatch({ changes: { from: 0, to: cm.state.doc.length, insert: "/ru" }, selection: { anchor: 3 } });
  await waitFor(() => expect(completionRequest().params.prefix).toBe("ru"));
  completionReply(completionRequest(), "run", runDescriptor);
  await screen.findByRole("option");
  await fireEvent.keyDown(cm.contentDOM, { key: "Enter" });
  cm.dispatch({ changes: { from: cm.state.doc.length, insert: '"a b/資料")' }, selection: { anchor: '/run("a b/資料")'.length } });
  await waitFor(() => expect(cm.dom.querySelector(".composer-typed-chip")).not.toBeNull());
}

test("a completed live run displays its stats below the answer", async () => {
  const { view } = await liveComposer();
  protocolEvent({ event: "invoke_start", data: { kind: "user_send" } });
  protocolEvent({ event: "turn_start", data: { turn: 1 } });
  protocolEvent({ event: "text_done", data: { text: "The final answer" } });
  protocolEvent({ event: "usage", data: {
    input_tokens: 2500, cache_read_input_tokens: 1000, output_tokens: 200,
  } });
  protocolEvent({ event: "run_end", data: { result: "finished" } });
  protocolEvent({ event: "worker_state", data: {
    snapshot: { flow: { kind: "none" }, state_sequence: 0, last_command_id: 0, state: { kind: "idle" } },
  } });
  await waitFor(() => {
    const rows = view.container.querySelectorAll(".console-line");
    expect(rows[rows.length - 1]?.textContent).toContain("1 reqs ↑1.5k/↓200");
    expect(view.container.querySelector(".run-stats")).not.toBeNull();
  });
});

test("reopening Console restores completed run stats from paged history", async () => {
  const page = historyPage([1], null);
  const answer = page.page.turns[0].entries[1];
  const stats = {
    kind: "run_stats", entry_id: `run-stats:${answer.entry_id}`, timestamp: 6000,
    provenance: "legacy_unknown", derived_from: [answer.entry_id],
    elapsed_ms: 5000, requests: 2, upload_tokens: 1500, output_tokens: 200,
  };
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => {
    return Response.json(String(input).includes("/session/history")
      ? { ...page, page: { ...page.page, turns: [{ ...page.page.turns[0], entries: [...page.page.turns[0].entries, stats] }] } }
      : { availability: "live_protocol" });
  }));
  for (let visit = 1; visit <= 2; visit++) {
    const view = render(ConsolePage, { data: pageData() });
    await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledTimes(visit));
    latestListener().onFrame(subscribedFrame());
    await waitFor(() => {
      const rows = view.container.querySelectorAll(".console-line");
      expect(rows[rows.length - 1]?.textContent).toContain("5s ・2 reqs ↑1.5k/↓200");
      expect(view.container.querySelectorAll(".run-stats")).toHaveLength(1);
    });
    view.unmount();
  }
});

test("reopening Console keeps the Composer run clock and cumulative traffic", async () => {
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) =>
    Response.json(String(input).includes("/session/history")
      ? emptyHistoryPage() : { availability: "live_protocol" })
  ));
  const startedAt = Date.now() - 120_000;
  for (let visit = 1; visit <= 2; visit++) {
    const view = render(ConsolePage, { data: pageData() });
    await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledTimes(visit));
    const snapshot = snapshotEvent();
    if (snapshot.event !== "snapshot") throw new Error("expected snapshot");
    snapshot.data.state = { flow: { kind: "none" }, state_sequence: 0, last_command_id: 0, state: { kind: "busy", state: { kind: "run", state: "running" } } };
    snapshot.data.session.entries = [
      { kind: "invoke", trigger: "user_send", timestamp: startedAt, entry_id: "invoke", provenance: "legacy_unknown", derived_from: [] },
      { kind: "usage", timestamp: startedAt + 1000, entry_id: "usage", provenance: "legacy_unknown", derived_from: [], input_tokens: 25_000, cache_read_input_tokens: 20_000, output_tokens: 300 },
    ];
    const frame = subscribedFrame();
    frame.message.payload.snapshot.data.events = [snapshot];
    latestListener().onFrame(frame);
    await waitFor(() => {
      const status = view.container.querySelector(".worker-run-status");
      expect(status?.textContent).toContain("2m");
      expect(status?.textContent).toContain("1 req");
      expect(status?.textContent).toContain("Run ↑5.0k/↓300");
    });
    protocolEvent({ event: "usage", data: { timestamp_ms: Date.now(), input_tokens: 25_000, cache_read_input_tokens: 20_000, output_tokens: 100 } });
    await waitFor(() => {
      const status = view.container.querySelector(".worker-run-status");
      expect(status?.textContent).toContain("2 reqs");
      expect(status?.textContent).toContain("Run ↑10.0k/↓400");
    });
    view.unmount();
  }
});

test("Console teardown cancels pending observation frames before they can read history", async () => {
  const { view, fetchMock } = await liveComposer();
  const schedule = vi.spyOn(window, "requestAnimationFrame");
  const cancel = vi.spyOn(window, "cancelAnimationFrame");
  const warn = vi.spyOn(console, "warn");
  protocolEvent({ event: "user_message", data: { segments: [{ kind: "text", content: "pending at teardown" }] } });
  const handle = schedule.mock.results.at(-1)!.value as number;
  const requestsBeforeUnmount = fetchMock.mock.calls.length;
  await view.unmount();
  expect(cancel).toHaveBeenCalledWith(handle);
  // Let the real happy-dom frame queue run; do not mock away the lifecycle bug.
  await new Promise<void>((resolve) => window.requestAnimationFrame(() => resolve()));
  expect(fetchMock).toHaveBeenCalledTimes(requestsBeforeUnmount);
  expect(warn).not.toHaveBeenCalled();
});

test("Feature and argument completion correlate same-prefix ABA, context and other clients", async () => {
  const { cm } = await liveComposer();
  cm.focus();
  cm.dispatch({ changes: { from: 0, insert: "/ru" }, selection: { anchor: 3 } });
  await waitFor(() => expect(multiplexer.actionMethod).toHaveBeenCalled());
  const old = completionRequest();
  cm.dispatch({ changes: { from: 2, to: 3, insert: "x" } });
  await waitFor(() => expect(completionRequest().params.prefix).toBe("rx"));
  cm.dispatch({ changes: { from: 2, to: 3, insert: "u" } });
  await waitFor(() => expect(completionRequest().params.prefix).toBe("ru"));
  const current = completionRequest();
  expect(current.params.request_id).not.toBe(old.params.request_id);
  completionReply(old, "old", runDescriptor);
  completionReply({ ...current, params: { ...current.params, request_id: "another-client" } }, "foreign", runDescriptor);
  completionReply({ ...current, params: { ...current.params, request_id: undefined } }, "legacy", runDescriptor);
  await settleMicrotasks();
  expect(screen.queryByRole("option")).toBeNull();
  completionReply(current, "run", runDescriptor);
  await screen.findByRole("option");
  await fireEvent.keyDown(cm.contentDOM, { key: "Enter" });
  cm.dispatch({ changes: { from: cm.state.doc.length, insert: '"a' }, selection: { anchor: 7 } });
  await waitFor(() => expect(completionRequest().params.context?.argument).toBe("path"));
  const argOld = completionRequest();
  cm.dispatch({ changes: { from: 6, to: 7, insert: "b" } });
  await waitFor(() => expect(completionRequest().params.prefix).toBe("b"));
  cm.dispatch({ changes: { from: 6, to: 7, insert: "a" } });
  await waitFor(() => expect(completionRequest().params.prefix).toBe("a"));
  const argCurrent = completionRequest();
  completionReply(argOld, "stale-path");
  completionReply({ ...argCurrent, params: { ...argCurrent.params, context: { invocation: "other-feature", argument: "path" } } }, "wrong-context");
  await settleMicrotasks();
  expect(screen.queryByRole("option")).toBeNull();
  completionReply(argCurrent, "a b/資料");
  expect((await screen.findByRole("option")).textContent).toContain("a b/資料");
});

test.each(["running", "paused"] as const)("Composer edits remain available while Worker is %s", async (state) => {
  const { cm, view } = await liveComposer();
  protocolEvent({ event: "worker_state", data: { snapshot: { flow: { kind: "none" }, state_sequence: 0, last_command_id: 0, state: { kind: "busy", state: { kind: "run", state } } } } });
  await settleMicrotasks();
  cm.focus();
  await fireEvent.paste(cm.contentDOM, { clipboardData: { getData: () => "next input" } });
  expect(cm.state.doc.toString()).toBe("next input");
  expect(cm.state.readOnly).toBe(false);
  expect(cm.contentDOM.getAttribute("contenteditable")).toBe("true");
  expect(undo(cm)).toBe(true);
  expect(cm.state.doc.toString()).toBe("");
  expect(cm.hasFocus).toBe(true);
  expect(view.container.querySelector(".composer-input.disabled")).toBeNull();
});

test.each([
  { platform: "Linux x86_64", modifier: { ctrlKey: true }, label: "Ctrl+Enter" },
  { platform: "MacIntel", modifier: { metaKey: true }, label: "Cmd+Enter" },
])("$label notifies a running Worker; Cancel uses its fenced HTTP operation", async ({ platform, modifier }) => {
  vi.spyOn(navigator, "platform", "get").mockReturnValue(platform);
  const { cm, view, fetchMock } = await liveComposer();
  fetchMock.mockImplementation(async (input, init) => String(input).endsWith("/cancel")
    ? Response.json({ request_id: JSON.parse(String(init?.body)).request_id, replayed: false, outcome: { state: "already_stopped" } })
    : Response.json({ restore_observation_token: "current-cancel-fence" }));
  protocolEvent({ event: "worker_state", data: { snapshot: { flow: { kind: "none" }, state_sequence: 0, last_command_id: 0, state: { kind: "busy", state: { kind: "run", state: "running" } } } } });
  const stop = await view.findByRole("button", { name: "Cancel current turn" });
  cm.focus();
  multiplexer.actionMethod.mockClear();
  await fireEvent.keyDown(cm.contentDOM, { key: "Enter", ...modifier });
  expect(multiplexer.actionMethod).not.toHaveBeenCalled();
  cm.dispatch({ changes: { from: 0, insert: "next input" } });
  await fireEvent.keyDown(cm.contentDOM, { key: "Enter", ...modifier });
  expect(multiplexer.actionMethod).toHaveBeenCalledOnce();
  const notification = multiplexer.actionMethod.mock.calls[0][0] as Extract<Method, { method: "notify" }>;
  expect(notification).toEqual({
    method: "notify", params: { notification_request_id: expect.any(String), message: "next input" },
  });
  expect(cm.state.doc.toString()).toBe("next input");
  protocolEvent({ event: "notification_accepted", data: { notification_request_id: notification.params.notification_request_id } });
  await waitFor(() => expect(cm.state.doc.toString()).toBe(""));

  cm.dispatch({ changes: { from: 0, insert: "keep this draft" } });
  await fireEvent.click(stop);
  await view.findByText(/Worker was already stopped at this request/);
  expect(multiplexer.actionMethod).toHaveBeenCalledOnce();
  const sent = fetchMock.mock.calls.find(([input]) => String(input).endsWith("/cancel"));
  expect(sent?.[1]?.method).toBe("POST");
  expect(JSON.parse(String(sent?.[1]?.body))).toMatchObject({
    request_id: expect.any(String), expected_observation_token: "current-cancel-fence", reason: null,
  });
  expect(cm.state.doc.toString()).toBe("keep this draft");
});

test("typed stale Cancel refusal keeps the exact lookup and requires an explicit fresh fence", async () => {
  const { view, fetchMock } = await liveComposer();
  let fences = 0;
  const mutations: string[] = [];
  const lookups: string[] = [];
  fetchMock.mockImplementation(async (input, init) => {
    const path = String(input);
    if (path.endsWith("/cancel/outcome")) {
      lookups.push(String(init?.body));
      return Response.json({ request_id: JSON.parse(String(init?.body)).request_id, replayed: false, outcome: { state: "not_found" } });
    }
    if (path.endsWith("/cancel")) {
      mutations.push(String(init?.body));
      return mutations.length === 1
        ? controlProblemResponse(controlProblem("cancel_observation_stale"))
        : Response.json({ request_id: JSON.parse(String(init?.body)).request_id, replayed: false, outcome: { state: "already_stopped" } });
    }
    return Response.json({ restore_observation_token: `fence-${++fences}` });
  });
  protocolEvent({ event: "worker_state", data: { snapshot: { flow: { kind: "none" }, state_sequence: 0, last_command_id: 0, state: { kind: "busy", state: { kind: "run", state: "running" } } } } });
  await fireEvent.click(await view.findByRole("button", { name: "Cancel current turn" }));
  await view.findByText(/Cancel was refused before admission/);
  expect(mutations).toHaveLength(1);
  await fireEvent.click(view.getByRole("button", { name: "Check cancellation outcome" }));
  await view.findByText(/Original request was refused before admission/);
  expect(lookups).toEqual([mutations[0]]);
  expect(mutations).toHaveLength(1);
  await fireEvent.click(view.getByRole("button", { name: "Allow a new cancellation" }));
  expect(mutations).toHaveLength(1);
  expect(view.getByText("Previous cancellation requests")).not.toBeNull();
  await fireEvent.click(await view.findByRole("button", { name: "Cancel current turn" }));
  await view.findByText(/Worker was already stopped at this request/);
  expect(fences).toBe(2);
  expect(mutations).toHaveLength(2);
  const [original, fresh] = mutations.map((body) => JSON.parse(body));
  expect(original.expected_observation_token).toBe("fence-1");
  expect(fresh.expected_observation_token).toBe("fence-2");
  expect(fresh.request_id).not.toBe(original.request_id);
  expect(view.getAllByText(original.request_id).length).toBeGreaterThan(0);
  expect(multiplexer.actionMethod).not.toHaveBeenCalledWith(expect.objectContaining({ method: "cancel" }));
});

test.each([
  { platform: "Linux x86_64", modifier: { ctrlKey: true }, label: "Ctrl+Enter" },
  { platform: "MacIntel", modifier: { metaKey: true }, label: "Cmd+Enter" },
])("$label still submits a draft while Worker is idle", async ({ platform, modifier }) => {
  vi.spyOn(navigator, "platform", "get").mockReturnValue(platform);
  const { cm } = await liveComposer();
  cm.focus();
  cm.dispatch({ changes: { from: 0, insert: "next input" } });
  multiplexer.actionMethod.mockClear();
  await fireEvent.keyDown(cm.contentDOM, { key: "Enter", ...modifier });
  expect(multiplexer.actionMethod).toHaveBeenCalledOnce();
  expect(multiplexer.actionMethod.mock.calls[0][0]).toMatchObject({
    method: "submit", params: { input: [{ kind: "text", content: "next input" }] },
  });
});

test.each([
  { platform: "Linux x86_64", modifier: { ctrlKey: true }, state: "running" },
  { platform: "Linux x86_64", modifier: { ctrlKey: true }, state: "paused" },
  { platform: "MacIntel", modifier: { metaKey: true }, state: "running" },
  { platform: "MacIntel", modifier: { metaKey: true }, state: "paused" },
] as const)("Shift submit queues the next input on $platform while $state", async ({ platform, modifier, state }) => {
  vi.spyOn(navigator, "platform", "get").mockReturnValue(platform);
  const { cm } = await liveComposer();
  protocolEvent({ event: "worker_state", data: { snapshot: { flow: { kind: "none" }, state_sequence: 0, last_command_id: 0, state: { kind: "busy", state: { kind: "run", state } } } } });
  await screen.findByRole("button", { name: "Queue Submit" });
  cm.focus();
  cm.dispatch({ changes: { from: 0, insert: "next turn" } });
  multiplexer.actionMethod.mockClear();
  await fireEvent.keyDown(cm.contentDOM, { key: "Enter", shiftKey: true, ...modifier });
  expect(multiplexer.actionMethod).toHaveBeenCalledOnce();
  const queued = multiplexer.actionMethod.mock.calls[0][0] as Extract<Method, { method: "submit" }>;
  expect(queued).toEqual({ method: "submit", params: {
    submission_request_id: expect.any(String), input: [{ kind: "text", content: "next turn" }],
  } });
  expect(cm.state.doc.toString()).toBe("next turn");
  protocolEvent({ event: "submission_accepted", data: { submission_request_id: queued.params.submission_request_id, submission_id: "queued-input", disposition: "queued", outcome: { stage: "accepted" } } });
  await waitFor(() => expect(cm.state.doc.toString()).toBe(""));
  expect(multiplexer.actionMethod).toHaveBeenCalledOnce();
  if (state === "paused") {
    expect(screen.queryByRole("button", { name: "Cancel current turn" })).toBeNull();
    expect(screen.getByRole("button", { name: "Send message" })).not.toBeNull();
  }
});

test.each([
  { platform: "Linux x86_64", modifier: { ctrlKey: true }, button: false },
  { platform: "MacIntel", modifier: { metaKey: true }, button: false },
  { platform: "Linux x86_64", modifier: { ctrlKey: true }, button: true },
])("paused send uses Notify on $platform (button=$button), not Resume or Submit", async ({ platform, modifier, button }) => {
  vi.spyOn(navigator, "platform", "get").mockReturnValue(platform);
  const { cm, view } = await liveComposer();
  protocolEvent({ event: "worker_state", data: { snapshot: { flow: { kind: "none" }, state_sequence: 0, last_command_id: 0, state: { kind: "busy", state: { kind: "run", state: "paused" } } } } });
  await view.findByRole("button", { name: "Queue Submit" });
  cm.focus();
  cm.dispatch({ changes: { from: 0, insert: "continue with this context" } });
  const send = view.getByRole("button", { name: "Send message" }) as HTMLButtonElement;
  await waitFor(() => expect(send.disabled).toBe(false));
  multiplexer.actionMethod.mockClear();
  if (button) await fireEvent.click(send);
  else await fireEvent.keyDown(cm.contentDOM, { key: "Enter", ...modifier });
  expect(multiplexer.actionMethod).toHaveBeenCalledOnce();
  const notification = multiplexer.actionMethod.mock.calls[0][0] as Extract<Method, { method: "notify" }>;
  expect(notification).toEqual({ method: "notify", params: {
    notification_request_id: expect.any(String), message: "continue with this context",
  } });
  expect(cm.state.doc.toString()).toBe("continue with this context");
  protocolEvent({ event: "notification_accepted", data: { notification_request_id: notification.params.notification_request_id } });
  await waitFor(() => expect(cm.state.doc.toString()).toBe(""));
  // Only the Worker, not the UI, determines when the turn has started.
  expect(view.queryByRole("button", { name: "Cancel current turn" })).toBeNull();
  protocolEvent({ event: "worker_state", data: { snapshot: { flow: { kind: "none" }, state_sequence: 0, last_command_id: 0, state: { kind: "busy", state: { kind: "run", state: "running" } } } } });
  await view.findByRole("button", { name: "Cancel current turn" });
});

test("Shift submit respects Queue availability instead of falling back to immediate Submit", async () => {
  vi.spyOn(navigator, "platform", "get").mockReturnValue("Linux x86_64");
  const { cm } = await liveComposer();
  cm.focus();
  cm.dispatch({ changes: { from: 0, insert: "keep until busy" } });
  multiplexer.actionMethod.mockClear();
  await fireEvent.keyDown(cm.contentDOM, { key: "Enter", ctrlKey: true, shiftKey: true });
  expect(multiplexer.actionMethod).not.toHaveBeenCalled();
  expect(cm.state.doc.toString()).toBe("keep until busy");
});

test("running submit shortcut preserves structured drafts instead of sending them as Notify", async () => {
  vi.spyOn(navigator, "platform", "get").mockReturnValue("Linux x86_64");
  const alert = vi.spyOn(alerts, "pushWorkspaceAlert");
  const { cm, view } = await liveComposer();
  await selectRun(cm);
  const draft = cm.state.doc.toString();
  protocolEvent({ event: "worker_state", data: { snapshot: { flow: { kind: "none" }, state_sequence: 0, last_command_id: 0, state: { kind: "busy", state: { kind: "run", state: "running" } } } } });
  await view.findByRole("button", { name: "Cancel current turn" });
  multiplexer.actionMethod.mockClear();
  await fireEvent.keyDown(cm.contentDOM, { key: "Enter", ctrlKey: true });
  expect(multiplexer.actionMethod).not.toHaveBeenCalled();
  expect(cm.state.doc.toString()).toBe(draft);
  expect(alert).toHaveBeenCalledWith("error", expect.stringContaining("Notify accepts text only"), expect.any(Object));
});

test("stopped Worker with retained conversation allows drafting but not sending", async () => {
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => Response.json(
    String(input).includes("/session/history") ? emptyHistoryPage() : { availability: "retained_snapshot", snapshot: emptySession() },
  )));
  const data = pageData();
  data.worker.state = "stopped";
  const view = render(ConsolePage, { data });
  await screen.findByText("Read-only retained conversation");
  const cm = EditorView.findFromDOM(view.container.querySelector(".cm-editor") as HTMLElement)!;
  cm.focus();
  await fireEvent.paste(cm.contentDOM, { clipboardData: { getData: () => "draft for later" } });
  expect(cm.state.doc.toString()).toBe("draft for later");
  expect(cm.state.readOnly).toBe(false);
  expect(cm.contentDOM.getAttribute("contenteditable")).toBe("true");
  await fireEvent.submit(view.container.querySelector(".console-composer")!);
  expect(multiplexer.actionMethod).not.toHaveBeenCalled();
  expect(cm.state.doc.toString()).toBe("draft for later");
});

test("Submit rejection keeps exact typed draft, request/invocation IDs, and only acceptance clears", async () => {
  const alert = vi.spyOn(alerts, "pushWorkspaceAlert");
  const { cm, form } = await liveComposer();
  await selectRun(cm);
  await fireEvent.submit(form);
  const first = multiplexer.actionMethod.mock.calls.at(-1)![0] as Extract<Method, { method: "submit" }>;
  expect(first.method).toBe("submit");
  expect(first.params.input[0]).toMatchObject({ kind: "feature_invoke", invocation: { identity: runDescriptor.identity, arguments: [{ name: "path", value: { kind: "string", value: "a b/資料" } }] } });
  const doc = cm.state.doc.toString();
  expect(cm.state.readOnly).toBe(false);
  await fireEvent.keyDown(cm.contentDOM, { key: "Backspace" });
  expect(cm.state.doc.toString()).not.toBe(doc);
  expect(undo(cm)).toBe(true);
  expect(cm.state.doc.toString()).toBe(doc);
  await fireEvent.submit(form);
  expect(multiplexer.actionMethod.mock.calls.filter(([method]) => method.method === "submit")).toHaveLength(1);
  protocolEvent({ event: "submission_rejected", data: { submission_request_id: "other-client", message: "foreign" } });
  await settleMicrotasks();
  expect(cm.state.readOnly).toBe(false);
  protocolEvent({ event: "submission_rejected", data: { submission_request_id: first.params.submission_request_id, message: "Feature validation failed" } });
  await waitFor(() => expect(cm.state.readOnly).toBe(false));
  expect(alert).toHaveBeenCalledWith("error", "Feature validation failed", expect.any(Object));
  expect(cm.state.doc.toString()).toBe(doc);
  await fireEvent.submit(form);
  expect(multiplexer.actionMethod).toHaveBeenLastCalledWith(first);
  protocolEvent({ event: "submission_accepted", data: { submission_request_id: first.params.submission_request_id, submission_id: "s", disposition: "started", outcome: { stage: "accepted" } } });
  await waitFor(() => expect(cm.state.doc.toString()).toBe(""));
  expect(undo(cm)).toBe(false);
});

test("failed upload retry preserves middle insertion, Undo, unknown admission and accepted ownership", async () => {
  const uploads: attachmentsApi.AttachmentUploadCallbacks[] = [];
  vi.spyOn(attachmentsApi, "uploadAttachment").mockImplementation((_path, _file, _id, callbacks) => {
    uploads.push(callbacks);
    return { abort: vi.fn() };
  });
  const { cm, form, view, fetchMock } = await liveComposer();
  cm.dispatch({ changes: { from: 0, insert: "before  after" }, selection: { anchor: 7 } });
  await fireEvent.change(view.container.querySelector('input[type="file"]')!, { target: { files: [new File(["data"], "report.md", { type: "text/markdown" })] } });
  uploads[0].failed("upload failed");
  await fireEvent.click(await screen.findByRole("button", { name: "Retry" }));
  const reference = { artifact_id: "staged-artifact", file_name: "report.md", media_type: "text/markdown", created_at_ms: 1, availability: "available" as const, byte_len: 4, sha256: "abcd" };
  uploads[1].complete(reference);
  await waitFor(() => expect(view.container.textContent).toContain("Attached report.md"));
  cm.dispatch({ selection: { anchor: 10 } });
  await fireEvent.keyDown(cm.contentDOM, { key: "Backspace" });
  expect(view.container.textContent).not.toContain("Attached report.md");
  undo(cm);
  await waitFor(() => expect(view.container.textContent).toContain("Attached report.md"));
  await fireEvent.submit(form);
  const first = multiplexer.actionMethod.mock.calls.at(-1)![0] as Extract<Method, { method: "submit" }>;
  expect(first.params.input).toEqual([{ kind: "text", content: "before " }, { kind: "uploaded_file", file: reference }, { kind: "text", content: " after" }]);
  latestListener().onStatus?.("closed", { kind: "transport", message: "ack lost" });
  expect(fetchMock.mock.calls.some(([_path, init]) => init?.method === "DELETE")).toBe(false);
  latestListener().onStatus?.("connecting");
  latestListener().onFrame(subscribedFrame());
  await fireEvent.click(await screen.findByRole("button", { name: "Retry admission" }));
  expect(multiplexer.actionMethod).toHaveBeenLastCalledWith(first);
  protocolEvent({ event: "submission_accepted", data: { submission_request_id: first.params.submission_request_id, submission_id: "accepted", disposition: "queued", outcome: { stage: "accepted" } } });
  await waitFor(() => expect(cm.state.doc.toString()).toBe(""));
  view.unmount();
  expect(fetchMock.mock.calls.some(([_path, init]) => init?.method === "DELETE")).toBe(false);
});

test("late acceptance after rejection does not clear newer draft edits", async () => {
  const { cm, form } = await liveComposer();
  cm.dispatch({ changes: { from: 0, insert: "original" }, selection: { anchor: 8 } });
  await fireEvent.submit(form);
  const first = multiplexer.actionMethod.mock.calls.at(-1)![0] as Extract<Method, { method: "submit" }>;
  protocolEvent({ event: "submission_rejected", data: { submission_request_id: first.params.submission_request_id, message: "try later" } });
  await waitFor(() => expect(cm.state.readOnly).toBe(false));
  cm.dispatch({ changes: { from: 0, to: cm.state.doc.length, insert: "newer draft" }, selection: { anchor: 11 } });
  protocolEvent({ event: "submission_accepted", data: { submission_request_id: first.params.submission_request_id, submission_id: "old", disposition: "queued", outcome: { stage: "accepted" } } });
  await settleMicrotasks();
  expect(cm.state.doc.toString()).toBe("newer draft");
});

test("unmounting unknown upload admission does not delete possibly accepted artifacts", async () => {
  let complete!: attachmentsApi.AttachmentUploadCallbacks["complete"];
  vi.spyOn(attachmentsApi, "uploadAttachment").mockImplementation((_path, _file, _id, callbacks) => {
    complete = callbacks.complete;
    return { abort: vi.fn() };
  });
  const { view, form, fetchMock } = await liveComposer();
  await fireEvent.change(view.container.querySelector('input[type="file"]')!, { target: { files: [new File(["data"], "unknown.md", { type: "text/markdown" })] } });
  complete({ artifact_id: "unknown-artifact", file_name: "unknown.md", media_type: "text/markdown", created_at_ms: 1, availability: "available", byte_len: 4, sha256: "abcd" });
  await waitFor(() => expect(view.container.textContent).toContain("Attached unknown.md"));
  await fireEvent.submit(form);
  latestListener().onStatus?.("closed", { kind: "transport", message: "ack lost" });
  view.unmount();
  await settleMicrotasks();
  expect(fetchMock.mock.calls.some(([_path, init]) => init?.method === "DELETE")).toBe(false);
});

test("cached unsent typed draft survives target round-trip and remains sendable", async () => {
  const alert = vi.spyOn(alerts, "pushWorkspaceAlert");
  const { cm, form, view } = await liveComposer();
  await selectRun(cm);
  await view.rerender({ data: pageData("worker-b", "runtime-b") });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledTimes(2));
  latestListener().onFrame(subscribedFrame());
  await waitFor(() => expect(cm.state.doc.toString()).toBe(""));
  await view.rerender({ data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledTimes(3));
  latestListener().onFrame(subscribedFrame());
  await waitFor(() => expect(cm.dom.querySelector(".composer-typed-chip")).not.toBeNull());
  await fireEvent.submit(form);
  expect(alert).not.toHaveBeenCalledWith("error", expect.any(String), expect.any(Object));
  expect(multiplexer.actionMethod).toHaveBeenLastCalledWith({ method: "submit", params: { submission_request_id: expect.any(String), input: [expect.objectContaining({ kind: "feature_invoke" })] } });
});

test("unknown Submit keeps its original retry while edits survive disconnect and target ABA", async () => {
  const { cm, form, view } = await liveComposer();
  await selectRun(cm);
  await fireEvent.submit(form);
  const first = multiplexer.actionMethod.mock.calls.at(-1)![0] as Extract<Method, { method: "submit" }>;
  latestListener().onStatus?.("closed", { kind: "transport", message: "ack lost" });
  await settleMicrotasks();
  expect(cm.state.readOnly).toBe(false);
  await fireEvent.keyDown(cm.contentDOM, { key: "Backspace" });
  cm.dispatch({ changes: { from: 0, to: cm.state.doc.length, insert: "new draft while disconnected" }, selection: { anchor: 28 } });
  await fireEvent.submit(form);
  expect(multiplexer.actionMethod.mock.calls.filter(([method]) => method.method === "submit")).toHaveLength(1);
  await view.rerender({ data: pageData("worker-b", "runtime-b") });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledTimes(2));
  latestListener().onFrame(subscribedFrame());
  await waitFor(() => expect(cm.state.doc.toString()).toBe(""));
  await view.rerender({ data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledTimes(3));
  latestListener().onFrame(subscribedFrame());
  await waitFor(() => expect(cm.state.doc.toString()).toBe("new draft while disconnected"));
  expect(cm.state.readOnly).toBe(false);
  await fireEvent.submit(form);
  expect(multiplexer.actionMethod.mock.calls.filter(([method]) => method.method === "submit")).toHaveLength(1);
  await fireEvent.click(screen.getByRole("button", { name: "Retry admission" }));
  expect(multiplexer.actionMethod).toHaveBeenLastCalledWith(first);
  protocolEvent({ event: "submission_accepted", data: { submission_request_id: first.params.submission_request_id, submission_id: "accepted", disposition: "queued", outcome: { stage: "accepted" } } });
  await settleMicrotasks();
  expect(cm.state.doc.toString()).toBe("new draft while disconnected");
  view.unmount();
});

test("cancelled attachment ignores late completion and deletes only abandoned staging", async () => {
  let callbacks!: attachmentsApi.AttachmentUploadCallbacks;
  const abort = vi.fn();
  vi.spyOn(attachmentsApi, "uploadAttachment").mockImplementation((_path, _file, _id, value) => {
    callbacks = value;
    return { abort };
  });
  const { cm, view, fetchMock } = await liveComposer();
  cm.dispatch({ changes: { from: 0, insert: "keep this" }, selection: { anchor: 4 } });
  await fireEvent.change(view.container.querySelector('input[type="file"]')!, { target: { files: [new File(["data"], "late.md", { type: "text/markdown" })] } });
  await fireEvent.click(screen.getByRole("button", { name: "Remove late.md" }));
  expect(abort).toHaveBeenCalledOnce();
  callbacks.complete({ artifact_id: "late-artifact", file_name: "late.md", media_type: "text/markdown", created_at_ms: 1, availability: "available", byte_len: 4, sha256: "abcd" });
  await settleMicrotasks();
  expect(view.container.textContent).not.toContain("Attached late.md");
  expect(cm.state.doc.toString()).toBe("keep this");
  expect(fetchMock).toHaveBeenCalledWith(expect.stringContaining("/attachments/late-artifact"), { method: "DELETE" });
  undo(cm);
  expect(cm.dom.textContent).not.toContain("Uploading late.md");
});

test.each(["notification_rejected", "notification_accepted"] as const)("Notify keeps text until authoritative %s", async (outcome) => {
  const { cm } = await liveComposer();
  protocolEvent({ event: "worker_state", data: { snapshot: { flow: { kind: "none" }, state_sequence: 0, last_command_id: 0, state: { kind: "busy", state: { kind: "run", state: "running" } } } } });
  cm.dispatch({ changes: { from: 0, insert: "通知" }, selection: { anchor: 2 } });
  await fireEvent.click(await screen.findByRole("button", { name: "Notify Worker" }));
  const first = multiplexer.actionMethod.mock.calls.at(-1)![0] as Extract<Method, { method: "notify" }>;
  expect(cm.state.doc.toString()).toBe("通知");
  protocolEvent(outcome === "notification_accepted"
    ? { event: outcome, data: { notification_request_id: first.params.notification_request_id } }
    : { event: outcome, data: { notification_request_id: first.params.notification_request_id, message: "not running" } });
  await waitFor(() => expect(cm.state.readOnly).toBe(false));
  expect(cm.state.doc.toString()).toBe(outcome === "notification_accepted" ? "" : "通知");
  if (outcome === "notification_rejected") {
    await fireEvent.click(screen.getByRole("button", { name: "Notify Worker" }));
    expect(multiplexer.actionMethod).toHaveBeenLastCalledWith(first);
  }
});

beforeEach(() => {
  multiplexer.listeners.length = 0;
  multiplexer.close.mockClear();
  multiplexer.actionMethod.mockReset();
  multiplexer.readModelConfig.mockClear();
  multiplexer.subscribe.mockClear();
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

function subworkerFrame() {
  const child = { session_id: "child-session", name: "reviewer", kind: "sub_worker" as const };
  const snapshot = snapshotEvent(sessionWithUserMessage("parent question")) as Extract<ProtocolEvent, { event: "snapshot" }>;
  snapshot.data.internal_workers = [{
    worker: child, session: null, status: "idle",
    in_flight: { blocks: [] }, internal_workers: [],
  }];
  const frame = subscribedFrame();
  frame.message.payload.snapshot.data.events = [snapshot];
  return frame;
}

function selectedConversationFrame(session: SessionSnapshot, sessionId: string) {
  const frame = subscribedFrame(session);
  const root = frame.message.payload.snapshot.data.events[0] as Extract<ProtocolEvent, { event: "snapshot" }>;
  frame.message.payload.snapshot.data.events[0] = { event: "internal_worker_snapshot", data: { snapshot: {
    worker: { session_id: sessionId, name: "reviewer", kind: "sub_worker" },
    session, status: "stopped", greeting: null, state: null, in_flight: { blocks: [] },
  } } };
  return frame;
}

function subworkerConversationFrame() {
  const session = sessionWithUserMessage("child question");
  const reply = {
    kind: "message" as const, entry_id: "child-reply", timestamp: 2,
    provenance: "model_output" as const, role: "assistant" as const,
    content: [{ kind: "text" as const, text: "child answer" }],
  };
  session.entries.push(reply, { ...reply, entry_id: "child-reply-2" });
  const frame = selectedConversationFrame(session, "child-session");
  frame.message.payload.snapshot.data.events.push(...[reply, reply].map((entry): ProtocolEvent => ({
    event: "session_entry_committed", data: { entry },
  })));
  return frame;
}

function mockLiveSessionFetch() {
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => Response.json(
    String(input).includes("/session/history") ? emptyHistoryPage() : { availability: "live_protocol" },
  )));
}

test("restore diagnostics render only in their accessible parent without Session tabs or controls", async () => {
  mockLiveSessionFetch();
  render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onFrame(subscribedFrame());
  const snapshot = snapshotEvent(sessionWithUserMessage("parent question")) as Extract<ProtocolEvent, { event: "snapshot" }>;
  snapshot.data.sub_worker_restore_diagnostics = [{
    child_id: "unreadable-child-registry-id", name: "unavailable-child", error: "metadata corrupt",
  }];
  snapshot.data.internal_workers = [{
    worker: { session_id: "readable-child-session", name: "healthy", kind: "sub_worker" },
    session: emptySession(), status: "idle",
    sub_worker_restore_diagnostics: [{
      child_id: "unreadable-grandchild-id", name: "unavailable-grandchild", error: "manifest missing",
    }],
  }];
  protocolEvent(snapshot);
  expect(await screen.findByText(/unavailable-child \(unreadable-child-registry-id\)/)).toBeTruthy();
  expect(screen.getByText(/Not runnable; Session history and controls unavailable/)).toBeTruthy();
  expect(screen.queryByText(/unreadable-grandchild-id/)).toBeNull();
  expect(screen.queryByRole("button", { name: "unavailable-child" })).toBeNull();
  const selector = await screen.findByRole("group", { name: "Worker transcript view" });
  await fireEvent.click(within(selector).getByRole("button", { name: "healthy" }));
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledTimes(2));
  const childFrame = selectedConversationFrame(emptySession(), "readable-child-session");
  const childSnapshot = childFrame.message.payload.snapshot.data.events[0] as Extract<ProtocolEvent, { event: "internal_worker_snapshot" }>;
  childSnapshot.data.snapshot.sub_worker_restore_diagnostics = snapshot.data.internal_workers[0].sub_worker_restore_diagnostics;
  latestListener().onFrame(childFrame);
  expect(await screen.findByText(/unavailable-grandchild \(unreadable-grandchild-id\)/)).toBeTruthy();
  expect(screen.queryByText(/unreadable-child-registry-id/)).toBeNull();
  expect(screen.queryByRole("button", { name: "unavailable-grandchild" })).toBeNull();
  expect(multiplexer.actionMethod).not.toHaveBeenCalled();

  snapshot.data.sub_worker_restore_diagnostics = [];
  snapshot.data.internal_workers[0].sub_worker_restore_diagnostics = [];
  const refreshed = subscribedFrame();
  refreshed.message.payload.snapshot.data.events = [snapshot];
  multiplexer.listeners[0].onFrame(refreshed);
  await waitFor(() => expect(screen.queryByText(/unreadable-grandchild-id/)).toBeNull());
  await fireEvent.click(within(selector).getByRole("button", { name: "main" }));
  expect(screen.queryByText(/unreadable-child-registry-id/)).toBeNull();
});

test("switching to a SubWorker after snapshot/commit overlap renders each entry once in both modes", async () => {
  mockLiveSessionFetch();
  vi.spyOn(HTMLElement.prototype, "scrollHeight", "get").mockReturnValue(2000);
  vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(300);
  const view = render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onFrame(subworkerFrame());
  await screen.findByText("parent question");
  const mainScroll = view.container.querySelector(".console-scroll") as HTMLElement;
  mainScroll.scrollTop = 250;
  await fireEvent.scroll(mainScroll);
  const selector = await screen.findByRole("group", { name: "Worker transcript view" });
  await fireEvent.click(within(selector).getByRole("button", { name: "reviewer" }));
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledTimes(2));
  expect(multiplexer.subscribe.mock.calls[1][0]).toEqual({
    topic: "worker_protocol", worker_id: "worker-a", runtime_id: "runtime-a", internal_session_id: "child-session",
  });
  latestListener().onFrame(subworkerConversationFrame());
  await screen.findAllByText("child answer");
  const transcript = await screen.findByRole("article", { name: "reviewer transcript" });
  const assertEntries = () => {
    const ids = [...transcript.querySelectorAll("[data-console-line-id]")].map((line) => line.getAttribute("data-console-line-id"));
    expect(ids).toHaveLength(3);
    expect(new Set(ids).size).toBe(3);
    expect(within(transcript).getAllByText("child answer")).toHaveLength(2);
    expect(within(transcript).queryByText("parent question")).toBeNull();
    expect(screen.queryByText("Unable to display conversation")).toBeNull();
  };
  assertEntries();
  await fireEvent.click(screen.getByRole("switch", { name: "Overview" }));
  assertEntries();
  const childScroll = view.container.querySelector(".console-scroll") as HTMLElement;
  childScroll.scrollTop = 140;
  await fireEvent.scroll(childScroll);
  await fireEvent.click(within(selector).getByRole("button", { name: "main" }));
  expect(await screen.findByText("parent question")).toBeTruthy();
  expect(screen.queryByText("child answer")).toBeNull();
  await waitFor(() => expect(view.container.querySelector(".console-scroll")?.scrollTop).toBe(250));
  await fireEvent.click(within(selector).getByRole("button", { name: "reviewer" }));
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledTimes(3));
  latestListener().onFrame(subworkerConversationFrame());
  await waitFor(() => expect(view.container.querySelector(".console-scroll")?.scrollTop).toBe(140));
  expect(multiplexer.close).toHaveBeenCalledOnce();
});

test("discovered retained descendants subscribe only on selection and child failure/retry leaves parent and draft intact", async () => {
  mockLiveSessionFetch();
  const view = render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  const rootListener = latestListener();
  const frame = subworkerFrame();
  const rootSnapshot = frame.message.payload.snapshot.data.events[0] as Extract<ProtocolEvent, { event: "snapshot" }>;
  const child = rootSnapshot.data.internal_workers![0];
  child.status = "stopped";
  child.internal_workers = [{
    worker: { session_id: "grandchild-session", parent_session_id: "child-session", name: "nested", kind: "sub_worker" },
    session: null, status: "stopped", in_flight: { blocks: [] },
  }];
  rootListener.onFrame(frame);
  await screen.findByText("parent question");
  const composer = EditorView.findFromDOM(view.container.querySelector(".cm-editor") as HTMLElement)!;
  composer.dispatch({ changes: { from: 0, insert: "keep parent draft" } });
  const selector = screen.getByRole("group", { name: "Worker transcript view" });
  expect(within(selector).getByRole("button", { name: "reviewer / nested" })).toBeTruthy();
  expect(multiplexer.subscribe).toHaveBeenCalledOnce();

  await fireEvent.click(within(selector).getByRole("button", { name: "reviewer" }));
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledTimes(2));
  expect(await screen.findByText("Loading conversation")).toBeTruthy();
  const childListener = latestListener();
  const childFrame = subworkerConversationFrame();
  (childFrame.message.payload.snapshot.data.events[0] as Extract<ProtocolEvent, { event: "internal_worker_snapshot" }>).data.snapshot.internal_workers = child.internal_workers;
  childListener.onFrame(childFrame);
  expect(await screen.findByText("Read-only retained conversation")).toBeTruthy();
  expect(await screen.findAllByText("child answer")).toHaveLength(2);
  await fireEvent.click(within(selector).getByRole("button", { name: "reviewer / nested" }));
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledTimes(3));
  expect(multiplexer.close).toHaveBeenCalledOnce();
  expect(multiplexer.subscribe.mock.calls[2][0]).toEqual({ topic: "worker_protocol", runtime_id: "runtime-a", worker_id: "worker-a", internal_session_id: "grandchild-session" });
  const failedListener = latestListener();
  failedListener.onFrame({ frame: "response", message: { result: "subscription_rejected", payload: { message: "Saved Session unavailable" } } });
  expect(await screen.findByText("Conversation unavailable")).toBeTruthy();
  expect(screen.queryByText("child answer")).toBeNull();
  expect(composer.state.doc.toString()).toBe("keep parent draft");
  await fireEvent.click(screen.getByRole("button", { name: "Retry" }));
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledTimes(4));
  const grandchild = selectedConversationFrame(sessionWithUserMessage("retained grandchild"), "grandchild-session");
  latestListener().onFrame(grandchild);
  expect(await screen.findByText("retained grandchild")).toBeTruthy();
  // Late callbacks from an unsubscribed child cannot overwrite the selected Session.
  failedListener.onFrame(subworkerConversationFrame());
  await settleMicrotasks();
  expect(screen.queryByText("child answer")).toBeNull();
  await fireEvent.click(within(selector).getByRole("button", { name: "main" }));
  expect(await screen.findByText("parent question")).toBeTruthy();
  expect(screen.queryByText("Conversation unavailable")).toBeNull();
  expect(multiplexer.close).toHaveBeenCalledTimes(3); // only selected children; root remains open
  expect(multiplexer.actionMethod).not.toHaveBeenCalled();
  expect(composer.state.doc.toString()).toBe("keep parent draft");
});

test.each(["switch", "retry"] as const)("a transcript rendering failure stays local and allows %s recovery", async (recovery) => {
  mockLiveSessionFetch();
  const project = consoleModel.projectConsoleLines;
  const projection = vi.spyOn(consoleModel, "projectConsoleLines").mockImplementation((lines, mode) => {
    const result = project(lines, mode);
    // Deliberately inject a renderer defect after projection to exercise the
    // actual Svelte each_key_duplicate boundary, independently of deduplication.
    const childReply = result.find((line) => line.entryId === "child-reply");
    return childReply ? [...result, childReply] : result;
  });
  const errorLog = vi.spyOn(console, "error").mockImplementation(() => {});
  const view = render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onFrame(subworkerFrame());
  await screen.findByText("parent question");
  const composer = EditorView.findFromDOM(view.container.querySelector(".cm-editor") as HTMLElement)!;
  composer.dispatch({ changes: { from: 0, insert: "keep my draft" } });
  const selector = screen.getByRole("group", { name: "Worker transcript view" });
  await fireEvent.click(within(selector).getByRole("button", { name: "reviewer" }));
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledTimes(2));
  latestListener().onFrame(subworkerConversationFrame());
  const failure = await screen.findByRole("alert");
  expect(within(failure).getByText("Unable to display conversation")).toBeTruthy();
  expect(errorLog).toHaveBeenCalledWith("Console transcript rendering failed", expect.any(Error));
  expect(screen.queryByText("The selected Workspace cannot be opened")).toBeNull();
  expect(EditorView.findFromDOM(view.container.querySelector(".cm-editor") as HTMLElement)).toBe(composer);
  expect(composer.state.doc.toString()).toBe("keep my draft");
  expect(multiplexer.close).not.toHaveBeenCalled();
  expect(multiplexer.actionMethod).not.toHaveBeenCalled();
  if (recovery === "switch") {
    await fireEvent.click(within(selector).getByRole("button", { name: "main" }));
    expect(await screen.findByText("parent question")).toBeTruthy();
  } else {
    projection.mockRestore();
    const recoveredProjection = vi.spyOn(consoleModel, "projectConsoleLines");
    // Wait for the queued snapshot to reach projection before retrying the renderer.
    latestListener().onFrame(subworkerConversationFrame());
    await waitFor(() => expect(recoveredProjection).toHaveBeenCalled());
    await fireEvent.click(within(failure).getByRole("button", { name: "Retry display" }));
    expect(await screen.findAllByText("child answer")).toHaveLength(2);
  }
  expect(screen.queryByText("Unable to display conversation")).toBeNull();
  expect(composer.state.doc.toString()).toBe("keep my draft");
  expect(multiplexer.subscribe).toHaveBeenCalledTimes(2);
});

test.each(["live_protocol", "retained_snapshot"] as const)("overlapping history and %s render tool activity once in both modes", async (availability) => {
  const session = sessionWithUserMessage("inspect tools");
  for (const [callId, name] of [["call-a", "Bash"], ["call-b", "Grep"]]) {
    session.entries.push({
      kind: "tool_call", entry_id: `entry-${callId}`, timestamp: 2,
      provenance: "model_output", call_id: callId, name, arguments: "{}",
    }, {
      kind: "tool_result", entry_id: `result-${callId}`, timestamp: 3,
      provenance: "tool_output", call_id: callId, summary: "done", content: "done", is_error: false,
    });
  }
  const historyResponse = deferred<Response>();
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => {
    if (String(input).includes("/session/history")) return historyResponse.promise;
    return Response.json({ availability, snapshot: session });
  }));
  const view = render(ConsolePage, { data: pageData() });
  if (availability === "live_protocol") {
    await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
    latestListener().onFrame(subscribedFrame(session));
  }
  await screen.findByText("searched 1 time・ran 1 command");
  historyResponse.resolve(Response.json({
    subject: { kind: "runtime_worker", runtime_id: "runtime-a", worker_id: "worker-a" },
    availability: "page", page: {
      ...emptyHistoryPage().page,
      turns: [{ turn_id: session.entries[0].entry_id, entries: session.entries }],
    },
  }));
  await screen.findByText("Start of conversation");
  expect(view.container.querySelectorAll(".activity-summary")).toHaveLength(1);
  expect(screen.getAllByText("searched 1 time・ran 1 command")).toHaveLength(1);
  const footer = screen.getByLabelText("Worker model and context");
  const overview = screen.getByRole("switch", { name: "Overview" });
  expect(screen.queryByRole("button", { name: "Normal" })).toBeNull();
  const details = screen.getByRole("button", { name: "Details" });
  expect(view.container.querySelector(".console-header")).toBeNull();
  expect(footer.contains(overview)).toBe(true);
  expect(overview.nextElementSibling).toBe(details);
  expect(overview.closest("form")).toBeNull();
  expect(view.container.querySelector(".console-composer")?.nextElementSibling).toBe(footer);
  expect(overview.getAttribute("aria-checked")).toBe("true");
  await fireEvent.click(overview);
  expect(overview.getAttribute("aria-checked")).toBe("false");
  expect(overview.textContent?.trim()).toBe("Overview");
  const transcript = screen.getByRole("article", { name: "main transcript" });
  const ids = [...transcript.querySelectorAll("[data-console-line-id]")].map((line) => line.getAttribute("data-console-line-id"));
  expect(ids).toHaveLength(3);
  expect(new Set(ids).size).toBe(ids.length);
  await fireEvent.click(overview);
  expect(overview.getAttribute("aria-checked")).toBe("true");
  expect(overview.textContent?.trim()).toBe("Overview");
  expect(view.container.querySelectorAll(".activity-summary")).toHaveLength(1);
  expect(multiplexer.actionMethod).not.toHaveBeenCalled();
  if (availability === "live_protocol") {
    expect(multiplexer.readModelConfig).toHaveBeenCalledWith({
      method: "config_list", params: { request_id: expect.any(String) },
    });
    expect(multiplexer.readModelConfig).toHaveBeenCalledWith({
      method: "config_get", params: { key: "core.model", request_id: expect.any(String) },
    });
  } else {
    expect(multiplexer.readModelConfig).not.toHaveBeenCalled();
  }
});

test.each([
  { text: ":peer", message: "Invalid arguments. Usage: :peer <worker-name>", transportFailure: false },
  { text: "keep this draft", message: "test transport failure", transportFailure: true },
])("Composer keeps $text on failure without adding any footer message", async ({ text, message, transportFailure }) => {
  const alert = vi.spyOn(alerts, "pushWorkspaceAlert");
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => Response.json(String(input).includes("/session/history") ? emptyHistoryPage() : { availability: "live_protocol" })));
  const view = render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onFrame(subscribedFrame(emptySession()));
  await screen.findByText("No conversation to display");
  const cm = EditorView.findFromDOM(view.container.querySelector(".cm-editor") as HTMLElement)!;
  const form = view.container.querySelector(".console-composer") as HTMLFormElement;
  cm.dispatch({ changes: { from: 0, insert: text }, selection: { anchor: text.length } });
  if (transportFailure) multiplexer.actionMethod.mockImplementationOnce(() => { throw new Error(message); });
  await fireEvent.submit(form);
  await waitFor(() => expect(alert).toHaveBeenCalledWith("error", message, expect.any(Object)));
  expect(cm.state.doc.toString()).toBe(text);
  expect(multiplexer.actionMethod).toHaveBeenCalledTimes(transportFailure ? 1 : 0);
  expect(form.children).toHaveLength(1);
  expect(form.firstElementChild?.classList.contains("composer-input-shell")).toBe(true);
  expect(form.querySelector('[role="alert"]')).toBeNull();
  expect(form.textContent).not.toContain(message);

  if (transportFailure) {
    const method = multiplexer.actionMethod.mock.calls[0][0];
    if (method.method !== "submit") throw new Error("Expected failing submit");
    protocolEvent({ event: "submission_rejected", data: { submission_request_id: method.params.submission_request_id, message } });
    await waitFor(() => expect(cm.state.readOnly).toBe(false));
  }
  cm.dispatch({ changes: { from: 0, to: cm.state.doc.length, insert: ":peer teammate" } });
  await fireEvent.submit(form);
  await waitFor(() => expect(multiplexer.actionMethod).toHaveBeenLastCalledWith({
    method: "register_peer", params: { name: "teammate" },
  }));
  expect(cm.state.doc.toString()).toBe("");
  expect(form.children).toHaveLength(1);
});

test("pending inputs show literal previews above Composer with submission-identity icon actions", async () => {
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => Response.json(String(input).includes("/session/history") ? emptyHistoryPage() : { availability: "live_protocol" })));
  const view = render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  const session = emptySession();
  session.pending_submissions = {
    head_id: "private-submission-id", notification_count: 1,
    notification_previews: ["<b>通知内容</b>"],
    submissions: [
      { submission_id: "private-submission-id", preview: "<b>実際の入力</b> " + "長文".repeat(100), accepted_at_ms: 1, segment_count: 1, byte_len: 500 },
      { submission_id: "legacy-submission-id", accepted_at_ms: 2, segment_count: 1, byte_len: 10 },
    ],
  };
  latestListener().onFrame(subscribedFrame(session));
  const region = await screen.findByRole("region", { name: "Pending activations" });
  expect(region.querySelector("details")).toBeNull();
  expect(region.textContent).not.toContain("private-submission-id");
  expect(region.textContent).not.toContain("legacy-submission-id");
  expect(region.textContent).toContain("<b>実際の入力</b>");
  expect(region.querySelector("b")).toBeNull();
  expect(region.textContent).toContain("Preview unavailable");
  const queue = screen.getByRole("list", { name: "Queued inputs" });
  const notifications = screen.getByRole("group", { name: "Notifications" });
  expect(queue.querySelectorAll("li")).toHaveLength(2);
  expect(notifications.textContent).toContain("<b>通知内容</b>");
  expect(notifications.querySelector("button")).toBeNull();
  expect(notifications.querySelector("b")).toBeNull();
  expect(region.textContent).toContain("2 Queued");
  expect(screen.queryByRole("button", { name: /Clear all/ })).toBeNull();
  expect(region.nextElementSibling).toBe(view.container.querySelector(".console-composer"));
  expect(screen.queryByRole("button", { name: "Continue next" })).toBeNull();
  const cancel = screen.getByRole("button", { name: "Cancel queued input 1" });
  expect(cancel.textContent?.trim()).toBe("");
  expect(cancel.querySelector("path")?.getAttribute("d")).toBe("M5 12h14");
  await fireEvent.focus(cancel);
  await fireEvent.click(cancel);
  expect(multiplexer.actionMethod).toHaveBeenLastCalledWith({
    method: "cancel_pending_submission",
    params: { submission_id: "private-submission-id" },
  });
  // Do not remove a row optimistically before the authoritative snapshot arrives.
  expect(queue.querySelectorAll("li")).toHaveLength(2);
  latestListener().onFrame({ frame: "event", message: { event: "event", data: {
    payload: { event: "worker_protocol", data: { worker_id: "worker-a", event: {
      event: "pending_submissions_changed", data: { pending: {
        ...session.pending_submissions, head_id: "legacy-submission-id",
        submissions: session.pending_submissions.submissions.slice(1),
      } },
    } } },
  } } });
  await waitFor(() => expect(queue.querySelectorAll("li")).toHaveLength(1));
  expect(notifications.textContent).toContain("<b>通知内容</b>");
  await fireEvent.click(screen.getByRole("button", { name: "Cancel queued input 1" }));
  expect(multiplexer.actionMethod).toHaveBeenLastCalledWith({
    method: "cancel_pending_submission", params: { submission_id: "legacy-submission-id" },
  });
  latestListener().onFrame(subscribedFrame(emptySession()));
  await waitFor(() => expect(screen.queryByRole("region", { name: "Pending activations" })).toBeNull());
});

test("notification-only state displays previews without actions and supports legacy runtimes", async () => {
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => Response.json(String(input).includes("/session/history") ? emptyHistoryPage() : { availability: "live_protocol" })));
  render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  const session = emptySession();
  session.pending_submissions.notification_count = 2;
  session.pending_submissions.notification_previews = ["一件目の通知", "二件目の通知"];
  session.pending_submissions.head_id = "notification-head";
  latestListener().onFrame(subscribedFrame(session));
  const region = await screen.findByRole("region", { name: "Pending activations" });
  expect(screen.queryByRole("group", { name: "Queued inputs" })).toBeNull();
  expect(screen.queryByRole("heading", { name: "0 Queued" })).toBeNull();
  expect(region.textContent).toContain("一件目の通知");
  expect(region.textContent).toContain("二件目の通知");
  expect(region.querySelectorAll("li")).toHaveLength(2);
  expect(region.querySelector("button")).toBeNull();
  delete session.pending_submissions.notification_previews;
  latestListener().onFrame(subscribedFrame(session));
  await waitFor(() => expect(region.textContent).toContain("2 pending · Preview unavailable"));
  expect(region.querySelector("button")).toBeNull();
  latestListener().onFrame(subscribedFrame(emptySession()));
  await waitFor(() => expect(screen.queryByRole("region", { name: "Pending activations" })).toBeNull());
});

test("queue-only state hides notifications and disables cancellation when disconnected", async () => {
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => Response.json(String(input).includes("/session/history") ? emptyHistoryPage() : { availability: "live_protocol" })));
  render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  const session = emptySession();
  session.pending_submissions.submissions = [{ submission_id: "queue-1", preview: "送信内容", accepted_at_ms: 1, segment_count: 1, byte_len: 12 }];
  latestListener().onFrame(subscribedFrame(session));
  await screen.findByText("送信内容");
  expect(screen.queryByRole("group", { name: "Notifications" })).toBeNull();
  expect(screen.queryByRole("heading", { name: "Notifications" })).toBeNull();
  latestListener().onStatus?.("closed", { kind: "transport", message: "connection lost" });
  await waitFor(() => expect((screen.getByRole("button", { name: "Cancel queued input 1" }) as HTMLButtonElement).disabled).toBe(true));
});

test.each(["idle", "running", "paused"] as const)("Composer completion executes Compact/Rewind without header controls or Submit (%s)", async (state) => {
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => Response.json(String(input).includes("/session/history") ? emptyHistoryPage() : { availability: "live_protocol" })));
  const view = render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  const frame = subscribedFrame(emptySession());
  const snapshot = frame.message.payload.snapshot.data.events[0];
  if (snapshot.event === "snapshot" && state !== "idle") {
    snapshot.data.state.state = { kind: "busy", state: { kind: "run", state } };
  }
  latestListener().onFrame(frame);
  await screen.findByText("No conversation to display");
  expect(screen.queryByRole("button", { name: "Compact" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Rewind" })).toBeNull();
  const cm = EditorView.findFromDOM(view.container.querySelector(".cm-editor") as HTMLElement)!;
  cm.focus();
  cm.dispatch({ changes: { from: 0, insert: ":comp" }, selection: { anchor: 5 } });
  await screen.findByRole("option");
  await fireEvent.keyDown(cm.contentDOM, { key: "Enter" });
  await waitFor(() => expect(multiplexer.actionMethod).toHaveBeenCalledWith({
    method: "compact", params: { command: expect.objectContaining({ command_id: 1 }) },
  }));
  await waitFor(() => expect(cm.state.doc.toString()).toBe(""));
  protocolEvent({ event: "user_message", data: { entry_id: "rewind-user", segments: [{ kind: "text", content: "rewind input" }] } });
  await screen.findByText("rewind input");
  const callsBeforeRewind = multiplexer.actionMethod.mock.calls.length;
  cm.dispatch({ changes: { from: 0, insert: ":rew" }, selection: { anchor: 4 } });
  const option = await screen.findByRole("option");
  await fireEvent.pointerDown(option);
  await fireEvent.click(option);
  await waitFor(() => expect(view.container.querySelector(".rewind-selected")?.textContent).toContain("rewind input"));
  expect(multiplexer.actionMethod).toHaveBeenCalledTimes(callsBeforeRewind);
  expect(multiplexer.actionMethod.mock.calls.every(([method]) => method.method !== "submit" && method.method !== "cancel")).toBe(true);
});

test("file completion nonces reject stale replies without blocking newer requests", async () => {
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => Response.json(String(input).includes("/session/history") ? emptyHistoryPage() : { availability: "live_protocol" })));
  const view = render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onFrame(subscribedFrame(emptySession()));
  await screen.findByText("No conversation to display");
  const cm = EditorView.findFromDOM(view.container.querySelector(".cm-editor") as HTMLElement)!;
  cm.focus();
  cm.dispatch({ changes: { from: 0, insert: "@old" }, selection: { anchor: 4 } });
  await waitFor(() => expect(multiplexer.actionMethod).toHaveBeenCalledWith({ method: "list_completions", params: { kind: "file", prefix: "old", request_id: expect.any(String) } }));
  const old = completionRequest().params.request_id;
  cm.dispatch({ changes: { from: 1, to: 4, insert: "new" }, selection: { anchor: 4 } });
  await waitFor(() => expect(multiplexer.actionMethod).toHaveBeenCalledWith({ method: "list_completions", params: { kind: "file", prefix: "new", request_id: expect.any(String) } }));
  const current = completionRequest().params.request_id;
  if (!old || !current) throw new Error("Expected completion request nonces");
  const receive = (value: string, prefix: string, request_id?: string) => protocolEvent({ event: "completions", data: { kind: "file", prefix, request_id, entries: [{ value, is_dir: false }] } });
  receive("old-result", "old", old);
  await settleMicrotasks();
  expect(screen.queryByRole("option")).toBeNull();
  receive("new-result", "new", current);
  expect((await screen.findByRole("option")).textContent).toContain("@new-result");
  latestListener().onStatus?.("closed", { kind: "transport", message: "connection lost" });
  await waitFor(() => expect(screen.queryByRole("listbox")).toBeNull());
  receive("late-result", "new", current);
  await settleMicrotasks();
  expect(screen.queryByRole("listbox")).toBeNull();
});

test("mini task summary opens and closes details without a header Tasks button", async () => {
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => Response.json(String(input).includes("/session/history") ? emptyHistoryPage() : { availability: "live_protocol" })));
  const view = render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  const session = emptySession();
  session.entries.push({
    kind: "tool_call", entry_id: "task-create", timestamp: 1, provenance: "model_output", derived_from: [],
    call_id: "task-call", name: "TaskCreate",
    arguments: JSON.stringify({ subject: "Inspect layout", description: "Detailed task description" }),
  });
  latestListener().onFrame(subscribedFrame(session));
  const summary = await screen.findByRole("button", { name: /1 task — pending/ });
  expect(screen.queryByRole("complementary", { name: "Worker tasks" })).toBeNull();
  expect(view.container.querySelector(".console-header")).toBeNull();
  await fireEvent.click(screen.getByRole("button", { name: "Details" }));
  const details = await screen.findByRole("complementary", { name: "Worker detail" });
  expect(details.textContent).not.toContain("Capabilities");
  expect(details.textContent).not.toContain("follow-up spawn");
  await fireEvent.click(summary);
  const pane = await screen.findByRole("complementary", { name: "Worker tasks" });
  expect(summary.getAttribute("aria-expanded")).toBe("true");
  expect(summary.getAttribute("aria-controls")).toBe(pane.id);
  expect(pane.textContent).toContain("Detailed task description");
  expect(screen.queryByRole("complementary", { name: "Worker detail" })).toBeNull();
  await fireEvent.click(summary);
  await waitFor(() => expect(screen.queryByRole("complementary", { name: "Worker tasks" })).toBeNull());
  expect(summary.getAttribute("aria-expanded")).toBe("false");
});

test.each([false, true])("live and committed TaskCreate render one task (committed first: %s)", async (committedFirst) => {
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => Response.json(String(input).includes("/session/history") ? emptyHistoryPage() : { availability: "live_protocol" })));
  render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onFrame(subscribedFrame(emptySession()));
  await screen.findByText("No conversation to display");
  const entry = {
    kind: "tool_call" as const, entry_id: "task-create", timestamp: 1,
    provenance: "model_output" as const, derived_from: [],
    call_id: "task-call", name: "TaskCreate",
    arguments: JSON.stringify({ subject: "Inspect live tasks", description: "One task per call" }),
  };
  const live: ProtocolEvent = { event: "tool_call_done", data: {
    id: entry.call_id, name: entry.name, arguments: entry.arguments,
  } };
  const committed: ProtocolEvent = { event: "session_entry_committed", data: { entry } };
  protocolEvent({ event: "tool_call_start", data: { id: entry.call_id, name: entry.name } });
  protocolEvent(committedFirst ? committed : live);
  const summary = await screen.findByRole("button", { name: /1 task — pending/ });
  await fireEvent.click(summary);
  const pane = await screen.findByRole("complementary", { name: "Worker tasks" });
  expect(within(pane).getAllByRole("listitem")).toHaveLength(1);
  protocolEvent(committedFirst ? live : committed);
  protocolEvent(live);
  protocolEvent(committed);
  await settleMicrotasks();
  expect(within(pane).getAllByRole("listitem")).toHaveLength(1);
  expect(within(pane).getByText("Inspect live tasks")).toBeTruthy();
  expect(screen.getByRole("button", { name: /1 task — pending/ })).toBeTruthy();

  // Reconnecting from the committed snapshot must produce exactly the same list.
  const session = emptySession();
  session.entries.push(entry);
  latestListener().onFrame(subscribedFrame(session));
  protocolEvent(committed);
  await settleMicrotasks();
  const restoredPane = screen.getByRole("complementary", { name: "Worker tasks" });
  expect(within(restoredPane).getAllByRole("listitem")).toHaveLength(1);
  expect(within(restoredPane).getByText("#1")).toBeTruthy();

  // Identical text in a different call is a genuinely separate task.
  protocolEvent({ event: "tool_call_done", data: { ...live.data, id: "second-task-call" } });
  protocolEvent({ event: "session_entry_committed", data: {
    entry: { ...entry, entry_id: "second-task-entry", call_id: "second-task-call" },
  } });
  await waitFor(() => expect(within(restoredPane).getAllByRole("listitem")).toHaveLength(2));
  expect(within(restoredPane).getByText("#2")).toBeTruthy();
});

test("latest jump is icon-only, hidden at the bottom, and resumes following streamed output", async () => {
  vi.stubGlobal("fetch", vi.fn(async () => Response.json({ availability: "live_protocol" })));
  const view = render(ConsolePage, { data: pageData() });
  expect(screen.queryByRole("button", { name: "Jump to latest" })).toBeNull();
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onFrame(subscribedFrame(sessionWithUserMessage("Follow question")));
  await screen.findByRole("button", { name: "Turn 1: Follow question" });
  expect(screen.queryByRole("button", { name: "Jump to latest" })).toBeNull();
  const scroll = view.container.querySelector<HTMLElement>(".console-scroll")!;
  let height = 2000;
  Object.defineProperties(scroll, {
    scrollHeight: { configurable: true, get: () => height },
    clientHeight: { configurable: true, value: 400 },
  });
  scroll.scrollTop = 400;
  await fireEvent.scroll(scroll);
  const jump = await screen.findByRole("button", { name: "Jump to latest" });
  expect(jump.textContent?.trim()).toBe("");
  expect(jump.querySelector('svg[aria-hidden="true"]')).not.toBeNull();
  expect(jump.closest(".console-body")).not.toBeNull();
  expect(jump.closest(".console-scroll, .console-composer")).toBeNull();
  const emitDelta = (text: string) => latestListener().onFrame({
    frame: "event", message: { event: "event", data: { payload: {
      event: "worker_protocol", data: { event: { event: "text_delta", data: { text } } },
    } } },
  });
  height = 2500;
  emitDelta("new output");
  await screen.findByText("new output");
  expect(scroll.scrollTop).toBe(400);
  await fireEvent.click(jump);
  await waitFor(() => expect(scroll.scrollTop).toBe(2500));
  expect(screen.queryByRole("button", { name: "Jump to latest" })).toBeNull();
  height = 3000;
  emitDelta(" continues");
  await waitFor(() => expect(scroll.scrollTop).toBe(3000));
  scroll.scrollTop = 400;
  await fireEvent.scroll(scroll);
  await screen.findByRole("button", { name: "Jump to latest" });
  scroll.scrollTop = height - 400;
  await fireEvent.scroll(scroll);
  expect(screen.queryByRole("button", { name: "Jump to latest" })).toBeNull();
  height = 3500;
  emitDelta(" after manual return");
  await waitFor(() => expect(scroll.scrollTop).toBe(3500));
});

test("turn navigation jumps only the transcript to its user message and stops bottom-follow", async () => {
  vi.stubGlobal("fetch", vi.fn(async () => Response.json({ availability: "live_protocol" })));
  const view = render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onFrame(subscribedFrame(sessionWithUserMessage("Navigation question")));
  const button = await screen.findByRole("button", { name: "Turn 1: Navigation question" });
  const scroll = view.container.querySelector<HTMLElement>(".console-scroll")!;
  const user = view.container.querySelector<HTMLElement>(".console-line.user")!;
  Object.defineProperties(scroll, {
    scrollHeight: { configurable: true, value: 2000 },
    clientHeight: { configurable: true, value: 400 },
  });
  scroll.scrollTop = 400;
  vi.spyOn(scroll, "getBoundingClientRect").mockReturnValue({ top: 200 } as DOMRect);
  vi.spyOn(user, "getBoundingClientRect").mockReturnValue({ top: 600 } as DOMRect);
  await fireEvent.click(button);
  expect(scroll.scrollTop).toBe(800);
  await settleMicrotasks();
  expect(scroll.scrollTop).toBe(800);
  expect(screen.getByRole("button", { name: "Jump to latest" })).not.toBeNull();
});

test("does not call Runtime APIs before the Worker execution target resolves", async () => {
  const request = vi.fn();
  vi.stubGlobal("fetch", request);
  render(ConsolePage, {
    data: {
      workspaceId: "workspace-a",
      runtimeId: null,
      workerId: null,
      worker: null,
      workerError: "Worker API request failed with HTTP 404",
    },
  });

  const unavailable = await screen.findByRole("alert");
  expect(unavailable.textContent).toContain("Conversation unavailable");
  expect(unavailable.textContent).toContain(
    "Worker API request failed with HTTP 404",
  );
  await settleMicrotasks();
  expect(request).not.toHaveBeenCalled();
  expect(multiplexer.subscribe).not.toHaveBeenCalled();
});

test("keeps delayed Session and live initial snapshot work in loading state until projection applies", async () => {
  const sessionResponse = deferred<Response>();
  vi.stubGlobal("fetch", vi.fn((input: RequestInfo | URL) => String(input).includes("/session/history") ? Promise.resolve(Response.json(emptyHistoryPage())) : sessionResponse.promise));
  render(ConsolePage, { data: pageData() });

  expect(within(screen.getByRole("article", { name: "main transcript" })).getByRole("status").textContent).toContain(
    "Loading conversation",
  );
  expect(screen.queryByText("No conversation to display")).toBeNull();

  sessionResponse.resolve(Response.json({ availability: "live_protocol" }));
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  expect(within(screen.getByRole("article", { name: "main transcript" })).getByRole("status").textContent).toContain(
    "Waiting for the initial conversation snapshot",
  );
  expect(screen.queryByText("No conversation to display")).toBeNull();

  latestListener().onFrame(subscribedFrame(emptySession()));
  expect(await screen.findByText("No conversation to display")).not.toBeNull();
  expect(screen.getByText("This Worker view has no conversation history yet."))
    .not
    .toBeNull();
});

test("applies retained empty and nonempty snapshots before showing their read-only result", async () => {
  const response = deferred<Response>();
  const nextResponse = deferred<Response>();
  vi.stubGlobal(
    "fetch",
    vi.fn((input: RequestInfo | URL) => {
      if (String(input).includes("/session/history")) return Promise.resolve(Response.json(emptyHistoryPage()));
      const pending = String(input).includes("worker-b")
        ? nextResponse.promise
        : response.promise;
      return pending.then((value) => value.clone());
    }),
  );
  const view = render(ConsolePage, { data: pageData() });

  expect(within(screen.getByRole("article", { name: "main transcript" })).getByRole("status").textContent).toContain(
    "Loading conversation",
  );
  expect(screen.queryByText("No conversation to display")).toBeNull();
  response.resolve(Response.json({
    availability: "retained_snapshot",
    snapshot: emptySession(),
  }));
  expect(await screen.findByText("Read-only retained conversation")).not
    .toBeNull();
  expect(await screen.findByText("No conversation to display")).not.toBeNull();

  await view.rerender({ data: pageData("worker-b", "runtime-b") });
  expect(within(screen.getByRole("article", { name: "main transcript" })).getByRole("status").textContent).toContain(
    "Loading conversation",
  );
  expect(screen.queryByText("No conversation to display")).toBeNull();
  nextResponse.resolve(Response.json({
    availability: "retained_snapshot",
    snapshot: sessionWithUserMessage("retained message"),
  }));

  expect(
    await within(screen.getByRole("article", { name: "main transcript" }))
      .findByText("retained message"),
  ).not.toBeNull();
  expect(screen.getByText("Read-only retained conversation")).not.toBeNull();
  expect(screen.queryByText("No conversation to display")).toBeNull();
});

test("shows bounded initial failures and retries explicitly", async () => {
  let sessionRequests = 0;
  const fetchMock = vi.fn((input: RequestInfo | URL) => {
    if (String(input).includes("/session/history")) {
      return Promise.resolve(Response.json(emptyHistoryPage()));
    }
    sessionRequests += 1;
    return Promise.resolve(
      sessionRequests === 1
        ? new Response(null, { status: 503 })
        : Response.json({
          availability: "retained_snapshot",
          snapshot: emptySession(),
        }),
    );
  });
  vi.stubGlobal("fetch", fetchMock);
  render(ConsolePage, { data: pageData() });

  const alert = await screen.findByRole("alert");
  expect(alert.textContent).toContain("Unable to load conversation");
  expect(alert.textContent).toContain("failed to observe Worker Session (503)");
  await fireEvent.click(screen.getByRole("button", { name: "Retry" }));

  expect(await screen.findByText("No conversation to display")).not.toBeNull();
  expect(sessionRequests).toBe(2);
});

test("distinguishes typed unavailability and an initial live connection closure", async () => {
  const fetchMock = vi.fn()
    .mockResolvedValueOnce(Response.json({
      availability: "unavailable",
      message: "retained state expired",
    }))
    .mockResolvedValueOnce(Response.json({ availability: "live_protocol" }));
  vi.stubGlobal("fetch", fetchMock);
  render(ConsolePage, { data: pageData() });

  expect((await screen.findByRole("alert")).textContent).toContain(
    "Conversation unavailable retained state expired",
  );
  await fireEvent.click(screen.getByRole("button", { name: "Retry" }));
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onStatus?.("closed", {
    kind: "transport",
    message: "subscription ended before snapshot",
  });

  expect((await screen.findByRole("alert")).textContent).toContain(
    "subscription ended before snapshot",
  );
  expect(screen.queryByText("No conversation to display")).toBeNull();
});

test("preserves rendered content while reconnecting", async () => {
  vi.stubGlobal(
    "fetch",
    vi.fn(() =>
      Promise.resolve(Response.json({ availability: "live_protocol" }))
    ),
  );
  render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onFrame(
    subscribedFrame(sessionWithUserMessage("kept message")),
  );
  expect(
    await within(screen.getByRole("article", { name: "main transcript" }))
      .findByText("kept message"),
  ).not.toBeNull();

  latestListener().onStatus?.("closed", {
    kind: "transport",
    message: "Workspace subscription disconnected",
  });
  expect(await screen.findByText("Conversation updates are unavailable")).not
    .toBeNull();
  expect(
    within(screen.getByRole("article", { name: "main transcript" })).getByText(
      "kept message",
    ),
  ).not.toBeNull();
  expect(screen.queryByText("No conversation to display")).toBeNull();

  latestListener().onStatus?.("connecting");
  expect(await screen.findByText("Refreshing conversation")).not.toBeNull();
  expect(
    within(screen.getByRole("article", { name: "main transcript" })).getByText(
      "kept message",
    ),
  ).not.toBeNull();
});

test("Alert keeps its transcript position on reconnect and a fresh Console mount", async () => {
  vi.stubGlobal("fetch", vi.fn((input: RequestInfo | URL) =>
    Promise.resolve(Response.json(String(input).includes("/session/history")
      ? emptyHistoryPage()
      : { availability: "live_protocol" }))
  ));
  const first = sessionWithUserMessage("before the alert");
  const second = sessionWithUserMessage("after the alert").entries[0];
  const full = { ...first, entries: [...first.entries, second] };
  const alert: ProtocolEvent = {
    event: "alert",
    data: {
      id: "alert-reopen-test",
      position: { kind: "after_entry", entry_id: first.entries[0].entry_id },
      level: "warn", source: "compactor", message: "retained alert body", timestamp_ms: 2,
    },
  };
  const expectOrder = () => {
    const article = screen.getByRole("article", { name: "main transcript" });
    const rows = Array.from(article.querySelectorAll(".console-line"));
    expect(rows).toHaveLength(3);
    expect(rows[0].textContent).toContain("before the alert");
    expect(rows[1].textContent).toContain("retained alert body");
    expect(rows[1].classList.contains("alert-line")).toBe(true);
    expect(rows[2].textContent).toContain("after the alert");
  };
  const initial = render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onFrame(subscribedFrame(first));
  protocolEvent(alert);
  protocolEvent({ event: "user_message", data: {
    entry_id: second.entry_id, segments: [{ kind: "text", content: "after the alert" }],
  } });
  await waitFor(expectOrder);

  latestListener().onStatus?.("closed");
  latestListener().onStatus?.("connecting");
  const replay = subscribedFrame(full);
  replay.message.payload.snapshot.data.events.push(alert, alert);
  latestListener().onFrame(replay);
  await waitFor(expectOrder);

  initial.unmount();
  render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledTimes(2));
  latestListener().onFrame(replay);
  await waitFor(expectOrder);
});

test("reconnect snapshot refreshes lineage and removes stale sibling history", async () => {
  let historyRequests = 0;
  vi.stubGlobal(
    "fetch",
    vi.fn((input: RequestInfo | URL) => {
      if (!String(input).includes("/session/history")) {
        return Promise.resolve(
          Response.json({ availability: "live_protocol" }),
        );
      }
      historyRequests += 1;
      const response = historyPage([historyRequests], null);
      if (historyRequests === 2) {
        response.page.lineage_id = "lineage-b";
      }
      return Promise.resolve(Response.json(response));
    }),
  );

  render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onFrame(
    subscribedFrame(sessionWithUserMessage("lineage A current")),
  );
  await waitFor(() =>
    expectHistoryTurn("question 1")
  );

  latestListener().onStatus?.("closed", {
    kind: "transport",
    message: "disconnected during rewind",
  });
  latestListener().onStatus?.("connecting");
  latestListener().onFrame(
    subscribedFrame(sessionWithUserMessage("lineage B current")),
  );

  await waitFor(() =>
    expectHistoryTurn("question 2")
  );
  expect(screen.queryByText("question 1")).toBeNull();
  expect(historyRequests).toBe(2);
});

test("snapshot supersedes an in-flight page before stale lineage can render", async () => {
  const staleHistory = deferred<Response>();
  let historyRequests = 0;
  vi.stubGlobal(
    "fetch",
    vi.fn((input: RequestInfo | URL) => {
      if (!String(input).includes("/session/history")) {
        return Promise.resolve(
          Response.json({ availability: "live_protocol" }),
        );
      }
      historyRequests += 1;
      if (historyRequests === 1) return staleHistory.promise;
      const response = historyPage([2], null);
      response.page.lineage_id = "lineage-b";
      return Promise.resolve(Response.json(response));
    }),
  );

  render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onFrame(
    subscribedFrame(sessionWithUserMessage("lineage A current")),
  );
  await waitFor(() => expect(historyRequests).toBe(1));

  latestListener().onFrame(
    subscribedFrame(sessionWithUserMessage("lineage B current")),
  );
  staleHistory.resolve(Response.json(historyPage([1], null)));

  await waitFor(() =>
    expectHistoryTurn("question 2")
  );
  expect(screen.queryByText("question 1")).toBeNull();
  expect(historyRequests).toBe(2);
});

test("fork refresh reconciles an in-flight older page to the adopted prefix", async () => {
  const staleOlder = deferred<Response>();
  let historyRequests = 0;
  vi.stubGlobal(
    "fetch",
    vi.fn((input: RequestInfo | URL) => {
      if (!String(input).includes("/session/history")) {
        return Promise.resolve(
          Response.json({ availability: "live_protocol" }),
        );
      }
      historyRequests += 1;
      if (historyRequests === 1) {
        return Promise.resolve(
          Response.json(historyPage([46, 47, 48, 49, 50], "older-46")),
        );
      }
      if (historyRequests === 2) return staleOlder.promise;
      return Promise.resolve(Response.json(historyPage(
        [101, 102, 103, 104, 105],
        "older-101",
        "lineage-fork",
        {
          lineage_id: "lineage-a",
          adopted_through_turn: historyPage([48], null).page
            .turns[0] as SessionConversationTurn,
        },
      )));
    }),
  );

  render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onFrame(subscribedFrame());
  await waitFor(() =>
    expectHistoryTurn("question 50")
  );

  const transcriptScroller = screen.getByLabelText("main transcript")
    .parentElement as HTMLElement;
  transcriptScroller.scrollTop = 0;
  await fireEvent.scroll(transcriptScroller);
  await waitFor(() => expect(historyRequests).toBe(2));

  latestListener().onFrame(
    subscribedFrame(sessionWithUserMessage("fork current")),
  );
  staleOlder.resolve(Response.json(historyPage([41, 42, 43, 44, 45], null)));

  await waitFor(() =>
    expectHistoryTurn("question 101")
  );
  expectHistoryTurn("question 48");
  expect(screen.queryByText("question 49")).toBeNull();
  expectHistoryTurn("question 41");
  expect(historyRequests).toBe(3);
});

test("route changes clear prior content and fence stale Session responses", async () => {
  const staleReload = deferred<Response>();
  const current = deferred<Response>();
  let firstWorkerLoads = 0;
  const fetchMock = vi.fn((input: RequestInfo | URL) => {
    if (String(input).includes("/session/history")) {
      return Promise.resolve(Response.json(emptyHistoryPage()));
    }
    if (String(input).includes("worker-b")) {
      return current.promise.then((value) => value.clone());
    }
    firstWorkerLoads += 1;
    if (firstWorkerLoads === 1) {
      return Promise.resolve(Response.json({ availability: "live_protocol" }));
    }
    return staleReload.promise.then((value) => value.clone());
  });
  vi.stubGlobal("fetch", fetchMock);
  const view = render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onFrame(
    subscribedFrame(sessionWithUserMessage("previous worker content")),
  );
  expect(
    await within(screen.getByRole("article", { name: "main transcript" }))
      .findByText("previous worker content"),
  ).not.toBeNull();

  latestListener().onStatus?.("closed", {
    kind: "transport",
    message: "reload old worker",
  });
  await fireEvent.click(
    await screen.findByRole("button", { name: "Retry" }),
  );
  await waitFor(() => expect(firstWorkerLoads).toBe(2));
  await view.rerender({ data: pageData("worker-b", "runtime-b") });
  expect(
    within(screen.getByRole("article", { name: "main transcript" }))
      .queryByText("previous worker content"),
  ).toBeNull();
  expect(within(screen.getByRole("article", { name: "main transcript" })).getByRole("status").textContent).toContain(
    "Loading conversation",
  );

  current.resolve(Response.json({
    availability: "retained_snapshot",
    snapshot: sessionWithUserMessage("current worker content"),
  }));
  expect(
    await within(screen.getByRole("article", { name: "main transcript" }))
      .findByText(
        "current worker content",
      ),
  ).not.toBeNull();

  staleReload.resolve(Response.json({
    availability: "unavailable",
    message: "stale worker error",
  }));
  await settleMicrotasks();
  expect(screen.queryByText("stale worker error")).toBeNull();
  expect(
    within(screen.getByRole("article", { name: "main transcript" }))
      .queryByText("previous worker content"),
  ).toBeNull();
  expect(
    within(screen.getByRole("article", { name: "main transcript" })).getByText(
      "current worker content",
    ),
  ).not.toBeNull();
});

test("loads retained conversation turns five at a time into the log and turn bar", async () => {
  const historyPages = [
    {
      subject: { kind: "runtime_worker", runtime_id: "runtime-a", worker_id: "worker-a" },
      availability: "page",
      page: {
        session_id: "session-a",
        lineage_id: "lineage-a",
        compact_ancestor_lineage_ids: [],
        turns: [8, 9, 10, 11, 12].map((index) => ({
          turn_id: `user-${index}`,
          entries: [
            {
              entry_id: `user-${index}`,
              timestamp: index,
              provenance: "human_input",
              kind: "message",
              role: "user",
              content: [{ kind: "text", text: `question ${index}` }],
            },
            {
              entry_id: `assistant-${index}`,
              timestamp: index,
              provenance: "model_output",
              kind: "message",
              role: "assistant",
              content: [{ kind: "text", text: `done ${index}` }],
            },
          ],
        })),
        next_cursor: "older-8",
        has_more: true,
      },
    },
    {
      subject: { kind: "runtime_worker", runtime_id: "runtime-a", worker_id: "worker-a" },
      availability: "page",
      page: {
        session_id: "session-a",
        lineage_id: "lineage-a",
        compact_ancestor_lineage_ids: [],
        turns: [3, 4, 5, 6, 7].map((index) => ({
          turn_id: `user-${index}`,
          entries: [{
            entry_id: `user-${index}`,
            timestamp: index,
            provenance: "human_input",
            kind: "message",
            role: "user",
            content: [{ kind: "text", text: `question ${index}` }],
          }],
        })),
        next_cursor: "older-3",
        has_more: true,
      },
    },
    historyPage([1, 2], null),
  ];
  let historyRequests = 0;
  vi.stubGlobal(
    "fetch",
    vi.fn((input: RequestInfo | URL) => {
      if (String(input).includes("/session/history")) {
        return Promise.resolve(Response.json(historyPages[historyRequests++]));
      }
      return Promise.resolve(Response.json({ availability: "live_protocol" }));
    }),
  );

  render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onFrame(subscribedFrame());

  await waitFor(() =>
    expectHistoryTurn("question 8")
  );
  expect(screen.getAllByText("done 12")).toHaveLength(1);
  const transcriptScroller = screen.getByLabelText("main transcript")
    .parentElement as HTMLElement;
  transcriptScroller.scrollTop = 0;
  await fireEvent.scroll(transcriptScroller);
  await waitFor(() =>
    expectHistoryTurn("question 3")
  );
  expect(historyRequests).toBe(2);

  const navigation = screen.getByLabelText("Conversation turns");
  const navigationList = navigation.firstElementChild as HTMLElement;
  navigationList.scrollTop = 0;
  await fireEvent.scroll(navigationList);
  await fireEvent.scroll(navigationList);
  transcriptScroller.scrollTop = 0;
  await fireEvent.scroll(transcriptScroller);
  await settleMicrotasks();
  expect(historyRequests).toBe(2);

  await fireEvent.click(
    screen.getByRole("button", {
      name: "Earlier conversation available · load 5 turns",
    }),
  );
  await waitFor(() =>
    expectHistoryTurn("question 1")
  );
  expect(screen.getAllByText("Start of conversation")).toHaveLength(1);
  expect(historyRequests).toBe(3);

  const target = screen.getByText("question 8").closest(".console-line") as HTMLElement;
  vi.spyOn(target, "getBoundingClientRect").mockReturnValue({ top: 600 } as DOMRect);
  vi.spyOn(transcriptScroller, "getBoundingClientRect").mockReturnValue({ top: 200 } as DOMRect);
  Object.defineProperties(transcriptScroller, {
    scrollHeight: { configurable: true, value: 2000 },
    clientHeight: { configurable: true, value: 400 },
  });
  transcriptScroller.scrollTop = 400;
  await fireEvent.click(
    screen.getByRole("button", {
      name: /^Turn \d+: question 8$/,
    }),
  );
  expect(transcriptScroller.scrollTop).toBe(800);
});

test("keeps live content when history fails and retries the bounded page explicitly", async () => {
  let historyRequests = 0;
  vi.stubGlobal(
    "fetch",
    vi.fn((input: RequestInfo | URL) => {
      if (String(input).includes("/session/history")) {
        historyRequests += 1;
        return Promise.resolve(
          historyRequests === 1
            ? new Response(null, { status: 503 })
            : Response.json(historyPage([1, 2, 3, 4], null)),
        );
      }
      return Promise.resolve(Response.json({ availability: "live_protocol" }));
    }),
  );

  render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onFrame(
    subscribedFrame(sessionWithUserMessage("current response remains")),
  );

  expect(
    await within(screen.getByRole("article", { name: "main transcript" }))
      .findByText("current response remains"),
  ).not.toBeNull();
  await fireEvent.click(
    await screen.findByRole("button", {
      name: "Earlier conversation unavailable · retry",
    }),
  );
  await waitFor(() =>
    expectHistoryTurn("question 1")
  );
  expect(historyRequests).toBe(2);
  expect(
    within(screen.getByRole("article", { name: "main transcript" })).getByText(
      "current response remains",
    ),
  ).not.toBeNull();
  expect(screen.getAllByText("Start of conversation")).toHaveLength(1);
});

test("fences delayed history pages when the selected Worker route changes", async () => {
  const stale = deferred<Response>();
  vi.stubGlobal(
    "fetch",
    vi.fn((input: RequestInfo | URL) => {
      const path = String(input);
      if (path.includes("/session/history")) {
        return path.includes("worker-b")
          ? Promise.resolve(Response.json({ ...historyPage([21], null), subject: {kind: "runtime_worker", runtime_id: "runtime-b", worker_id: "worker-b"} }))
          : stale.promise;
      }
      return Promise.resolve(Response.json({
        availability: "retained_snapshot",
        snapshot: emptySession(),
      }));
    }),
  );

  const view = render(ConsolePage, { data: pageData() });
  await view.rerender({ data: pageData("worker-b", "runtime-b") });
  await waitFor(() =>
    expectHistoryTurn("question 21")
  );

  stale.resolve(Response.json(historyPage([99], null)));
  await settleMicrotasks();
  expect(screen.queryByText("question 99")).toBeNull();
  expectHistoryTurn("question 21");
});

function expectHistoryTurn(text: string) {
  expect(screen.getAllByText(text)).toHaveLength(1);
  expect(screen.getByRole("button", { name: new RegExp("^Turn \\d+: " + text + "$") })).not.toBeNull();
}

test("pending groups independently follow authoritative changes, including zero count with stale previews", async () => {
  vi.stubGlobal("fetch", vi.fn(async () => Response.json({ availability: "live_protocol" })));
  render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  const session = emptySession();
  session.pending_submissions.submissions = [{ submission_id: "queue-1", preview: "Queued", accepted_at_ms: 1, segment_count: 1, byte_len: 6 }];
  session.pending_submissions.notification_count = 1;
  session.pending_submissions.notification_previews = ["Notice"];
  latestListener().onFrame(subscribedFrame(session));
  await screen.findByRole("group", { name: "Queued inputs" });
  expect(screen.getByRole("group", { name: "Notifications" })).toBeTruthy();
  session.pending_submissions.notification_count = 0;
  latestListener().onFrame(subscribedFrame(session));
  await waitFor(() => expect(screen.queryByRole("group", { name: "Notifications" })).toBeNull());
  expect(screen.getByRole("group", { name: "Queued inputs" })).toBeTruthy();
  session.pending_submissions.submissions = [];
  session.pending_submissions.notification_count = 1;
  latestListener().onFrame(subscribedFrame(session));
  await waitFor(() => expect(screen.queryByRole("group", { name: "Queued inputs" })).toBeNull());
  expect(screen.getByRole("group", { name: "Notifications" })).toBeTruthy();
  session.pending_submissions.notification_count = 0;
  latestListener().onFrame(subscribedFrame(session));
  await waitFor(() => expect(screen.queryByRole("region", { name: "Pending activations" })).toBeNull());
});


async function enterRewind(cm: EditorView, form: HTMLFormElement) {
  cm.focus();
  cm.dispatch({ changes: { from: 0, to: cm.state.doc.length, insert: ":rewind" }, selection: { anchor: 7 } });
  await fireEvent.submit(form);
  await waitFor(() => expect(document.querySelector(".rewind-selected")).not.toBeNull());
}

function rewindSession(): SessionSnapshot {
  return { ...emptySession(), entries: ["first", "second"].map((id) => ({
    kind: "user_input", entry_id: id, timestamp: 1, provenance: "human_input", derived_from: [],
    segments: [{ kind: "text", content: "identical input" }],
  })) };
}

test("rewind selects existing history by ID, follows arrows, tolerates appended history and suppresses repeated Enter", async () => {
  const { cm, form, view } = await liveComposer();
  latestListener().onFrame(subscribedFrame(rewindSession()));
  await waitFor(() => expect(view.container.querySelectorAll(".console-line.user")).toHaveLength(2));
  const rows = () => [...view.container.querySelectorAll(".console-line.user")];
  await enterRewind(cm, form);
  expect(multiplexer.actionMethod).not.toHaveBeenCalled();
  expect(rows()[1].classList.contains("rewind-selected")).toBe(true);
  await fireEvent.keyDown(cm.contentDOM, { key: "ArrowUp" });
  expect(rows()[0].classList.contains("rewind-selected")).toBe(true);
  expect(cm.state.doc.toString()).toBe("");
  await fireEvent.keyDown(cm.contentDOM, { key: "ArrowDown" });
  expect(rows()[1].classList.contains("rewind-selected")).toBe(true);
  protocolEvent({ event: "user_message", data: { entry_id: "third", segments: [{ kind: "text", content: "newly appended" }] } });
  await screen.findByText("newly appended");
  expect(rows()[1].classList.contains("rewind-selected")).toBe(true);
  await fireEvent.keyDown(cm.contentDOM, { key: "Enter" });
  await fireEvent.keyDown(cm.contentDOM, { key: "Enter", repeat: true });
  await fireEvent.keyDown(cm.contentDOM, { key: "Enter" });
  expect(multiplexer.actionMethod).toHaveBeenCalledExactlyOnceWith({ method: "rewind_to", params: { entry_id: "second" } });
  expect(cm.state.readOnly).toBe(false);
  expect(rows()).toHaveLength(3);
  expect(screen.getByText("newly appended")).not.toBeNull();
  protocolEvent({ event: "rewind_applied", data: { session: { ...rewindSession(), entries: rewindSession().entries.slice(0, 1) }, input: [{ kind: "text", content: "identical input" }], summary: { truncated_to_entries: 1, discarded_entries: 2, tool_side_effect_warning: true } } });
  await waitFor(() => expect(rows()).toHaveLength(1));
  expect(screen.queryByText("newly appended")).toBeNull();
  expect(screen.getAllByRole('button', { name: /^Turn \d+:/ })).toHaveLength(1);
  await waitFor(() => expect(cm.state.doc.toString()).toBe("identical input"));
  expect(view.container.querySelector(".rewind-selected")).toBeNull();
  expect(cm.hasFocus).toBe(true);
});

test("rewind clears paged history immediately and rejects a pre-rewind response even if refresh fails", async () => {
  const stale = deferred<Response>();
  let historyRequests = 0;
  vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL) => {
    if (!String(input).includes('/session/history')) return Response.json({ availability: 'live_protocol' });
    historyRequests += 1;
    if (historyRequests === 1) return Response.json(historyPage([1, 2], null));
    if (historyRequests === 2) return stale.promise;
    return new Response(null, { status: 503 });
  }));
  const view = render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onFrame(subscribedFrame(rewindSession()));
  await screen.findByText('question 2');
  protocolEvent({ event: 'run_end', data: { result: 'finished' } });
  await waitFor(() => expect(historyRequests).toBe(2));
  const retained = { ...rewindSession(), entries: rewindSession().entries.slice(0, 1) };
  protocolEvent({ event: 'rewind_applied', data: {
    session: retained, input: [],
    summary: { truncated_to_entries: 1, discarded_entries: 1, tool_side_effect_warning: false },
  } });
  await waitFor(() => expect(view.container.querySelectorAll('.console-line.user')).toHaveLength(1));
  expect(screen.queryByText('question 2')).toBeNull();
  stale.resolve(Response.json(historyPage([1, 2], null)));
  await screen.findByRole('button', { name: 'Earlier conversation unavailable · retry' });
  expect(view.container.querySelectorAll('.console-line.user')).toHaveLength(1);
  expect(screen.queryByText('question 1')).toBeNull();
  expect(screen.queryByText('question 2')).toBeNull();
  latestListener().onFrame(subscribedFrame(retained));
  await waitFor(() => expect(historyRequests).toBe(4));
  expect(view.container.querySelectorAll('.console-line.user')).toHaveLength(1);
});

test("rewind Escape and draft editing leave selection without sending; rejection keeps it available", async () => {
  const alert = vi.spyOn(alerts, "pushWorkspaceAlert");
  const { cm, form, view } = await liveComposer();
  latestListener().onFrame(subscribedFrame(rewindSession()));
  await waitFor(() => expect(view.container.querySelectorAll(".console-line.user")).toHaveLength(2));
  await enterRewind(cm, form);
  await fireEvent.keyDown(cm.contentDOM, { key: "Escape" });
  expect(view.container.querySelector(".rewind-selected")).toBeNull();
  expect(multiplexer.actionMethod).not.toHaveBeenCalled();
  await enterRewind(cm, form);
  await fireEvent.keyDown(cm.contentDOM, { key: "Enter" });
  protocolEvent({ event: "error", data: { code: "invalid_request", message: "Target is outside current segment" } });
  await waitFor(() => expect(alert).toHaveBeenCalledWith("error", "Target is outside current segment", expect.any(Object)));
  expect(view.container.querySelector(".rewind-selected")).not.toBeNull();
  expect(view.container.querySelectorAll('.console-line.user')).toHaveLength(2);
  expect((screen.getByRole("button", { name: "Rewind to selected input" }) as HTMLButtonElement).disabled).toBe(false);
  await fireEvent.paste(cm.contentDOM, { clipboardData: { getData: () => "new draft" } });
  expect(cm.state.doc.toString()).toBe("new draft");
  expect(view.container.querySelector(".rewind-selected")).toBeNull();
  expect(multiplexer.actionMethod).toHaveBeenCalledTimes(1);
});

test("rewind reply preserves draft edits made while applying and selection is cleared on target change", async () => {
  const { cm, form, view } = await liveComposer();
  latestListener().onFrame(subscribedFrame(rewindSession()));
  await waitFor(() => expect(view.container.querySelectorAll(".console-line.user")).toHaveLength(2));
  await enterRewind(cm, form);
  await fireEvent.keyDown(cm.contentDOM, { key: "Enter" });
  await fireEvent.paste(cm.contentDOM, { clipboardData: { getData: () => "keep this edit" } });
  protocolEvent({ event: "rewind_applied", data: { session: rewindSession(), input: [{ kind: "text", content: "old input" }], summary: { truncated_to_entries: 1, discarded_entries: 1, tool_side_effect_warning: false } } });
  await settleMicrotasks();
  expect(cm.state.doc.toString()).toBe("keep this edit");
  await enterRewind(cm, form);
  latestListener().onStatus?.("closed", { kind: "transport", message: "disconnected" });
  await waitFor(() => expect(view.container.querySelector(".rewind-selected")).toBeNull());
  expect(cm.state.readOnly).toBe(false);
  latestListener().onFrame(subscribedFrame(rewindSession()));
  await enterRewind(cm, form);
  await view.rerender({ data: pageData("worker-b", "runtime-b") });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledTimes(2));
  expect(view.container.querySelector(".rewind-selected")).toBeNull();
});

test("rewind Up loads the next history page and selects its nearest user input", async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input);
    return Response.json(!url.includes("/session/history") ? { availability: "live_protocol" }
      : url.includes("cursor=") ? historyPage([1], null) : historyPage([2], "older-2"));
  });
  vi.stubGlobal("fetch", fetchMock);
  const view = render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(multiplexer.subscribe).toHaveBeenCalledOnce());
  latestListener().onFrame(subscribedFrame());
  await waitFor(() => expect(view.container.querySelector(".console-line.user")?.textContent).toContain("question 2"));
  const cm = EditorView.findFromDOM(view.container.querySelector(".cm-editor") as HTMLElement)!;
  await enterRewind(cm, view.container.querySelector(".console-composer") as HTMLFormElement);
  await fireEvent.keyDown(cm.contentDOM, { key: "ArrowUp" });
  await waitFor(() => expect(view.container.querySelector(".rewind-selected")?.textContent).toContain("question 1"));
  await fireEvent.keyDown(cm.contentDOM, { key: "Enter" });
  expect(multiplexer.actionMethod).toHaveBeenCalledExactlyOnceWith({ method: "rewind_to", params: { entry_id: "user-1" } });
});


test("rewind does not confirm an IME Enter", async () => {
  const { cm, form, view } = await liveComposer();
  latestListener().onFrame(subscribedFrame(rewindSession()));
  await waitFor(() => expect(view.container.querySelectorAll(".console-line.user")).toHaveLength(2));
  await enterRewind(cm, form);
  await fireEvent.compositionStart(cm.contentDOM);
  await fireEvent.keyDown(cm.contentDOM, { key: "Enter", isComposing: true, keyCode: 229 });
  expect(multiplexer.actionMethod).not.toHaveBeenCalled();
  expect(cm.state.readOnly).toBe(false);
  await fireEvent.compositionEnd(cm.contentDOM);
});

const historyFailure = (legacy = false) => Response.json({
  error: {
    code: "history_interrupted", stage: "response", message: "private upstream detail",
    ...(legacy ? { correlation_id: "bd166fb2-3406-418b-8410-fc250dd4a944" } : {}),
  },
}, { status: 502 });

test.each(["denied", "without reference", "legacy"])("history failure (%s) preserves read turns and retries only the failed GET", async (kind) => {
  const urls: string[] = [];
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = String(input);
    if (!path.includes("/session/history")) {
      return Response.json({ availability: "retained_snapshot", snapshot: emptySession() });
    }
    expect(init?.cache).toBe("no-store");
    expect(init?.method ?? "GET").toBe("GET");
    urls.push(path);
    if (urls.length === 1) return Response.json(historyPage([2], "opaque+cursor"));
    if (urls.length === 2) return kind === "denied" ? new Response("private", { status: 403 }) : historyFailure(kind === "legacy");
    return Response.json(historyPage([1], null));
  }));
  render(ConsolePage, { data: pageData() });
  await fireEvent.click(await screen.findByRole("button", { name: "Earlier conversation available" }));
  const retry = await screen.findByRole("button", { name: "Retry earlier conversation" });
  expect(retry.title).toBe(kind === "denied" ? "History request failed (HTTP 403)."
    : kind === "legacy" ? "History response was interrupted. Reference: bd166fb2-3406-418b-8410-fc250dd4a944"
    : "History response was interrupted.");
  expectHistoryTurn("question 2");
  expect(screen.queryByText("Start of conversation")).toBeNull();
  await fireEvent.click(retry);
  await waitFor(() => expectHistoryTurn("question 1"));
  expectHistoryTurn("question 2");
  expect(urls).toHaveLength(3);
  expect(urls[1]).toMatch(/runtime-a\/workers\/worker-a\/session\/history\?limit=5&cursor=opaque%2Bcursor$/);
  expect(urls[2]).toBe(urls[1]);
  expect(multiplexer.actionMethod).not.toHaveBeenCalled();
});

test.each([404, 502])("empty snapshot is not empty history on HTTP %i", async (status) => {
  const pending = deferred<Response>();
  let reads = 0;
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => {
    if (!String(input).includes("/session/history")) {
      return Response.json({ availability: "retained_snapshot", snapshot: emptySession() });
    }
    return ++reads === 1 ? pending.promise : Response.json(emptyHistoryPage());
  }));
  render(ConsolePage, { data: pageData() });
  await screen.findByText("Loading earlier conversation…");
  expect(screen.queryByText(/no conversation history yet/)).toBeNull();
  pending.resolve(new Response("private", { status }));
  const retry = await screen.findByRole("button", { name: "Earlier conversation unavailable · retry" });
  expect(screen.queryByText(/no conversation history yet/)).toBeNull();
  await fireEvent.click(retry);
  await screen.findByText(/no conversation history yet/);
  expect(reads).toBe(2);
});

test.each([true, false])("history reopens A after B; stale A settled before return: %s", async (early) => {
  const stale = deferred<Response>();
  const fresh = deferred<Response>();
  const requests: string[] = [];
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => {
    const path = String(input);
    if (!path.includes("/session/history")) {
      return Response.json({ availability: "retained_snapshot", snapshot: emptySession() });
    }
    requests.push(path);
    if (path.includes("worker-b")) return Response.json({
      ...historyPage([21], null), subject: { kind: "runtime_worker", runtime_id: "runtime-b", worker_id: "worker-b" },
    });
    return requests.length === 1 ? stale.promise : fresh.promise;
  }));
  const view = render(ConsolePage, { data: pageData() });
  await waitFor(() => expect(requests).toHaveLength(1));
  await view.rerender({ data: pageData("worker-b", "runtime-b") });
  await waitFor(() => expectHistoryTurn("question 21"));
  if (early) {
    stale.resolve(historyFailure(true));
    await settleMicrotasks();
    expect(screen.queryByRole("button", { name: /retry/i })).toBeNull();
  }
  await view.rerender({ data: pageData() });
  await waitFor(() => expect(requests).toHaveLength(3));
  expect(requests[2]).toBe(requests[0]);
  if (!early) {
    stale.resolve(historyFailure());
    await settleMicrotasks();
    expect(screen.getByText("Loading earlier conversation…")).not.toBeNull();
    expect(screen.queryByRole("button", { name: /retry/i })).toBeNull();
  }
  fresh.resolve(Response.json(historyPage([33], null)));
  await waitFor(() => expectHistoryTurn("question 33"));
  expect(screen.queryByText("question 21")).toBeNull();
});
