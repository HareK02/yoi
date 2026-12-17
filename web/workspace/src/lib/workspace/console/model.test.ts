import type {
  Event,
  InFlightBlock,
  SessionSnapshotEntry,
  WorkerStateSnapshot,
  WorkerStatus,
} from "#lib/generated/protocol.ts";
import {
  type ConsoleEventInput,
  type ConsoleLine,
  consoleWorkerViews,
  createConsoleProjector,
  isConsoleProjectionEvent,
  mergeCommittedHistoryLines,
  projectConsole,
  projectConsoleLines,
  projectOverviewLines,
  projectSessionHistoryEntries,
  resolveConsoleViewScrollTop,
  resolveConsoleWorkerView,
  segmentsToText,
} from "./model.ts";
import { workerConsoleHref } from "../resource-links.ts";

declare const Deno: {
  test(name: string, fn: () => void): void;
};

Deno.test("config application has a stable live/history boundary in both Console modes", () => {
  const input: SessionSnapshotEntry = { kind: "user_input", segments: [{ kind: "text", content: "Continue with the new model" }], entry_id: "input", timestamp: 1, provenance: "human_input" };
  const applied: SessionSnapshotEntry = { kind: "config_applied", key: "core.model", previous: "catalog/old", value: "catalog/new", entry_id: "applied", timestamp: 2, provenance: "legacy_unknown" };
  const answer: SessionSnapshotEntry = { kind: "message", role: "assistant", content: [{ kind: "text", text: "Answer after application" }], entry_id: "answer", timestamp: 3, provenance: "model_output" };
  const projector = createConsoleProjector();
  const live = projector.append([input, applied, answer].map((entry, index) => ({ eventId: `commit-${index}`, event: { event: "session_entry_committed", data: { entry } } })));
  const history = projectSessionHistoryEntries([input, applied, answer], null);
  for (const mode of ["overview", "normal"] as const) {
    const merged = projectConsoleLines(mergeCommittedHistoryLines(history, live.lines), mode);
    assertEquals(merged.map(line => line.entryId), ["input", "applied", "answer"]);
    assertEquals(merged[1].title, "Model applied");
    assertEquals(merged[1].body, "catalog/old → catalog/new");
    assertEquals(projectConsoleLines(history, mode)[1].body, merged[1].body);
  }
  const replayed = projector.append([{ eventId: "replayed", event: { event: "session_entry_committed", data: { entry: applied } } }]);
  assertEquals(replayed.lines.filter(line => line.entryId === "applied").length, 1);
  // Historical application is not a claim about the current owner's Greeting.
  assertEquals(replayed.workerMetadata, null);
});

Deno.test("same-ref reasoning history preserves both values; only Greeting updates current reasoning", () => {
  const snapshot = snapshotEvent("/repo", []) as SnapshotEvent;
  const ref = "catalog/model";
  const low = { kind: "effort" as const, effort: "low" };
  const high = { kind: "effort" as const, effort: "high" };
  snapshot.data.greeting = { ...snapshot.data.greeting, model: ref, reasoning: low };
  const entry: SessionSnapshotEntry = {
    kind: "config_applied", entry_id: "reasoning-change", timestamp: 1,
    provenance: "legacy_unknown", key: "core.model",
    previous: { ref, reasoning: low.effort }, value: { ref, reasoning: high.effort },
  };
  const projector = createConsoleProjector();
  const committed = projector.append([
    { eventId: "snapshot", event: snapshot },
    { eventId: "change", event: { event: "session_entry_committed", data: { entry } } },
  ]);
  const [history] = projectSessionHistoryEntries([entry], null);
  assertEquals(history.body, `${JSON.stringify(entry.previous)} → ${JSON.stringify(entry.value)}`);
  assertEquals(committed.lines.find(line => line.entryId === entry.entry_id)?.body, history.body);
  assertEquals(committed.workerMetadata?.reasoning, low);
  const greeting = { ...snapshot.data.greeting, reasoning: high };
  const updated = projector.append([{ eventId: "greeting", event: { event: "greeting", data: { greeting } } }]);
  assertEquals(updated.workerMetadata?.reasoning, high);
});

Deno.test("generic config application renders JSON values as text without treating them as messages", () => {
  const entries: SessionSnapshotEntry[] = [
    { kind: "config_applied", key: "feature.fixture", previous: false, value: { count: 2, enabled: true }, entry_id: "feature-applied", timestamp: 1, provenance: "legacy_unknown" },
  ];
  const [line] = projectSessionHistoryEntries(entries, null);
  assertEquals(line.title, "Setting applied · feature.fixture");
  assertEquals(line.kind, "status");
  assertEquals(line.body, 'false → {"count":2,"enabled":true}');
});

Deno.test("restored run stats replace live estimates in both Console modes", () => {
  const answer: SessionSnapshotEntry = {
    kind: "message", role: "assistant", content: [{ kind: "text", text: "answer" }],
    entry_id: "answer-1", timestamp: 5000, provenance: "model_output", derived_from: [],
  };
  const stats: SessionSnapshotEntry = {
    kind: "run_stats", entry_id: "run-stats:answer-1", timestamp: 6000,
    provenance: "legacy_unknown", derived_from: ["answer-1"],
    elapsed_ms: 5000, requests: 2, upload_tokens: 1500, output_tokens: 200,
  };
  for (const commitBeforeEnd of [true, false]) {
    const projector = createConsoleProjector();
    projector.append([{ eventId: "text", event: { event: "text_done", data: { text: "answer" } } }]);
    const commit = { eventId: "commit", event: { event: "session_entry_committed", data: { entry: answer } } } as const;
    const end = { eventId: "end", event: { event: "run_end", data: { result: "finished" } } } as const;
    const live = projector.append(commitBeforeEnd ? [commit, end] : [end, commit]);
    const history = projectSessionHistoryEntries([answer, stats], null);
    for (const mode of ["normal", "overview"] as const) {
      const lines = projectConsoleLines(mergeCommittedHistoryLines(history, live.lines), mode);
      assertEquals(lines.map((line) => line.kind), ["assistant", "run_stats"]);
      assertEquals(lines[1].body, "5s ・2 reqs ↑1.5k/↓200");
      assertEquals(projectConsoleLines(history, mode)[1].body, lines[1].body);
    }
  }
});

function workerState(status: WorkerStatus): WorkerStateSnapshot {
  return {
    flow: { kind: "none" }, state_sequence: 0, last_command_id: 0,
    state: status === "idle" ? { kind: "idle" } : {
      kind: "busy",
      state: {
        kind: "run",
        state: status === "paused" ? "paused" : "running",
      },
    },
  };
}

function assert(condition: unknown, message: string): asserts condition {
  if (!condition) {
    throw new Error(message);
  }
}

function assertEquals<T>(actual: T, expected: T): void {
  const actualJson = JSON.stringify(actual);
  const expectedJson = JSON.stringify(expected);
  if (actualJson !== expectedJson) {
    throw new Error(`Expected ${expectedJson}, got ${actualJson}`);
  }
}

function consoleLine(id: string, kind: ConsoleLine["kind"]): ConsoleLine {
  return {
    id,
    kind,
    title: kind,
    body: id,
    source: "event",
  };
}

function canonicalSession(logEntries: unknown[]): Event extends {
  event: "snapshot";
  data: infer D;
} ? D extends { session: infer S } ? S : never
  : never {
  const entries: Record<string, unknown>[] = [];
  let sequence = 0;
  const itemEntry = (item: Record<string, unknown>) => {
    const kind = item["kind"];
    if (kind === "reasoning" || item["role"] === "system") return;
    entries.push({
      entry_id: `legacy-test-${sequence++}`,
      provenance: "legacy_unknown",
      ...item,
    });
  };
  for (const raw of logEntries) {
    if (!raw || typeof raw !== "object" || Array.isArray(raw)) continue;
    const entry = raw as Record<string, unknown>;
    switch (entry["kind"]) {
      case "segment_start":
      case "annotated_segment_start":
        entries.length = 0;
        for (
          const history of Array.isArray(entry["history"])
            ? entry["history"]
            : []
        ) {
          const value = history as Record<string, unknown>;
          itemEntry(
            (value["item"] as Record<string, unknown> | undefined) ?? value,
          );
        }
        break;
      case "user_input":
      case "annotated_user_input":
        entries.push({
          entry_id: `legacy-test-${sequence++}`,
          provenance: "legacy_unknown",
          kind: "user_input",
          segments: entry["segments"] ?? [],
        });
        break;
      case "assistant_item":
      case "tool_result":
      case "annotated_assistant_item":
      case "annotated_tool_result": {
        const annotated = entry["entry"] as Record<string, unknown> | undefined;
        itemEntry(
          (annotated?.["item"] as Record<string, unknown> | undefined) ??
            (entry["item"] as Record<string, unknown>),
        );
        break;
      }
      case "system_item":
      case "annotated_system_item": {
        const annotated = entry["entry"] as Record<string, unknown> | undefined;
        const item =
          (annotated?.["item"] as Record<string, unknown> | undefined) ??
            (entry["item"] as Record<string, unknown>);
        entries.push({
          entry_id: `legacy-test-${sequence++}`,
          provenance: "legacy_unknown",
          kind: "system_item",
          item_kind: item?.["kind"] ?? "system_item",
          content: item?.["body"] ?? item?.["message"] ?? "",
          data: item,
        });
        break;
      }
      case "run_yielded":
      case "run_resumed":
      case "run_cancelled":
        entries.push({
          entry_id: `legacy-test-${sequence++}`,
          provenance: "legacy_unknown",
          ...entry,
        });
        break;
      case "run_errored":
        entries.push({
          entry_id: `legacy-test-${sequence++}`,
          provenance: "legacy_unknown",
          kind: "run_error",
          message: entry["message"] ?? "Worker run failed.",
          failure: entry["failure"],
        });
        break;
    }
  }
  return { entries } as never;
}

function snapshotEvent(cwd: string, entries: unknown[] = []): Event {
  return {
    event: "snapshot",
    data: {
      session: canonicalSession(entries),
      greeting: {
        worker_name: "Worker",
        cwd,
        provider: "provider",
        model: "model",
        scope_summary: "bounded",
        tools: [],
        context_window: 100,
        context_tokens: 20,
      },
      state: workerState("idle"),
      in_flight: { blocks: [] },
    },
  };
}

type SnapshotEvent = Extract<Event, { event: "snapshot" }>;

function snapshotWithInFlight(
  blocks: InFlightBlock[],
  entries: unknown[] = [],
): SnapshotEvent {
  const snapshot = snapshotEvent("/repo", entries) as SnapshotEvent;
  snapshot.data.in_flight = { blocks };
  return snapshot;
}

function semanticOutput(lines: readonly ConsoleLine[]) {
  return lines.map((line) => ({
    kind: line.kind,
    title: line.title,
    body: line.body,
    streaming: line.streaming,
    entryId: line.entryId,
    toolCall: line.toolCall
      ? {
        id: line.toolCall.id,
        name: line.toolCall.name,
        argsStream: line.toolCall.argsStream,
        arguments: line.toolCall.arguments,
        state: line.toolCall.state,
        summary: line.toolCall.summary,
        output: line.toolCall.output,
        isError: line.toolCall.isError,
      }
      : undefined,
  }));
}

Deno.test("snapshot and usage keep current context separate from run traffic", () => {
  const snapshot = snapshotEvent("/repo") as SnapshotEvent;
  snapshot.data.greeting.model = "gpt-6-astra";
  snapshot.data.greeting.reasoning = { kind: "effort", effort: "high" };
  snapshot.data.greeting.context_window = 272_000;
  snapshot.data.greeting.context_tokens = 1;
  snapshot.data.greeting.context_usage = { tokens: 142_000, source: "estimated" };
  const projection = projectConsole([
    { eventId: "snapshot", event: snapshot, observedAtMs: 1 },
    { eventId: "usage", event: { event: "usage", data: {
      input_tokens: 150_000,
      cache_read_input_tokens: 140_000,
      output_tokens: 2_000,
    } }, observedAtMs: 2 },
    { eventId: "context", event: { event: "context_usage", data: {
      usage: { tokens: 158_000, source: "estimated" },
    } }, observedAtMs: 3 },
  ]);

  assertEquals(projection.workerMetadata, {
    model: "gpt-6-astra",
    reasoning: { kind: "effort", effort: "high" },
    contextWindow: 272_000,
    contextTokens: 158_000,
    contextSource: "estimated",
  });
  assertEquals(projection.runActivity.uploadTokens, 10_000);
  assertEquals(projection.runActivity.outputTokens, 2_000);
});

Deno.test("snapshot metadata supports budget reasoning and legacy context fallback", () => {
  const snapshot = snapshotEvent("/repo") as SnapshotEvent;
  snapshot.data.greeting.reasoning = { kind: "budget_tokens", budget_tokens: 16_384 };
  delete snapshot.data.greeting.context_usage;
  const projection = projectConsole([{ eventId: "snapshot", event: snapshot }]);

  assertEquals(projection.workerMetadata, {
    model: "model",
    reasoning: { kind: "budget_tokens", budget_tokens: 16_384 },
    contextWindow: 100,
    contextTokens: 20,
    contextSource: "estimated",
  });
});

Deno.test("unknown and destructive boundaries never fabricate context percentages", () => {
  const retained = snapshotEvent("") as SnapshotEvent;
  retained.data.greeting.model = "";
  retained.data.greeting.context_window = 0;
  retained.data.greeting.context_tokens = 0;
  delete retained.data.greeting.context_usage;
  let projection = projectConsole([{ eventId: "retained", event: retained }]);
  assertEquals(projection.workerMetadata, {
    model: null,
    reasoning: null,
    contextWindow: null,
    contextTokens: null,
    contextSource: null,
  });

  const live = snapshotEvent("/repo") as SnapshotEvent;
  live.data.greeting.context_usage = { tokens: 20, source: "measured" };
  projection = projectConsole([
    { eventId: "live", event: live },
    { eventId: "rewind", event: { event: "rewind_applied", data: {
      session: canonicalSession([]),
      input: [],
      summary: { truncated_to_entries: 0, discarded_entries: 1, tool_side_effect_warning: false },
    } } },
  ]);
  assertEquals(projection.workerMetadata?.contextTokens, null);
  assertEquals(projection.workerMetadata?.contextSource, null);

  projection = projectConsole([
    { eventId: "live", event: live },
    { eventId: "rewind", event: { event: "rewind_applied", data: {
      session: canonicalSession([]),
      input: [],
      summary: { truncated_to_entries: 0, discarded_entries: 1, tool_side_effect_warning: false },
    } } },
    { eventId: "post-rewind-context", event: { event: "context_usage", data: {
      usage: { tokens: 12, source: "estimated" },
    } } },
  ]);
  assertEquals(projection.workerMetadata?.contextTokens, 12);
  assertEquals(projection.workerMetadata?.contextSource, "estimated");
});

Deno.test("large paste segments project compact artifact metadata", () => {
  const body = "secret pasted body";
  const text = segmentsToText([{
    kind: "paste_artifact",
    artifact: {
      artifact_id: "019ca7c8-57b6-7f05-8edf-524147aba7b2",
      created_at_ms: 1_700_000_000_000,
      media_type: "text_plain_utf8",
      availability: "available",
      byte_len: 65536,
      char_count: 65530,
      line_count: 200,
      sha256: "a".repeat(64),
      source_entry_id: "entry-1",
    },
  }]);
  assert(
    text.includes("019ca7c8-57b6-7f05-8edf-524147aba7b2"),
    "artifact id is visible",
  );
  assert(text.includes("65536 bytes"), "bounded size metadata is visible");
  assert(text.includes("text_plain_utf8"), "media type is visible");
  assert(text.includes("available"), "availability is visible");
  assert(text.includes("1700000000000"), "creation time is visible");
  assert(!text.includes(body), "artifact body is not projected");
});

Deno.test("uploaded files project bounded metadata without client paths or bytes", () => {
  const text = segmentsToText([{
    kind: "uploaded_file",
    file: {
      artifact_id: "019ca7c8-57b6-7f05-8edf-524147aba7b3",
      file_name: "report.pdf",
      media_type: "application/pdf",
      created_at_ms: 1_700_000_000_000,
      availability: "available",
      byte_len: 4096,
      sha256: "b".repeat(64),
      source_entry_id: "entry-2",
    },
  }]);
  assert(text.includes("report.pdf"), "display name is visible");
  assert(text.includes("application/pdf"), "media type is visible");
  assert(text.includes("4096 bytes"), "bounded size is visible");
  assert(!text.includes("/home/user"), "client path is not projected");
});

Deno.test("console routing projects live errors but not completion replies", () => {
  const errorEvent = {
    event: "error",
    data: { code: "provider_error", message: "provider unavailable" },
  } satisfies Event;
  const completionEvent = {
    event: "completions",
    data: { kind: "file", prefix: "", entries: [] },
  } satisfies Event;

  assert(
    isConsoleProjectionEvent(errorEvent),
    "live errors must reach the timeline projector",
  );
  assert(
    !isConsoleProjectionEvent(completionEvent),
    "completion replies should remain control-only events",
  );
});

Deno.test("Worker state events replace state while acknowledgement replay does not", () => {
  const projector = createConsoleProjector();
  const running: WorkerStateSnapshot = {
    flow: { kind: "none" }, state_sequence: 0, last_command_id: 2,
    state: { kind: "busy", state: { kind: "run", state: "running" } },
  };
  const freshIdle: WorkerStateSnapshot = {
    flow: { kind: "none" }, state_sequence: 0, last_command_id: 0,
    state: { kind: "idle" },
  };
  const paused: WorkerStateSnapshot = {
    flow: { kind: "none" }, state_sequence: 0, last_command_id: 3,
    state: { kind: "busy", state: { kind: "run", state: "paused" } },
  };
  let projection = projector.append([
    {
      eventId: "running",
      event: { event: "worker_state", data: { snapshot: running } },
    },
    {
      eventId: "fresh-idle",
      event: { event: "worker_state", data: { snapshot: freshIdle } },
    },
    {
      eventId: "pause-ack",
      event: {
        event: "command_acknowledged",
        data: {
          acknowledgement: {
            command_id: 3,
            command: "pause",
            disposition: "accepted",
            state: paused,
          },
        },
      },
    },
  ]);
  assertEquals(projection.workerState, freshIdle);
  assertEquals(projection.status, "idle");
  for (const command of ["cancel", "compact"] as const) {
    projection = projector.append([{ eventId: `new-run-${command}`, event: { event: "worker_state", data: { snapshot: running } } },
      { eventId: `replay-${command}`, event: { event: "command_acknowledged", data: { acknowledgement: { command_id: 1, command, disposition: "accepted", state: paused } } } }]);
    assertEquals(projection.workerState, running);
    assertEquals(projection.status, "running");
  }

  projection = projector.append([{
    eventId: "replacement",
    event: {
      event: "worker_state",
      data: { snapshot: freshIdle },
    },
  }]);
  assertEquals(projection.workerState, freshIdle);
  assertEquals(projection.status, "idle");
  assert(
    !projection.lines.some((line) =>
      line.eventId?.includes("worker-state-conflict")
    ),
    "full snapshots must not be rejected by a client-side version comparison",
  );
});

Deno.test("durable compaction failure reconciles live alert and error in both views", () => {
  const message = "mid-run compaction failed: summary unavailable";
  const transition = (
    entryId: string,
    data: Record<string, unknown>,
  ): Event => ({
    event: "session_entry_committed",
    data: {
      entry: {
        entry_id: entryId,
        timestamp: 10,
        provenance: "legacy_unknown",
        ...data,
      },
    },
  } as Event);
  const projection = projectConsole([
    {
      eventId: "yielded",
      event: transition("yielded-entry", {
        kind: "run_yielded",
        reason: "compaction",
        active_run_turn_count: 2,
      }),
    },
    {
      eventId: "alert",
      event: {
        event: "alert",
        data: {
          level: "error",
          source: "compactor",
          message,
          timestamp_ms: 10,
        },
      },
    },
    {
      eventId: "controller-error",
      event: {
        event: "error",
        data: { code: "internal", message: "summary unavailable" },
      },
    },
    {
      eventId: "failed",
      event: transition("failed-entry", {
        kind: "run_error",
        message,
        failure: "compaction",
      }),
    },
  ]);

  const errors = projection.lines.filter((line) => line.kind === "error");
  assertEquals(errors.length, 1);
  assertEquals(errors[0].title, "Compaction failed");
  assertEquals(errors[0].body, message);
  assertEquals(errors[0].entryId, "failed-entry");
  assertEquals(projectConsoleLines(projection.lines, "normal"), errors);
  assertEquals(projectConsoleLines(projection.lines, "overview"), errors);

  const history = projectSessionHistoryEntries([{
    entry_id: "failed-entry",
    timestamp: 10,
    provenance: "legacy_unknown",
    kind: "run_error",
    message,
    failure: "compaction",
  }], null);
  const merged = mergeCommittedHistoryLines(history, projection.lines);
  assertEquals(merged.filter((line) => line.kind === "error").length, 1);
  assertEquals(merged.find((line) => line.kind === "error")?.entryId, "failed-entry");
});

Deno.test("reapplying one committed run_error entry is idempotent in both views", () => {
  const committed = (eventId: string): ConsoleEventInput => ({
    eventId,
    event: {
      event: "session_entry_committed",
      data: {
        entry: {
          entry_id: "same-run-error",
          timestamp: 10,
          provenance: "legacy_unknown",
          kind: "run_error",
          message: "mid-run compaction failed: summary unavailable",
          failure: "compaction",
        },
      },
    },
  });

  const projection = projectConsole([
    committed("live-delivery"),
    committed("snapshot-replay"),
  ]);
  const errors = projection.lines.filter((line) => line.kind === "error");
  assertEquals(errors.length, 1);
  assertEquals(errors[0].entryId, "same-run-error");
  assertEquals(projectConsoleLines(projection.lines, "normal").length, 1);
  assertEquals(projectConsoleLines(projection.lines, "overview").length, 1);
});

Deno.test("snapshot restores compaction terminal without reviving transition progress", () => {
  const projection = projectConsole([{
    eventId: "snapshot",
    event: snapshotEvent("/repo", [
      {
        kind: "run_yielded",
        timestamp: 1,
        reason: "compaction",
        active_run_turn_count: 2,
      },
      {
        kind: "run_resumed",
        timestamp: 2,
        source: "compaction",
        active_run_turn_count: 2,
      },
      {
        kind: "run_errored",
        timestamp: 3,
        interrupted: false,
        message: "mid-run compaction failed: summary unavailable",
        failure: "compaction",
      },
    ]),
  }]);

  assertEquals(projection.compaction, null);
  assertEquals(projection.lines.length, 1);
  assertEquals(projection.lines[0].title, "Compaction failed");
  assertEquals(projection.lines[0].kind, "error");
});

Deno.test("intentional cancellation stays non-error in live and snapshot projections", () => {
  const live = projectConsole([
    {
      eventId: "cancelled-terminal",
      event: {
        event: "session_entry_committed",
        data: {
          entry: {
            entry_id: "cancelled-entry",
            timestamp: 10,
            provenance: "legacy_unknown",
            kind: "run_cancelled",
          },
        },
      } as Event,
    },
    {
      eventId: "cancelled-run-end",
      event: {
        event: "run_end",
        data: { result: "cancelled" },
      } as Event,
    },
  ]);
  assertEquals(live.lines.some((line) => line.kind === "error"), false);

  const restored = projectConsole([{
    eventId: "snapshot",
    event: snapshotEvent("/repo", [{
      kind: "run_cancelled",
      timestamp: 10,
    }]),
  }]);
  assertEquals(restored.lines.some((line) => line.kind === "error"), false);
  assertEquals(restored.compaction, null);
});

Deno.test("snapshot replaces a live error with one durable run_errored row", () => {
  const projector = createConsoleProjector();
  let projection = projector.append([
    {
      eventId: "live-error",
      event: {
        event: "error",
        data: { code: "provider_error", message: "provider unavailable" },
      } satisfies Event,
    },
    {
      eventId: "idle-after-error",
      event: {
        event: "worker_state",
        data: { snapshot: workerState("idle") },
      } satisfies Event,
    },
  ]);

  assertEquals(projection.status, "idle");
  const liveErrors = projection.lines.filter((line) => line.kind === "error");
  assertEquals(liveErrors.length, 1);
  assertEquals(liveErrors[0].title, "error · provider_error");
  assertEquals(liveErrors[0].body, "provider unavailable");

  projection = projector.append([{
    eventId: "reconnected-snapshot",
    event: snapshotEvent("/repo", [{
      kind: "run_errored",
      ts: 3,
      interrupted: false,
      message: "provider unavailable",
    }]),
  }]);

  const errors = projection.lines.filter((line) => line.kind === "error");
  assertEquals(errors.length, 1);
  assertEquals(errors[0].title, "Run error");
  assertEquals(errors[0].body, "provider unavailable");
  assertEquals(errors[0].error, true);
});

Deno.test("segment rotation retains a live error beside the real SegmentStart history", () => {
  const projector = createConsoleProjector();
  const projection = projector.append([
    {
      eventId: "live-error",
      event: {
        event: "error",
        data: { code: "provider_error", message: "provider unavailable" },
      } satisfies Event,
    },
    {
      eventId: "segment-rotated",
      event: {
        event: "segment_rotated",
        data: {
          session: canonicalSession([{
            kind: "segment_start",
            ts: 5,
            session_id: "session-1",
            system_prompt: null,
            config: {},
            history: [{
              kind: "message",
              role: "user",
              content: [{ kind: "text", text: "retained conversation" }],
            }],
          }]),
        },
      } satisfies Event,
    },
  ]);

  const errors = projection.lines.filter((line) => line.kind === "error");
  assertEquals(errors.length, 1);
  assertEquals(errors[0].title, "error · provider_error");
  assertEquals(errors[0].body, "provider unavailable");
  assert(
    projection.lines.some((line) => line.body === "retained conversation"),
    "SegmentStart history should still seed the rotated projection",
  );
});

Deno.test("reload snapshot projects provenance-annotated history entries", () => {
  const metadata = {
    entry_id: "history-entry-1",
    origin: {
      kind: "model_output",
      worker: {
        workspace_id: "workspace-secret",
        runtime_id: "runtime-secret",
        worker_id: "worker-secret",
      },
    },
  };
  const annotated = (item: unknown) => ({ item, metadata });
  const projection = projectConsole([{
    eventId: "annotated-reload",
    event: snapshotEvent("/repo", [
      {
        kind: "annotated_segment_start",
        ts: 1,
        session_id: "session-1",
        system_prompt: null,
        config: {},
        history: [annotated({
          kind: "message",
          role: "assistant",
          content: [{ kind: "text", text: "older committed reply" }],
        })],
      },
      {
        kind: "annotated_user_input",
        ts: 2,
        segments: [{ kind: "text", content: "latest user message" }],
        history: [annotated({
          kind: "message",
          role: "user",
          content: [{ kind: "text", text: "latest user message" }],
        })],
      },
      {
        kind: "annotated_assistant_item",
        ts: 3,
        entry: annotated({
          kind: "message",
          role: "assistant",
          content: [{ kind: "text", text: "latest committed reply" }],
        }),
      },
      {
        kind: "annotated_assistant_item",
        ts: 4,
        entry: annotated({
          kind: "tool_call",
          call_id: "annotated-call",
          name: "Read",
          arguments: '{"file_path":"/repo/a.md"}',
        }),
      },
      {
        kind: "annotated_tool_result",
        ts: 5,
        entry: annotated({
          kind: "tool_result",
          call_id: "annotated-call",
          summary: "Read 1 line from /repo/a.md",
          content: "1→content",
          is_error: false,
        }),
      },
      {
        kind: "annotated_system_item",
        ts: 6,
        entry: annotated({
          kind: "notification",
          message: "Worker completed",
        }),
      },
    ]),
  }]);

  assertEquals(
    projection.lines.map((line) =>
      `${line.kind}:${line.toolCallLabel ?? line.body}`
    ),
    [
      "assistant:older committed reply",
      "user:latest user message",
      "assistant:latest committed reply",
      "tool:Read(1 file)",
      "system:Worker completed",
    ],
  );
  const visible = JSON.stringify(projection.lines);
  assert(
    !visible.includes("workspace-secret"),
    "history metadata must not enter Console rows",
  );
  assert(
    !visible.includes("runtime-secret"),
    "history origin must remain non-visible metadata",
  );
});

Deno.test("workerConsoleHref uses logical Worker resource authority", () => {
  assert(
    workerConsoleHref("workspace-1", {
      resource_key: "W-123",
      display_name: "Worker One",
    }) === "/w/workspace-1/workers/W-123-worker-one/console",
    "href should contain the canonical logical Worker reference",
  );
});

Deno.test("projectConsole projects visible protocol rows", () => {
  const projection = projectConsole([
    {
      eventId: "10",
      event: {
        event: "user_message",
        data: { segments: [{ kind: "text", content: "input" }] },
      } satisfies Event,
    },
    {
      eventId: "11",
      event: {
        event: "text_delta",
        data: { text: "stream" },
      } satisfies Event,
    },
    {
      eventId: "12",
      event: {
        event: "thinking_done",
        data: { text: "reasoning" },
      } satisfies Event,
    },
    {
      eventId: "13",
      event: {
        event: "tool_result",
        data: {
          id: "tool-1",
          summary: "read file",
          output: "content",
          is_error: false,
        },
      } satisfies Event,
    },
    {
      eventId: "14",
      event: {
        event: "usage",
        data: { input_tokens: 12, output_tokens: 5 },
      } satisfies Event,
    },
    {
      eventId: "15",
      event: {
        event: "error",
        data: { code: "invalid_request", message: "bad frame" },
      } satisfies Event,
    },
  ]);

  assert(
    projection.lines.some((line) =>
      line.source === "event" && line.kind === "user"
    ),
    "user protocol row expected",
  );
  assert(
    projection.lines.some((line) =>
      line.source === "event" && line.kind === "assistant"
    ),
    "assistant protocol row expected",
  );
  assert(
    projection.lines.some((line) => line.kind === "thinking"),
    "thinking event row expected",
  );
  assert(
    projection.lines.some((line) => line.kind === "tool"),
    "tool event row expected",
  );
  assert(
    !projection.lines.some((line) => line.kind === "usage"),
    "usage should update the summary without rendering a console row",
  );
  assert(
    projection.lines.some((line) => line.kind === "error" && line.error),
    "error event row expected",
  );
  assert(
    projection.usage === "input 12 · output 5 · cache unknown",
    "usage summary should be retained",
  );
});

Deno.test("projectConsole groups tool call lifecycle into one Call block", () => {
  const projection = projectConsole([
    {
      eventId: "40",
      event: {
        event: "tool_call_start",
        data: { id: "call-1", name: "Bash" },
      } satisfies Event,
    },
    {
      eventId: "41",
      event: {
        event: "tool_call_args_delta",
        data: { id: "call-1", json: '{"command":"pw' },
      } satisfies Event,
    },
    {
      eventId: "42",
      event: {
        event: "tool_call_args_delta",
        data: { id: "call-1", json: 'd"}' },
      } satisfies Event,
    },
    {
      eventId: "43",
      event: {
        event: "tool_call_done",
        data: { id: "call-1", name: "Bash", arguments: '{"command":"pwd"}' },
      } satisfies Event,
    },
    {
      eventId: "44",
      event: {
        event: "tool_result",
        data: {
          id: "call-1",
          summary: "command completed",
          output:
            "/repo\nline2\nline3\nline4\nline5\nline6\nline7\nline8\nline9\nline10\nline11\nline12",
          is_error: false,
        },
      } satisfies Event,
    },
  ]);

  const toolLines = projection.lines.filter((line) => line.kind === "tool");
  assertEquals(toolLines.length, 1);
  assertEquals(toolLines[0].title, "Call · Bash");
  assert(
    !toolLines[0].streaming,
    "completed tool call should not remain streaming",
  );
  assertEquals(toolLines[0].toolCallLabel, "Bash($ pwd)");
  assertEquals(toolLines[0].toolStatus, "done");
  assert(
    toolLines[0].body.includes("/repo"),
    "tool result should be folded into the Call block",
  );
  assert(
    toolLines[0].body.includes("line9"),
    "Bash preview should include the ninth output line",
  );
  assert(
    !toolLines[0].body.includes("line10") &&
      toolLines[0].body.includes("… +3 more lines"),
    "Bash preview should retain its line cap",
  );
  assert(
    toolLines[0].expandedBody?.includes("line12") === true &&
      !toolLines[0].expandedBody?.includes("more lines"),
    "Bash detail should show every returned output line",
  );
  assert(
    toolLines[0].detail?.includes("id: call-1"),
    "call id should remain in detail",
  );
});

Deno.test("projectConsole streams distinct Bash stdout and stderr through terminal status", () => {
  const projection = projectConsole([
    {
      eventId: "command-tool",
      event: {
        event: "tool_call_done",
        data: {
          id: "bash-stream",
          name: "Bash",
          arguments: JSON.stringify({ command: "long-command" }),
        },
      } satisfies Event,
    },
    {
      eventId: "command-started",
      event: {
        event: "command",
        data: {
          event: {
            kind: "started",
            command_id: "command-1",
            tool_call_id: "bash-stream",
            observed_at_ms: 1000,
          },
        },
      } satisfies Event,
    },
    {
      eventId: "command-stdout",
      event: {
        event: "command",
        data: {
          event: {
            kind: "output",
            command_id: "command-1",
            stream: "stdout",
            start_offset: 0,
            end_offset: 6,
            content: "ready\n",
            observed_at_ms: 1100,
          },
        },
      } satisfies Event,
    },
    {
      eventId: "command-stderr",
      event: {
        event: "command",
        data: {
          event: {
            kind: "output",
            command_id: "command-1",
            stream: "stderr",
            start_offset: 0,
            end_offset: 5,
            content: "warn\n",
            observed_at_ms: 1200,
          },
        },
      } satisfies Event,
    },
    {
      eventId: "command-terminal",
      event: {
        event: "command",
        data: {
          event: {
            kind: "terminal",
            command_id: "command-1",
            status: "failed",
            exit_code: 7,
            stdout_end_offset: 6,
            stderr_end_offset: 5,
            observed_at_ms: 1300,
          },
        },
      } satisfies Event,
    },
  ]);

  const [line] = projection.lines.filter((line) => line.kind === "tool");
  assertEquals(line.toolCallLabel, "Bash($ long-command)");
  assertEquals(line.toolStatus, "failed (exit 7)");
  assert(!line.body.includes("elapsed"), line.body);
  assert(!line.body.includes("stdout:"), line.body);
  assert(line.body.includes("ready\n"), line.body);
  assert(line.body.includes("stderr:\nwarn\n"), line.body);
  assert(line.detail?.includes("command: elapsed 300ms"), line.detail ?? "");
  assertEquals(line.streaming, false);
  assertEquals(line.error, true);
});

Deno.test("projectConsole reports command telemetry without its tool call", () => {
  const projection = projectConsole([
    {
      eventId: "command-only-started",
      event: {
        event: "command",
        data: {
          event: {
            kind: "started",
            command_id: "command-only-1",
            tool_call_id: "command-only-call",
            observed_at_ms: 1000,
          },
        },
      } satisfies Event,
    },
    {
      eventId: "command-only-output",
      event: {
        event: "command",
        data: {
          event: {
            kind: "output",
            command_id: "command-only-1",
            stream: "stdout",
            start_offset: 0,
            end_offset: 6,
            content: "ready\n",
            observed_at_ms: 1100,
          },
        },
      } satisfies Event,
    },
    {
      eventId: "command-only-terminal",
      event: {
        event: "command",
        data: {
          event: {
            kind: "terminal",
            command_id: "command-only-1",
            status: "completed",
            exit_code: 0,
            stdout_end_offset: 6,
            stderr_end_offset: 0,
            observed_at_ms: 1200,
          },
        },
      } satisfies Event,
    },
  ]);

  const toolLines = projection.lines.filter((line) => line.kind === "tool");
  assertEquals(toolLines.length, 0);
  const errorLines = projection.lines.filter((line) => line.kind === "error");
  assertEquals(errorLines.length, 1);
  assertEquals(
    errorLines[0].id,
    "command-correlation-error-command-only-1",
  );
  assertEquals(errorLines[0].title, "Command telemetry error");
  assertEquals(
    errorLines[0].body,
    "Command started telemetry for `command-only-1` could not be correlated with tool call `command-only-call`.",
  );
  assertEquals(errorLines[0].error, true);
});

Deno.test("snapshot reports command telemetry without a tool call id", () => {
  const snapshot = snapshotEvent("/repo");
  if (snapshot.event !== "snapshot") {
    throw new Error("snapshot fixture expected");
  }
  snapshot.data.in_flight = {
    blocks: [],
    commands: [{
      command_id: "command-without-call",
      tool_call_id: null,
      status: "running",
      started_at_ms: 1000,
      observed_at_ms: 1000,
      last_output_at_ms: null,
      stdout: {
        start_offset: 0,
        end_offset: 0,
        content: "",
        truncated: false,
      },
      stderr: {
        start_offset: 0,
        end_offset: 0,
        content: "",
        truncated: false,
      },
      exit_code: null,
    }],
  };

  const projection = projectConsole([{
    eventId: "snapshot-command-error",
    event: snapshot,
  }]);

  assertEquals(
    projection.lines.filter((line) => line.kind === "tool").length,
    0,
  );
  const errorLines = projection.lines.filter((line) => line.kind === "error");
  assertEquals(errorLines.length, 1);
  assertEquals(
    errorLines[0].body,
    "Command snapshot telemetry for `command-without-call` could not be correlated with a tool call.",
  );
});

Deno.test("snapshot restores bounded in-flight Bash command output", () => {
  const snapshot = snapshotEvent("/repo");
  if (snapshot.event !== "snapshot") {
    throw new Error("snapshot fixture expected");
  }
  snapshot.data.state = workerState("running");
  snapshot.data.in_flight = {
    blocks: [{
      kind: "tool_call",
      id: "bash-snapshot",
      name: "Bash",
      args: JSON.stringify({ command: "slow" }),
      state: "done",
    }],
    commands: [{
      command_id: "command-2",
      tool_call_id: "bash-snapshot",
      status: "running",
      started_at_ms: 1000,
      observed_at_ms: 1250,
      last_output_at_ms: 1200,
      stdout: {
        start_offset: 1024,
        end_offset: 1031,
        content: "tail\n",
        truncated: true,
      },
      stderr: { start_offset: 0, end_offset: 0, content: "", truncated: false },
      exit_code: null,
    }],
  };

  const projection = projectConsole([{
    eventId: "snapshot-command",
    event: snapshot,
  }]);
  const [line] = projection.lines.filter((line) => line.kind === "tool");
  assertEquals(line.toolCallLabel, "Bash($ slow)");
  assertEquals(line.toolStatus, "running…");
  assert(!line.body.includes("elapsed"), line.body);
  assert(!line.body.includes("stdout:"), line.body);
  assert(line.body.includes("[… earlier stdout omitted]\ntail\n"), line.body);
  assert(
    line.detail?.includes("command: elapsed 250ms · last output at +200ms"),
    line.detail ?? "",
  );
  assertEquals(line.streaming, true);
});

Deno.test("projectConsole caps default preview but keeps complete detail body", () => {
  const projection = projectConsole([
    {
      eventId: "70",
      event: {
        event: "tool_call_done",
        data: {
          id: "custom-1",
          name: "CustomTool",
          arguments: JSON.stringify({
            first: "one",
            second: "two",
            third: "three",
            fourth: "four",
          }),
        },
      } satisfies Event,
    },
    {
      eventId: "71",
      event: {
        event: "tool_result",
        data: {
          id: "custom-1",
          summary: "custom completed",
          output: "out1\nout2\nout3\nout4\nout5",
          is_error: false,
        },
      } satisfies Event,
    },
  ]);

  const [line] = projection.lines.filter((line) => line.kind === "tool");
  assertEquals(line.title, "Call · CustomTool");
  assertEquals(
    line.toolCallLabel,
    'CustomTool("first":"one","second":"two","third":"three","fourth":"four")',
  );
  assertEquals(line.toolStatus, "done");
  assertEquals(line.body.split("\n").length, 3);
  assert(
    line.body.includes("out1") && line.body.includes("… +3 more lines"),
    "normal display should retain the capped response preview",
  );
  assert(
    !line.body.includes("first"),
    "request arguments should stay in the Call signature and detail",
  );
  assert(
    line.detail?.includes("arguments:\nfirst: one") === true &&
      line.detail?.includes("fourth: four") === true,
    "detail metadata should render complete request arguments as YAML",
  );
  assert(
    line.expandedBody?.includes("out5") === true &&
      !line.expandedBody?.includes("more lines"),
    "detail body should contain the complete result",
  );
});

Deno.test("projectConsole renders JSON tool responses as YAML", () => {
  const projection = projectConsole([
    {
      eventId: "json-call",
      event: {
        event: "tool_call_done",
        data: {
          id: "json-tool",
          name: "CustomTool",
          arguments: "{}",
        },
      } satisfies Event,
    },
    {
      eventId: "json-result",
      event: {
        event: "tool_result",
        data: {
          id: "json-tool",
          summary: "json completed",
          output: JSON.stringify({
            status: "ok",
            items: [{ id: 1 }, { id: 2 }],
          }),
          is_error: false,
        },
      } satisfies Event,
    },
    {
      eventId: "invalid-json-call",
      event: {
        event: "tool_call_done",
        data: {
          id: "invalid-json-tool",
          name: "CustomTool",
          arguments: "{}",
        },
      } satisfies Event,
    },
    {
      eventId: "invalid-json-result",
      event: {
        event: "tool_result",
        data: {
          id: "invalid-json-tool",
          summary: "invalid json",
          output: '{"status": broken}',
          is_error: false,
        },
      } satisfies Event,
    },
  ]);

  const toolLines = projection.lines.filter((line) => line.kind === "tool");
  const jsonLine = toolLines.find((line) => line.id.includes("json-tool"));
  const invalidLine = toolLines.find((line) =>
    line.id.includes("invalid-json-tool")
  );
  assert(jsonLine, "JSON tool line should be projected");
  assert(invalidLine, "invalid JSON tool line should be projected");
  assert(
    jsonLine.expandedBody?.includes("status: ok") === true &&
      jsonLine.expandedBody?.includes("  - id: 2") === true,
    "detail body should serialize parsed JSON as YAML",
  );
  assert(
    jsonLine.body.includes("more lines"),
    "normal preview should cap the pretty-printed JSON",
  );
  assert(
    invalidLine.expandedBody?.includes('{"status": broken}') === true,
    "invalid JSON-looking output should remain unchanged",
  );
});

Deno.test("projectConsole caps Grep preview but keeps complete detail body", () => {
  const projection = projectConsole([
    {
      eventId: "72",
      event: {
        event: "tool_call_done",
        data: {
          id: "grep-1",
          name: "Grep",
          arguments: JSON.stringify({ pattern: "needle", path: "/repo" }),
        },
      } satisfies Event,
    },
    {
      eventId: "73",
      event: {
        event: "tool_result",
        data: {
          id: "grep-1",
          summary: "6 matches",
          output: "hit1\nhit2\nhit3\nhit4\nhit5\nhit6",
          is_error: false,
        },
      } satisfies Event,
    },
  ]);

  const [line] = projection.lines.filter((line) => line.kind === "tool");
  assertEquals(line.title, "Call · Grep");
  assertEquals(line.toolCallLabel, "Grep(needle)");
  assertEquals(line.toolStatus, "done");
  assert(line.body.includes("hit1"), "first result should be shown");
  assert(line.body.includes("hit5"), "fifth result should be shown");
  assert(
    !line.body.includes("hit6"),
    "normal preview should retain its result cap",
  );
  assert(
    line.body.includes("… +1 more results"),
    "preview should show the omitted result count",
  );
  assert(
    line.expandedBody?.includes("hit6") === true &&
      !line.expandedBody?.includes("more results"),
    "detail body should show every Grep result",
  );
});

Deno.test("projectConsole keeps Grep error detail in the body", () => {
  const message =
    "Tool execution failed: Invalid argument: path is outside allowed scope: /home/hare/.yoi/workdirs/0019f5bce74f1000000/checkout/ghq.local/github/openai/codex";
  const projection = projectConsole([
    {
      eventId: "74",
      event: {
        event: "tool_call_done",
        data: {
          id: "grep-error-1",
          name: "Grep",
          arguments: JSON.stringify({ pattern: "needle", path: "/outside" }),
        },
      } satisfies Event,
    },
    {
      eventId: "75",
      event: {
        event: "tool_result",
        data: {
          id: "grep-error-1",
          summary: message,
          output: message,
          is_error: true,
        },
      } satisfies Event,
    },
  ]);

  const [line] = projection.lines.filter((line) => line.kind === "tool");
  assertEquals(line.title, "Call · Grep");
  assertEquals(line.toolCallLabel, "Grep(needle)");
  assertEquals(line.toolStatus, "error");
  assert(
    line.body.includes(message),
    "error detail should remain visible in the body",
  );
  assert(
    !line.toolCallLabel?.includes(message),
    "error detail should not be repeated in the Call signature",
  );
});

Deno.test("projectConsole renders alert events", () => {
  const projection = projectConsole([
    {
      eventId: "alert-1",
      event: {
        event: "alert",
        data: {
          level: "warn",
          source: "compactor",
          message: "manual compaction skipped",
          timestamp_ms: 1,
        },
      } satisfies Event,
    },
    {
      eventId: "alert-2",
      event: {
        event: "alert",
        data: {
          level: "error",
          source: "engine",
          message: "provider failed",
          timestamp_ms: 2,
        },
      } satisfies Event,
    },
  ]);

  assertEquals(projection.lines.length, 2);
  assertEquals(projection.lines[0].kind, "status");
  assertEquals(projection.lines[0].title, "Alert · compactor");
  assertEquals(projection.lines[0].body, "manual compaction skipped");
  assertEquals(projection.lines[0].error, false);
  assertEquals(projection.lines[1].kind, "error");
  assertEquals(projection.lines[1].title, "Alert · engine");
  assertEquals(projection.lines[1].body, "provider failed");
  assertEquals(projection.lines[1].error, true);
});

Deno.test("legacy compaction lifecycle events are inert", () => {
  const running = {
    schema_version: 2,
    compaction_id: "compaction-1",

    internal_worker: null,
    state: "running",
    started_at_ms: 1_000,
    ended_at_ms: null,
    summary: null,
    error: null,
    new_segment_id: null,
  } as const;
  const projection = projectConsole([
    {
      eventId: "compact-start",
      event: {
        event: "compact_start",
        data: { lifecycle: running },
      } satisfies Event,
    },
    {
      eventId: "compact-done",
      event: {
        event: "compact_done",
        data: {
          lifecycle: {
            ...running,

            state: "done",
            ended_at_ms: 4_000,
            summary: "accepted summary",
            new_segment_id: "00000000-0000-0000-0000-000000000001",
          },
        },
      } satisfies Event,
    },
    {
      eventId: "compact-failed",
      event: {
        event: "compact_failed",
        data: {
          lifecycle: {
            ...running,

            state: "failed",
            ended_at_ms: 5_000,
            error: "legacy failure",
          },
        },
      } satisfies Event,
    },
  ]);

  assertEquals(projection.lines, []);
  assertEquals(projection.compaction, null);
});

Deno.test("snapshot restores running compaction without staged content", () => {
  const snapshot = snapshotEvent("/repo") as Extract<
    Event,
    { event: "snapshot" }
  >;
  snapshot.data.in_flight = {
    blocks: [],
    compaction: {
      phase: "summarizing",
      started_at_ms: 1_000,
      trigger: "manual",
    },
  };
  snapshot.data.internal_workers = [{
    worker: {
      session_id: "snapshot-compactor",
      name: "Compaction",
      parent_session_id: "parent-session",
      kind: { service: { kind: "compaction" } },
    },

    session: canonicalSession([]),
    status: "running",
    in_flight: {
      blocks: [{
        kind: "tool_call",
        id: "snapshot-read",
        name: "ReadEntry",
        args: JSON.stringify({ entry_ref: "E1" }),
        state: "pending",
      }],
    },
    internal_workers: [],
  }];

  const projection = projectConsole([{ eventId: "snapshot", event: snapshot }]);

  assertEquals(projection.lines.length, 1);
  assertEquals(projection.lines[0].id, "compaction-runtime");
  assertEquals(projection.lines[0].compaction?.phase, "summarizing");
  assertEquals(
    projection.lines[0].compaction?.internalWorkerSessionId,
    "snapshot-compactor",
  );
  assertEquals(projection.lines[0].compaction?.activity, [
    "ReadEntry — pending",
  ]);
  assertEquals(projection.compaction?.phase, "summarizing");
  assertEquals(projection.compaction?.trigger, "manual");
});

Deno.test("snapshot authoritatively clears and restores compaction progress", () => {
  const projector = createConsoleProjector();
  let projection = projector.append([{
    eventId: "live-progress",
    event: {
      event: "compaction_progress",
      data: {
        compaction: {
          phase: "summarizing",
          started_at_ms: 1_000,
          trigger: "manual",
        },
      },
    } satisfies Event,
  }]);
  assertEquals(projection.lines[0]?.id, "compaction-runtime");

  projection = projector.append([{
    eventId: "clear-snapshot",
    event: snapshotEvent("/repo"),
  }]);
  assertEquals(projection.compaction, null);
  assertEquals(projection.lines, []);

  const restore = snapshotEvent("/repo") as Extract<
    Event,
    { event: "snapshot" }
  >;
  restore.data.in_flight = {
    blocks: [],
    compaction: {
      phase: "committing",
      started_at_ms: 2_000,
      trigger: "request_threshold",
    },
  };
  projection = projector.append([{
    eventId: "restore-snapshot",
    event: restore,
  }]);
  assertEquals(projection.lines.length, 1);
  assertEquals(projection.lines[0].id, "compaction-runtime");
  assertEquals(projection.lines[0].compaction?.phase, "committing");
  assertEquals(projection.compaction?.started_at_ms, 2_000);
});

Deno.test("snapshot does not guess between multiple compaction services", () => {
  const snapshot = snapshotEvent("/repo") as Extract<
    Event,
    { event: "snapshot" }
  >;
  snapshot.data.in_flight = {
    blocks: [],
    compaction: {
      phase: "summarizing",
      started_at_ms: 1_000,
      trigger: "manual",
    },
  };
  snapshot.data.internal_workers = ["compactor-a", "compactor-b"].map(
    (sessionId) => ({
      worker: {
        session_id: sessionId,
        name: "Compaction",
        parent_session_id: "parent-session",
        kind: { service: { kind: "compaction" } },
      },

      session: canonicalSession([]),
      status: "running" as const,
      in_flight: {
        blocks: [{
          kind: "tool_call" as const,
          id: `read-${sessionId}`,
          name: "ReadEntry",
          args: "{}",
          state: "pending" as const,
        }],
      },
      internal_workers: [],
    }),
  );

  const projection = projectConsole([{ eventId: "snapshot", event: snapshot }]);

  assertEquals(projection.lines.length, 1);
  assertEquals(
    projection.lines[0].compaction?.internalWorkerSessionId,
    undefined,
  );
  assertEquals(projection.lines[0].compaction?.activity, []);
  assertEquals(consoleWorkerViews(projection).length, 1);
});

Deno.test("live compaction keeps its first service binding until terminal progress", () => {
  const workerA = {
    session_id: "compactor-a",
    name: "Compaction A",
    parent_session_id: "parent-session",
    kind: { service: { kind: "compaction" } },
  } as const;
  const workerB = {
    ...workerA,
    session_id: "compactor-b",
    name: "Compaction B",
  } as const;
  const projection = projectConsole([
    {
      eventId: "compaction-progress",
      event: {
        event: "compaction_progress",
        data: {
          compaction: {
            phase: "summarizing",
            started_at_ms: 1_000,
            trigger: "manual",
          },
        },
      } satisfies Event,
    },
    {
      eventId: "compactor-a-read",
      event: {
        event: "internal_worker",
        data: {
          worker: workerA,

          event: {
            event: "tool_call_start",
            data: { id: "read-a", name: "ReadEntry" },
          },
        },
      } satisfies Event,
    },
    {
      eventId: "compactor-b-search",
      event: {
        event: "internal_worker",
        data: {
          worker: workerB,

          event: {
            event: "tool_call_start",
            data: { id: "search-b", name: "SearchSessionEntries" },
          },
        },
      } satisfies Event,
    },
  ]);

  assertEquals(
    projection.lines[0].compaction?.internalWorkerSessionId,
    workerA.session_id,
  );
  assertEquals(projection.lines[0].compaction?.activity, [
    "ReadEntry — pending",
  ]);
});

Deno.test("compaction summary candidate stays private", () => {
  const worker = {
    session_id: "compactor-session",
    name: "Compaction",
    parent_session_id: "parent-session",
    kind: { service: { kind: "compaction" } },
  } as const;
  const projection = projectConsole([
    {
      eventId: "compaction-progress",
      event: {
        event: "compaction_progress",
        data: {
          compaction: {
            phase: "summarizing",
            started_at_ms: 1_000,
            trigger: "manual",
          },
        },
      } satisfies Event,
    },
    {
      eventId: "compaction-tool",
      event: {
        event: "internal_worker",
        data: {
          worker,

          event: {
            event: "tool_call_start",
            data: { id: "call-1", name: "write_summary" },
          },
        },
      } satisfies Event,
    },
    {
      eventId: "compaction-tool-done",
      event: {
        event: "internal_worker",
        data: {
          worker,

          event: {
            event: "tool_call_done",
            data: {
              id: "call-1",
              name: "write_summary",
              arguments: JSON.stringify({ text: "draft candidate" }),
            },
          },
        },
      } satisfies Event,
    },
  ]);

  assertEquals(projection.lines.length, 1);
  assertEquals(projection.lines[0].id, "compaction-runtime");
  assertEquals(projection.lines[0].compaction?.activity, [
    "write_summary — running",
  ]);
  assert(
    !JSON.stringify(projection.lines[0]).includes("draft candidate"),
    "uncommitted summary content is not projected into the parent Console",
  );
  assert(
    consoleWorkerViews(projection).length === 1,
    "service is not a selectable SubWorker pane",
  );
});

Deno.test("runtime compaction progress nests service activity and clears it", () => {
  const worker = {
    session_id: "runtime-compactor-session",
    name: "Compaction",
    parent_session_id: "parent-session",
    kind: { service: { kind: "compaction" } },
  } as const;
  const projector = createConsoleProjector();
  let projection = projector.append([{
    eventId: "compaction-progress",
    event: {
      event: "compaction_progress",
      data: {
        compaction: {
          phase: "summarizing",
          started_at_ms: 1_000,
          trigger: "request_threshold",
        },
      },
    } satisfies Event,
  }, {
    eventId: "compaction-read",
    event: {
      event: "internal_worker",
      data: {
        worker,

        event: {
          event: "tool_call_done",
          data: {
            id: "call-read",
            name: "ReadEntry",
            arguments: JSON.stringify({ entry_ref: "E1" }),
          },
        },
      },
    } satisfies Event,
  }, {
    eventId: "compaction-mark",
    event: {
      event: "internal_worker",
      data: {
        worker,

        event: {
          event: "tool_call_done",
          data: {
            id: "call-mark",
            name: "mark_read_required",
            arguments: JSON.stringify({ path: "src/lib.rs" }),
          },
        },
      },
    } satisfies Event,
  }]);

  assertEquals(projection.lines.length, 1);
  assertEquals(projection.lines[0].id, "compaction-runtime");
  assertEquals(
    projection.lines[0].compaction?.internalWorkerSessionId,
    worker.session_id,
  );
  assertEquals(projection.lines[0].compaction?.activity, [
    "ReadEntry — running",
    "mark_read_required — running",
  ]);
  assert(
    consoleWorkerViews(projection).length === 1,
    "service activity remains nested instead of becoming a selectable Worker view",
  );

  projection = projector.append([{
    eventId: "compaction-service-removed",
    event: {
      event: "internal_worker_removed",
      data: { worker },
    } satisfies Event,
  }]);
  assertEquals(projection.internalWorkers, []);
  assertEquals(projection.lines[0].compaction?.activity, [
    "ReadEntry — running",
    "mark_read_required — running",
  ]);

  projection = projector.append([{
    eventId: "compaction-clear",
    event: {
      event: "compaction_progress",
      data: { compaction: null },
    } satisfies Event,
  }]);
  assertEquals(projection.compaction, null);
  assertEquals(projection.lines, []);
});

Deno.test("snapshot excludes storage-only compaction extension records", () => {
  const projection = projectConsole([{
    eventId: "snapshot",
    observedAtMs: 9_000,
    event: snapshotEvent("/repo", [{
      kind: "extension",
      ts: 1,
      domain: "yoi.compaction",
      payload: {
        schema_version: 2,
        compaction_id: "compaction-orphaned",

        internal_worker: {
          session_id: "missing-service",
          name: "Compaction",
          parent_session_id: "parent",
          kind: { service: { kind: "compaction" } },
        },
        state: "running",
        started_at_ms: 1_000,
      },
    }]),
  }]);

  assertEquals(projection.lines.length, 0);
});

Deno.test("segment rotation preserves compaction progress in either event order", () => {
  const progress = {
    event: "compaction_progress",
    data: {
      compaction: {
        phase: "committing",
        started_at_ms: 1_000,
        trigger: "manual",
      },
    },
  } satisfies Event;
  const rotation = {
    event: "segment_rotated",
    data: { session: canonicalSession([]) },
  } satisfies Event;

  const progressThenRotation = projectConsole([
    { eventId: "progress-first", event: progress },
    { eventId: "rotation-second", event: rotation },
  ]);
  assertEquals(progressThenRotation.lines.length, 1);
  assertEquals(progressThenRotation.lines[0].id, "compaction-runtime");
  assertEquals(progressThenRotation.lines[0].compaction?.phase, "committing");

  const rotationThenProgress = projectConsole([
    { eventId: "rotation-first", event: rotation },
    { eventId: "progress-second", event: progress },
  ]);
  assertEquals(rotationThenProgress.lines.length, 1);
  assertEquals(rotationThenProgress.lines[0].id, "compaction-runtime");
  assertEquals(rotationThenProgress.lines[0].compaction?.phase, "committing");
});

Deno.test("back-to-back compactions do not retain prior activity", () => {
  const worker = {
    session_id: "first-compactor",
    name: "Compaction",
    parent_session_id: "parent-session",
    kind: { service: { kind: "compaction" } },
  } as const;
  const projector = createConsoleProjector();
  let projection = projector.append([
    {
      eventId: "first-progress",
      event: {
        event: "compaction_progress",
        data: {
          compaction: {
            phase: "summarizing",
            started_at_ms: 1_000,
            trigger: "manual",
          },
        },
      } satisfies Event,
    },
    {
      eventId: "first-read",
      event: {
        event: "internal_worker",
        data: {
          worker,

          event: {
            event: "tool_call_done",
            data: { id: "read-1", name: "ReadEntry", arguments: "{}" },
          },
        },
      } satisfies Event,
    },
    {
      eventId: "first-removed",
      event: {
        event: "internal_worker_removed",
        data: { worker },
      } satisfies Event,
    },
    {
      eventId: "first-clear",
      event: {
        event: "compaction_progress",
        data: { compaction: null },
      } satisfies Event,
    },
    {
      eventId: "second-progress",
      event: {
        event: "compaction_progress",
        data: {
          compaction: {
            phase: "preparing",
            started_at_ms: 2_000,
            trigger: "request_threshold",
          },
        },
      } satisfies Event,
    },
  ]);

  assertEquals(projection.lines.length, 1);
  assertEquals(projection.lines[0].compaction?.startedAtMs, 2_000);
  assertEquals(
    projection.lines[0].compaction?.internalWorkerSessionId,
    undefined,
  );
  assertEquals(projection.lines[0].compaction?.activity, []);

  projection = projector.append([{
    eventId: "second-commit",
    event: {
      event: "compaction_progress",
      data: {
        compaction: {
          phase: "committing",
          started_at_ms: 2_000,
          trigger: "request_threshold",
        },
      },
    } satisfies Event,
  }]);
  assertEquals(projection.lines[0].compaction?.activity, []);
});

Deno.test("projectConsole keeps streaming tool call updates in the same Call block", () => {
  const projection = projectConsole([
    {
      eventId: "45",
      event: {
        event: "tool_call_start",
        data: { id: "call-2", name: "Read" },
      } satisfies Event,
    },
    {
      eventId: "46",
      event: {
        event: "tool_call_args_delta",
        data: { id: "call-2", json: '{"file_path":"/tmp/a.md"}' },
      } satisfies Event,
    },
  ]);

  const toolLines = projection.lines.filter((line) => line.kind === "tool");
  assertEquals(toolLines.length, 1);
  assertEquals(toolLines[0].title, "Call · Read");
  assert(toolLines[0].streaming, "streaming tool call should remain streaming");
  assertEquals(toolLines[0].toolCallLabel, "Read(1 file)");
  assertEquals(toolLines[0].toolStatus, "reading…");
  assert(
    toolLines[0].body.includes("/tmp/a.md"),
    "Read call should render aggregate progress and path without content",
  );
});

Deno.test("createConsoleProjector replaces only the updated protocol block", () => {
  const projector = createConsoleProjector();
  let projection = projector.append([
    {
      eventId: "identity-1",
      event: {
        event: "user_message",
        data: { segments: [{ kind: "text", content: "hello" }] },
      } satisfies Event,
    },
    {
      eventId: "identity-2",
      event: {
        event: "tool_call_start",
        data: { id: "grep-a", name: "Grep" },
      } satisfies Event,
    },
    {
      eventId: "identity-3",
      event: {
        event: "tool_call_start",
        data: { id: "grep-b", name: "Grep" },
      } satisfies Event,
    },
  ]);

  const userLine = projection.lines[0];
  const grepA = projection.lines[1];
  const grepB = projection.lines[2];

  projection = projector.append([
    {
      eventId: "identity-4",
      event: {
        event: "tool_call_args_delta",
        data: { id: "grep-a", json: '{"pattern":"needle"}' },
      } satisfies Event,
    },
  ]);

  assert(
    projection.lines[0] === userLine,
    "unrelated message line should keep object identity",
  );
  assert(
    projection.lines[1] !== grepA,
    "updated tool line should get a new object identity",
  );
  assert(
    projection.lines[2] === grepB,
    "parallel unrelated tool line should keep object identity",
  );

  const updatedGrepA = projection.lines[1];
  projection = projector.append([
    {
      eventId: "identity-5",
      event: {
        event: "tool_result",
        data: {
          id: "grep-b",
          summary: "done",
          output: "hit",
          is_error: false,
        },
      } satisfies Event,
    },
  ]);

  assert(
    projection.lines[1] === updatedGrepA,
    "previously updated but now unrelated tool line should keep identity",
  );
  assert(
    projection.lines[2] !== grepB,
    "completed parallel tool line should get a new object identity",
  );
});

Deno.test("projectConsole aggregates Read calls without showing file content", () => {
  const projection = projectConsole([
    {
      eventId: "50",
      event: {
        event: "tool_call_done",
        data: {
          id: "read-1",
          name: "Read",
          arguments: '{"file_path":"/tmp/a.md"}',
        },
      } satisfies Event,
    },
    {
      eventId: "51",
      event: {
        event: "tool_result",
        data: {
          id: "read-1",
          summary: "Read 2 lines",
          output: "secret file content\nsecond line\n",
          is_error: false,
        },
      } satisfies Event,
    },
    {
      eventId: "52",
      event: {
        event: "tool_call_done",
        data: {
          id: "read-2",
          name: "Read",
          arguments: '{"file_path":"/tmp/b.md"}',
        },
      } satisfies Event,
    },
    {
      eventId: "53",
      event: {
        event: "tool_result",
        data: {
          id: "read-2",
          summary: "Read 1 line",
          output: "another content\n",
          is_error: false,
        },
      } satisfies Event,
    },
  ]);

  const toolLines = projection.lines.filter((line) => line.kind === "tool");
  assertEquals(toolLines.length, 1);
  assertEquals(toolLines[0].title, "Call · Read");
  assertEquals(toolLines[0].toolCallLabel, "Read(2 files)");
  assertEquals(toolLines[0].toolStatus, "done");
  assert(
    toolLines[0].body.includes("/tmp/a.md"),
    "first path should be listed",
  );
  assert(
    toolLines[0].body.includes("/tmp/b.md"),
    "second path should be listed",
  );
  assert(
    !toolLines[0].body.includes("secret file content") &&
      !toolLines[0].body.includes("another content"),
    "Read aggregate should not display file contents",
  );
  const overview = projectOverviewLines(projection.lines);
  assertEquals(overview.length, 1);
  assertEquals(overview[0].body, "2 files read");
});

Deno.test("projectConsole renders Edit calls with structured diff lines", () => {
  const projection = projectConsole([
    {
      eventId: "60",
      event: {
        event: "tool_call_done",
        data: {
          id: "edit-1",
          name: "Edit",
          arguments: JSON.stringify({
            file_path: "/tmp/a.md",
            old_string: "one\ntwo\nthree",
            new_string: "one\nTWO\nthree\nfour",
          }),
        },
      } satisfies Event,
    },
    {
      eventId: "61",
      event: {
        event: "tool_result",
        data: {
          id: "edit-1",
          summary: "edited",
          output: "ok",
          is_error: false,
        },
      } satisfies Event,
    },
  ]);

  const [line] = projection.lines.filter((line) => line.kind === "tool");
  assertEquals(line.title, "Call · Edit");
  assertEquals(line.toolCallLabel, "Edit(/tmp/a.md)");
  assertEquals(line.toolStatus, "done");
  assertEquals(line.body, "ok");
  assertEquals(line.diff?.map((row) => row.kind), [
    "context",
    "remove",
    "add",
    "context",
    "add",
  ]);
});

Deno.test("projectConsole preserves in-progress assistant protocol stream", () => {
  const projection = projectConsole([
    {
      eventId: "13",
      event: { event: "text_delta", data: { text: "new" } } satisfies Event,
    },
  ]);

  assert(
    projection.lines.some((line) =>
      line.source === "event" && line.kind === "assistant" &&
      line.body === "new" && line.streaming
    ),
    "in-progress assistant stream should remain visible",
  );
});

Deno.test("projectConsole hides lifecycle events and renders system items", () => {
  const projection = projectConsole([
    {
      eventId: "30",
      event: {
        event: "worker_state",
        data: { snapshot: workerState("running") },
      } satisfies Event,
    },
    {
      eventId: "31",
      event: { event: "llm_call_end", data: { llm_call: 0 } } satisfies Event,
    },
    {
      eventId: "32",
      event: {
        event: "turn_end",
        data: { turn: 0, result: "finished" },
      } satisfies Event,
    },
    {
      eventId: "33",
      event: { event: "run_end", data: { result: "finished" } } satisfies Event,
    },
    {
      eventId: "34",
      event: {
        event: "system_item",
        data: {
          item: {
            kind: "notification",
            message: "Ticket queued",
            body: "Reread Ticket 00001KZ6TSGG5 before acting.",
          },
        },
      } satisfies Event,
    },
  ]);

  assertEquals(projection.lines.length, 2);
  assertEquals(projection.lines[0].kind, "run_stats");
  assertEquals(projection.lines[0].body, "0s ・0 reqs ↑0/↓0");
  assertEquals(projection.lines[1].kind, "system");
  assertEquals(projection.lines[1].title, "System · notification");
  assertEquals(
    projection.lines[1].body,
    "Reread Ticket 00001KZ6TSGG5 before acting.",
  );
  assertEquals(projection.status, "running");
});

Deno.test("projectConsole renders snapshot entries and in-flight output", () => {
  const projection = projectConsole([
    {
      eventId: "20",
      event: {
        event: "snapshot",
        data: {
          session: canonicalSession([
            {
              kind: "segment_start",
              ts: 1,
              session_id: "00000000-0000-0000-0000-000000000001",
              system_prompt: null,
              config: {},
              history: [
                {
                  kind: "message",
                  role: "user",
                  content: [{ kind: "text", text: "seed user" }],
                },
              ],
            },
            {
              kind: "user_input",
              ts: 2,
              segments: [{ kind: "text", content: "new user" }],
            },
            {
              kind: "assistant_item",
              ts: 3,
              item: {
                kind: "message",
                role: "assistant",
                content: [{ kind: "text", text: "assistant reply" }],
              },
            },
            {
              kind: "assistant_item",
              ts: 4,
              item: {
                kind: "tool_call",
                call_id: "read-1",
                name: "Read",
                arguments: JSON.stringify({ file_path: "/tmp/a.md" }),
              },
            },
            {
              kind: "tool_result",
              ts: 5,
              item: {
                kind: "tool_result",
                call_id: "read-1",
                summary: "read 3 lines",
                content: "hidden file contents",
                is_error: false,
              },
            },
            {
              kind: "extension",
              ts: 6,
              domain: "yoi.compaction",
              payload: {
                kind: "compaction_block",
                schema_version: 1,
                block_id: "compact",
                state: "running",
                message: "Compacting…",
              },
            },
          ]),
          greeting: {
            worker_name: "Worker",
            cwd: "/repo",
            provider: "provider",
            model: "model",
            scope_summary: "bounded",
            tools: ["Read"],
            context_window: 100,
            context_tokens: 20,
          },
          state: workerState("running"),
          in_flight: {
            blocks: [
              { kind: "text", text: "partial" },
            ],
          },
        },
      } satisfies Event,
    },
  ]);

  assertEquals(projection.status, "running");
  assertEquals(
    projection.lines.map((line) =>
      `${line.kind}:${
        line.toolCallLabel ? `${line.toolCallLabel}\n${line.body}` : line.body
      }:${line.streaming}`
    ),
    [
      "user:seed user:false",
      "user:new user:false",
      "assistant:assistant reply:false",
      "tool:Read(1 file)\n  /tmp/a.md:false",
      "assistant:partial:true",
    ],
  );
});

Deno.test("snapshot text blocks match live prefixes, suffixes, and ordered commits", () => {
  const committedPrefix = [{
    kind: "user_input",
    segments: [{ kind: "text", content: "question" }],
  }];
  const livePrefix: ConsoleEventInput[] = [
    { eventId: "live-base", event: snapshotEvent("/repo", committedPrefix) },
    {
      eventId: "live-first-delta",
      event: { event: "text_delta", data: { text: "first draft" } },
    },
    {
      eventId: "live-first-done",
      event: { event: "text_done", data: { text: "first draft" } },
    },
    {
      eventId: "live-second-delta",
      event: { event: "text_delta", data: { text: "**hel" } },
    },
  ];
  const restoredPrefix: ConsoleEventInput[] = [{
    eventId: "restored-base",
    event: snapshotWithInFlight([
      { kind: "text", text: "first draft", finished: true },
      { kind: "text", text: "**hel", finished: false },
    ], committedPrefix),
  }];

  assertEquals(
    semanticOutput(projectConsole(restoredPrefix).lines),
    semanticOutput(projectConsole(livePrefix).lines),
  );

  const firstCommit: SessionSnapshotEntry = {
    entry_id: "assistant-first",
    timestamp: 2,
    provenance: "model_output",
    kind: "message",
    role: "assistant",
    content: [{ kind: "text", text: "first canonical" }],
  };
  const secondCommit: SessionSnapshotEntry = {
    entry_id: "assistant-second",
    timestamp: 3,
    provenance: "model_output",
    kind: "message",
    role: "assistant",
    content: [{ kind: "text", text: "**hello**" }],
  };
  const suffix: ConsoleEventInput[] = [
    {
      eventId: "commit-first",
      event: {
        event: "session_entry_committed",
        data: { entry: firstCommit },
      },
    },
    {
      eventId: "second-suffix",
      event: { event: "text_delta", data: { text: "lo**" } },
    },
    {
      eventId: "second-done",
      event: { event: "text_done", data: { text: "**hello**" } },
    },
    {
      eventId: "commit-second",
      event: {
        event: "session_entry_committed",
        data: { entry: secondCommit },
      },
    },
  ];
  const liveFinal = projectConsole([...livePrefix, ...suffix]);
  const restoredFinal = projectConsole([...restoredPrefix, ...suffix]);

  assertEquals(
    semanticOutput(restoredFinal.lines),
    semanticOutput(liveFinal.lines),
  );
  assertEquals(
    restoredFinal.lines.filter((line) => line.kind === "assistant").map(
      (line) => [line.body, line.entryId, line.streaming],
    ),
    [
      ["first canonical", "assistant-first", false],
      ["**hello**", "assistant-second", false],
    ],
  );
});

Deno.test("snapshot thinking blocks preserve boundaries and live continuation", () => {
  const livePrefix: ConsoleEventInput[] = [
    { eventId: "base", event: snapshotEvent("/repo") },
    { eventId: "thinking-1-start", event: { event: "thinking_start" } },
    {
      eventId: "thinking-1-delta",
      event: { event: "thinking_delta", data: { text: "finished thought" } },
    },
    {
      eventId: "thinking-1-done",
      event: { event: "thinking_done", data: { text: "finished thought" } },
    },
    { eventId: "thinking-2-start", event: { event: "thinking_start" } },
    {
      eventId: "thinking-2-delta",
      event: { event: "thinking_delta", data: { text: "next tho" } },
    },
  ];
  const restoredPrefix: ConsoleEventInput[] = [{
    eventId: "restored",
    event: snapshotWithInFlight([
      { kind: "thinking", text: "finished thought", finished: true },
      { kind: "thinking", text: "next tho", finished: false },
    ]),
  }];

  assertEquals(
    semanticOutput(projectConsole(restoredPrefix).lines),
    semanticOutput(projectConsole(livePrefix).lines),
  );

  const suffix: ConsoleEventInput[] = [
    {
      eventId: "thinking-2-suffix",
      event: { event: "thinking_delta", data: { text: "ught" } },
    },
    {
      eventId: "thinking-2-done",
      event: { event: "thinking_done", data: { text: "next thought" } },
    },
  ];
  const restored = projectConsole([...restoredPrefix, ...suffix]);
  assertEquals(
    semanticOutput(restored.lines),
    semanticOutput(projectConsole([...livePrefix, ...suffix]).lines),
  );
  assertEquals(
    restored.lines.map((line) => [line.kind, line.body, line.streaming]),
    [
      ["thinking", "finished thought", false],
      ["thinking", "next thought", false],
    ],
  );
  assertEquals(projectOverviewLines(restored.lines), []);
});

Deno.test("snapshot tool calls retain identity and state through live suffixes", () => {
  const livePrefix: ConsoleEventInput[] = [
    { eventId: "base", event: snapshotEvent("/repo") },
    {
      eventId: "pending-start",
      event: {
        event: "tool_call_start",
        data: { id: "pending", name: "Read" },
      },
    },
    {
      eventId: "streaming-start",
      event: {
        event: "tool_call_start",
        data: { id: "streaming", name: "Bash" },
      },
    },
    {
      eventId: "streaming-args",
      event: {
        event: "tool_call_args_delta",
        data: { id: "streaming", json: '{"command":"ec' },
      },
    },
    {
      eventId: "done-start",
      event: { event: "tool_call_start", data: { id: "done", name: "Glob" } },
    },
    {
      eventId: "done-args",
      event: {
        event: "tool_call_args_delta",
        data: { id: "done", json: '{"pattern":"*.ts"}' },
      },
    },
    {
      eventId: "done-call",
      event: {
        event: "tool_call_done",
        data: { id: "done", name: "Glob", arguments: '{"pattern":"*.ts"}' },
      },
    },
  ];
  const restoredPrefix: ConsoleEventInput[] = [{
    eventId: "restored",
    event: snapshotWithInFlight([
      {
        kind: "tool_call",
        id: "pending",
        name: "Read",
        args: "",
        state: "pending",
      },
      {
        kind: "tool_call",
        id: "streaming",
        name: "Bash",
        args: '{"command":"ec',
        state: "streaming_args",
      },
      {
        kind: "tool_call",
        id: "done",
        name: "Glob",
        args: '{"pattern":"*.ts"}',
        state: "done",
      },
    ]),
  }];

  assertEquals(
    semanticOutput(projectConsole(restoredPrefix).lines),
    semanticOutput(projectConsole(livePrefix).lines),
  );

  const suffix: ConsoleEventInput[] = [
    {
      eventId: "pending-done",
      event: {
        event: "tool_call_done",
        data: { id: "pending", name: "Read", arguments: '{"file_path":"a"}' },
      },
    },
    {
      eventId: "streaming-suffix",
      event: {
        event: "tool_call_args_delta",
        data: { id: "streaming", json: 'ho hi"}' },
      },
    },
    {
      eventId: "streaming-done",
      event: {
        event: "tool_call_done",
        data: {
          id: "streaming",
          name: "Bash",
          arguments: '{"command":"echo hi"}',
        },
      },
    },
    ...["pending", "streaming", "done"].map((id): ConsoleEventInput => ({
      eventId: `${id}-result`,
      event: {
        event: "tool_result",
        data: { id, summary: `${id} result`, output: id, is_error: false },
      },
    })),
  ];
  assertEquals(
    semanticOutput(projectConsole([...restoredPrefix, ...suffix]).lines),
    semanticOutput(projectConsole([...livePrefix, ...suffix]).lines),
  );
});

Deno.test("projectConsole restores system items from snapshot entries", () => {
  const projection = projectConsole([{
    eventId: "system-snapshot",
    event: {
      event: "snapshot",
      data: {
        session: canonicalSession([{
          kind: "system_item",
          ts: 1,
          item: {
            kind: "notification",
            message: "Worker completed",
            body: "Child Worker coder-1 completed.",
          },
        }]),
        greeting: {
          worker_name: "Worker",
          cwd: "/repo",
          provider: "provider",
          model: "model",
          scope_summary: "bounded",
          tools: [],
          context_window: 100,
          context_tokens: 20,
        },
        state: workerState("idle"),
      },
    } satisfies Event,
  }]);

  assertEquals(projection.lines.length, 1);
  assertEquals(projection.lines[0].kind, "system");
  assertEquals(projection.lines[0].title, "System · notification");
  assertEquals(projection.lines[0].body, "Child Worker coder-1 completed.");
});

Deno.test("projectConsole reseeds visible rows from segment rotation", () => {
  const projection = projectConsole([
    {
      eventId: "rotation-before",
      event: {
        event: "user_message",
        data: { segments: [{ kind: "text", content: "before rotation" }] },
      } satisfies Event,
    },
    {
      eventId: "rotation-event",
      event: {
        event: "segment_rotated",
        data: {
          session: canonicalSession([{
            kind: "segment_start",
            ts: 10,
            session_id: "00000000-0000-0000-0000-000000000001",
            system_prompt: null,
            config: {},
            history: [
              {
                kind: "message",
                role: "user",
                content: [{ kind: "text", text: "after rotation seed" }],
              },
            ],
          }]),
        },
      } satisfies Event,
    },
  ]);

  assertEquals(
    projection.lines.map((line) => `${line.kind}:${line.body}`),
    ["user:after rotation seed"],
  );
});

Deno.test("projectConsole relativizes known tool path displays from snapshot cwd", () => {
  const projection = projectConsole([
    { eventId: "cwd-0", event: snapshotEvent("/repo") },
    {
      eventId: "cwd-1",
      event: {
        event: "tool_call_done",
        data: {
          id: "read-rel",
          name: "Read",
          arguments: JSON.stringify({ file_path: "/repo/src/main.rs" }),
        },
      } satisfies Event,
    },
    {
      eventId: "cwd-2",
      event: {
        event: "tool_result",
        data: {
          id: "read-rel",
          summary: "Read 4 line(s) [1..4] of 20 from /repo/src/main.rs",
          is_error: false,
        },
      } satisfies Event,
    },
    {
      eventId: "cwd-3",
      event: {
        event: "tool_call_done",
        data: {
          id: "write-rel",
          name: "Write",
          arguments: JSON.stringify({
            file_path: "/repo/out.txt",
            content: "ok",
          }),
        },
      } satisfies Event,
    },
    {
      eventId: "cwd-4",
      event: {
        event: "tool_result",
        data: {
          id: "write-rel",
          summary: "Wrote /repo/out.txt",
          output: "Wrote /repo/out.txt",
          is_error: false,
        },
      } satisfies Event,
    },
    {
      eventId: "cwd-5",
      event: {
        event: "tool_call_done",
        data: {
          id: "edit-rel",
          name: "Edit",
          arguments: JSON.stringify({
            file_path: "/repo/src/main.rs",
            old_string: "a",
            new_string: "b",
          }),
        },
      } satisfies Event,
    },
    {
      eventId: "cwd-6",
      event: {
        event: "tool_result",
        data: {
          id: "edit-rel",
          summary: "Edited /repo/src/main.rs (1 replacement)",
          output: "Edited /repo/src/main.rs (1 replacement)",
          is_error: false,
        },
      } satisfies Event,
    },
    {
      eventId: "cwd-7",
      event: {
        event: "tool_call_done",
        data: {
          id: "glob-rel",
          name: "Glob",
          arguments: JSON.stringify({ path: "/repo", pattern: "**/*.rs" }),
        },
      } satisfies Event,
    },
    {
      eventId: "cwd-8",
      event: {
        event: "tool_result",
        data: {
          id: "glob-rel",
          summary: "Found 2 file(s) matching **/*.rs",
          output:
            "Found 2 file(s) matching **/*.rs\n/repo/src/main.rs\n/outside/lib.rs",
          is_error: false,
        },
      } satisfies Event,
    },
    {
      eventId: "cwd-9",
      event: {
        event: "tool_call_done",
        data: {
          id: "grep-rel",
          name: "Grep",
          arguments: JSON.stringify({ pattern: "needle", path: "/repo" }),
        },
      } satisfies Event,
    },
    {
      eventId: "cwd-10",
      event: {
        event: "tool_result",
        data: {
          id: "grep-rel",
          summary: "2 matching line(s) in 2 file(s)",
          output: "/repo/src/main.rs:12:needle\n/outside/lib.rs:1:needle",
          is_error: false,
        },
      } satisfies Event,
    },
  ]);

  const toolLines = projection.lines.filter((line) => line.kind === "tool");
  const bodies = toolLines.map((line) => line.body);
  assertEquals(toolLines[0].toolCallLabel, "Read(1 file)");
  assertEquals(bodies[0], "  src/main.rs");
  assert(
    projection.lines[0].detail?.includes("from src/main.rs"),
    "Read summary detail path should be relative",
  );
  assert(
    toolLines.some((line) =>
      line.toolCallLabel === "Write(out.txt)" &&
      line.body.includes("Wrote out.txt")
    ),
    "Write signature and known result path should be relative",
  );
  assert(
    toolLines.some((line) =>
      line.toolCallLabel === "Edit(src/main.rs)" &&
      line.body.includes("Edited src/main.rs")
    ),
    "Edit signature and known result path should be relative",
  );
  assert(
    bodies.some((body) =>
      body.includes("src/main.rs") && body.includes("/outside/lib.rs")
    ),
    "Glob should relativize cwd paths and keep outside paths absolute",
  );
  assert(
    bodies.some((body) =>
      body.includes("src/main.rs:12:needle") &&
      body.includes("/outside/lib.rs:1:needle")
    ),
    "Grep should relativize line-start cwd paths and keep outside paths absolute",
  );
});

Deno.test("rewind replaces the live tail and task projection with the retained snapshot, even without greeting metadata", () => {
  const retainedTask = taskCallEntry('retained-task', 'TaskCreate', { subject: 'Keep task', description: 'retained' });
  const discardedTask = taskCallEntry('discarded-task', 'TaskCreate', { subject: 'Discard task', description: 'discarded' });
  const prefix: SessionSnapshotEntry[] = [{
    kind: 'user_input', entry_id: 'kept-input', timestamp: 1, provenance: 'human_input', derived_from: [],
    segments: [{ kind: 'text', content: 'kept input' }],
  }];
  for (const withGreeting of [true, false]) {
    const projector = createConsoleProjector();
    if (withGreeting) projector.append([{ eventId: 'snapshot', event: snapshotEvent('/repo') }]);
    projector.append([
      ...[...prefix, retainedTask, discardedTask].map(entry => ({ eventId: entry.entry_id, event: taskCommitEvent(entry) })),
      { eventId: 'old-input', event: { event: 'user_message', data: { entry_id: 'selected-input', segments: [{ kind: 'text', content: 'discarded input' }] } } },
      { eventId: 'old-output', event: { event: 'text_delta', data: { text: 'discarded streaming output' } } },
    ]);
    assertEquals(projector.snapshot().tasks.length, 2);
    const retained = [...prefix, retainedTask];
    const rewound = projector.append([{ eventId: 'rewind', event: { event: 'rewind_applied', data: {
      session: { entries: retained, pending_submissions: { submissions: [], head_id: null, notification_count: 0 } },
      input: [{ kind: 'text', content: 'discarded input' }],
      summary: { truncated_to_entries: retained.length, discarded_entries: 3, tool_side_effect_warning: true },
    } } }]);
    assertEquals(rewound.lines.map(line => line.entryId), retained.map(entry => entry.entry_id));
    assertEquals(rewound.tasks.map(task => task.subject), ['Keep task']);
    assertEquals(rewound.taskNextId, 2);
    assertEquals([...rewound.appliedTaskCallIds], ['retained-task']);
    assertEquals(rewound.workerMetadata?.model ?? null, withGreeting ? 'model' : null);
    assertEquals(rewound.status, withGreeting ? 'idle' : null);
    const after = projector.append([{ eventId: 'new-output', event: { event: 'text_delta', data: { text: 'new output' } } }]);
    assertEquals(after.lines.at(-1)?.body, 'new output');
    const empty = projector.append([{ eventId: 'rewind-empty', event: { event: 'rewind_applied', data: {
      session: { entries: [], pending_submissions: { submissions: [], head_id: null, notification_count: 0 } },
      input: [], summary: { truncated_to_entries: 0, discarded_entries: 2, tool_side_effect_warning: false },
    } } }]);
    assertEquals(empty.lines, []);
    assertEquals(empty.tasks, []);
    assertEquals(empty.taskNextId, 1);
  }
});

Deno.test("projectConsole mirrors live TaskCreate and TaskUpdate calls", () => {
  const projection = projectConsole([
    {
      eventId: "task-create",
      event: {
        event: "tool_call_done",
        data: {
          id: "task-create-1",
          name: "TaskCreate",
          arguments: JSON.stringify({
            subject: "Port Tasks",
            description: "Render active Worker tasks",
          }),
        },
      } satisfies Event,
    },
    {
      eventId: "task-update",
      event: {
        event: "tool_call_done",
        data: {
          id: "task-update-1",
          name: "TaskUpdate",
          arguments: JSON.stringify({ taskid: 1, status: "inprogress" }),
        },
      } satisfies Event,
    },
  ]);

  assertEquals(projection.tasks, [{
    taskid: 1,
    status: "inprogress",
    subject: "Port Tasks",
    description: "Render active Worker tasks",
  }]);
});

function taskCallEntry(
  callId: string,
  name = "TaskCreate",
  args: object = { subject: "Inspect tasks", description: "Task detail" },
): Extract<SessionSnapshotEntry, { kind: "tool_call" }> {
  return {
    kind: "tool_call", entry_id: `entry:${callId}`, timestamp: 1,
    provenance: "model_output", derived_from: [],
    call_id: callId, name, arguments: JSON.stringify(args),
  };
}

function taskLiveEvent(entry: ReturnType<typeof taskCallEntry>): Event {
  return { event: "tool_call_done", data: {
    id: entry.call_id, name: entry.name, arguments: entry.arguments,
  } };
}

function taskCommitEvent(entry: SessionSnapshotEntry): Event {
  return { event: "session_entry_committed", data: { entry } };
}

Deno.test("Tasks apply each call once across live, committed and replay events", () => {
  const first = taskCallEntry("first");
  const second = taskCallEntry("second"); // Identical arguments, distinct call.
  for (const committedFirst of [false, true]) {
    const projector = createConsoleProjector();
    for (const entry of [first, second]) {
      const events = [taskLiveEvent(entry), taskCommitEvent(entry)];
      if (committedFirst) events.reverse();
      const initial = projector.append([{ eventId: `${entry.call_id}:first`, event: events[0] }]);
      const expected = initial.tasks;
      const reconciled = projector.append([
        { eventId: `${entry.call_id}:second`, event: events[1] },
        { eventId: `${entry.call_id}:replay-live`, event: taskLiveEvent(entry) },
        { eventId: `${entry.call_id}:replay-commit`, event: taskCommitEvent(entry) },
      ]);
      assertEquals(reconciled.tasks, expected);
      assertEquals(initial.tasks, expected);
    }
    const result = projector.snapshot();
    assertEquals(result.tasks.map((task) => task.taskid), [1, 2]);
    assertEquals(result.taskNextId, 3);
    assertEquals(result.lines.filter((line) => line.kind === "tool").length, 2);
  }
});

Deno.test("Tasks snapshot and segment rebuild retain call deduplication and reset old state", () => {
  const entry = taskCallEntry("retained");
  const discarded = taskCallEntry("discarded");
  const snapshot = snapshotEvent("/repo") as SnapshotEvent;
  snapshot.data.session.entries = [entry];
  for (const event of [snapshot, { event: "segment_rotated", data: { session: snapshot.data.session } } satisfies Event]) {
    const projector = createConsoleProjector();
    projector.append([
      { eventId: "old", event: taskLiveEvent(discarded) },
      { eventId: "live", event: taskLiveEvent(entry) },
      { eventId: "commit", event: taskCommitEvent(entry) },
    ]);
    const rebuilt = projector.append([{ eventId: "rebuild", event }]);
    const replayed = projector.append([
      { eventId: "replayed-live", event: taskLiveEvent(entry) },
      { eventId: "replayed-commit", event: taskCommitEvent(entry) },
    ]);
    assertEquals(replayed.tasks, rebuilt.tasks);
    assertEquals(replayed.tasks.map((task) => task.taskid), [1]);
    assertEquals(replayed.taskNextId, 2);
    const fresh = projector.append([{ eventId: "new", event: taskLiveEvent(discarded) }]);
    assertEquals(fresh.tasks.map((task) => task.taskid), [1, 2]);
  }
});

Deno.test("Tasks late call replay cannot undo updates or resurrect deleted tasks", () => {
  const create = taskCallEntry("create");
  const start = taskCallEntry("start", "TaskUpdate", { taskid: 1, status: "inprogress" });
  const complete = taskCallEntry("complete", "TaskUpdate", { taskid: 1, status: "completed" });
  const remove = taskCallEntry("remove", "TaskUpdate", { taskid: 1, status: "deleted" });
  const projector = createConsoleProjector();
  for (const entry of [create, start, complete]) {
    projector.append([{ eventId: entry.call_id, event: taskLiveEvent(entry) }]);
  }
  const completed = projector.append([{ eventId: "late-start", event: taskCommitEvent(start) }]);
  assertEquals(completed.tasks[0].status, "completed");
  const deleted = projector.append([
    { eventId: "remove", event: taskLiveEvent(remove) },
    { eventId: "late-create", event: taskCommitEvent(create) },
    { eventId: "late-complete", event: taskCommitEvent(complete) },
  ]);
  assertEquals(deleted.tasks, []);
  assertEquals(deleted.taskNextId, 2);
});

Deno.test("Tasks deduplication does not suppress committed tool result corrections", () => {
  const entry = taskCallEntry("create");
  const result: SessionSnapshotEntry = {
    kind: "tool_result", entry_id: "result", timestamp: 2,
    provenance: "tool_output", derived_from: [], call_id: entry.call_id,
    summary: "Created task", content: "original result", is_error: false, attachments: [],
  };
  const projection = projectConsole([
    { eventId: "live", event: taskLiveEvent(entry) },
    { eventId: "commit", event: taskCommitEvent(entry) },
    { eventId: "result", event: taskCommitEvent(result) },
    { eventId: "correction", event: taskCommitEvent({ ...result, content: "corrected result" }) },
  ]);
  assertEquals(projection.tasks.length, 1);
  assertEquals(projection.lines[0].toolCall?.output, "corrected result");
});

Deno.test("Tasks call identities are scoped to each Worker projection", () => {
  const entry = taskCallEntry("shared-call-id");
  const worker = { session_id: "child", name: "child", parent_session_id: "parent", kind: "sub_worker" as const };
  const projection = projectConsole([
    { eventId: "parent-live", event: taskLiveEvent(entry) },
    { eventId: "child-live", event: { event: "internal_worker", data: { worker, event: taskLiveEvent(entry) } } },
    { eventId: "parent-commit", event: taskCommitEvent(entry) },
    { eventId: "child-commit", event: { event: "internal_worker", data: { worker, event: taskCommitEvent(entry) } } },
  ]);
  assertEquals(projection.tasks.length, 1);
  assertEquals(projection.internalWorkers[0].console.tasks, projection.tasks);
});

Deno.test("Internal Worker output stays separate and follows parent stream arrival order", () => {
  const worker = {
    session_id: "child-session",
    name: "research",
    parent_session_id: "parent-session",
    kind: "sub_worker" as const,
  };
  const projector = createConsoleProjector();
  let projection = projector.append([{
    eventId: "1",
    event: {
      event: "internal_worker",
      data: {
        worker,

        event: { event: "text_done", data: { text: "child output" } },
      },
    },
  }]);
  assertEquals(projection.lines, []);
  assertEquals(projection.internalWorkers.length, 1);
  assertEquals(
    projection.internalWorkers[0].console.lines[0].body,
    "child output",
  );

  projection = projector.append([{
    eventId: "2",
    event: {
      event: "internal_worker",
      data: {
        worker,

        event: { event: "text_done", data: { text: "next output" } },
      },
    },
  }]);
  assertEquals(projection.internalWorkers[0].console.lines.map((line) => line.body), ["child output", "next output"]);

  const views = consoleWorkerViews(projection);
  assertEquals(views.map((view) => [view.sessionId, view.label]), [
    [null, "main"],
    ["child-session", "research"],
  ]);
  assertEquals(
    resolveConsoleWorkerView(projection, "child-session").console.lines[0].body,
    "child output",
  );
  assertEquals(resolveConsoleWorkerView(projection, "missing").sessionId, null);
});

Deno.test("live-created Internal Worker receives own metadata without reconnect", () => {
  const worker = {
    session_id: "live-child",
    name: "research",
    parent_session_id: "parent-session",
    kind: "sub_worker" as const,
  };
  const childSnapshot = snapshotEvent("/child") as SnapshotEvent;
  childSnapshot.data.greeting.worker_name = "research";
  childSnapshot.data.greeting.model = "child-model";
  childSnapshot.data.greeting.reasoning = { kind: "effort", effort: "high" };
  childSnapshot.data.greeting.context_window = 64_000;
  childSnapshot.data.greeting.context_usage = { tokens: 12_000, source: "measured" };

  const projection = projectConsole([
    {
      eventId: "child-snapshot",
      event: {
        event: "internal_worker",
        data: { worker, event: childSnapshot },
      },
    },
    {
      eventId: "child-context",
      event: {
        event: "internal_worker",
        data: {
          worker,

          event: {
            event: "context_usage",
            data: { usage: { tokens: 14_000, source: "estimated" } },
          },
        },
      },
    },
  ]);

  assertEquals(projection.workerMetadata, null);
  assertEquals(projection.internalWorkers[0].console.workerMetadata, {
    model: "child-model",
    reasoning: { kind: "effort", effort: "high" },
    contextWindow: 64_000,
    contextTokens: 14_000,
    contextSource: "estimated",
  });
});

Deno.test("Internal Worker snapshot output continues without entering the parent view", () => {
  const worker = {
    session_id: "child-reconnect",
    name: "research",
    parent_session_id: "parent-session",
    kind: "sub_worker" as const,
  };
  const snapshot = snapshotEvent("/repo") as SnapshotEvent;
  snapshot.data.in_flight = {
    blocks: [{ kind: "text", text: "parent", finished: false }],
  };
  snapshot.data.internal_workers = [{
    worker,

    session: canonicalSession([]),
    greeting: {
      worker_name: "research",
      cwd: "/child",
      provider: "anthropic",
      model: "child-model",
      reasoning: { kind: "budget_tokens", budget_tokens: 8_192 },
      scope_summary: "child scope",
      tools: [],
      context_window: 64_000,
      context_tokens: 12_000,
      context_usage: { tokens: 12_000, source: "measured" },
    },
    status: "running",
    in_flight: {
      blocks: [{ kind: "text", text: "**chi", finished: false }],
    },
    internal_workers: [],
  }];

  const projector = createConsoleProjector();
  let projection = projector.append([{ eventId: "snapshot", event: snapshot }]);
  assertEquals(projection.lines.map((line) => line.body), ["parent"]);
  assertEquals(
    projection.internalWorkers[0].console.lines.map((line) => line.body),
    ["**chi"],
  );
  assertEquals(projection.workerMetadata?.model, "model");
  assertEquals(projection.internalWorkers[0].console.workerMetadata, {
    model: "child-model",
    reasoning: { kind: "budget_tokens", budget_tokens: 8_192 },
    contextWindow: 64_000,
    contextTokens: 12_000,
    contextSource: "measured",
  });

  projection = projector.append([
    {
      eventId: "parent-suffix",
      event: { event: "text_delta", data: { text: " only" } },
    },
    {
      eventId: "child-suffix",
      event: {
        event: "internal_worker",
        data: {
          worker,

          event: { event: "text_delta", data: { text: "ld**" } },
        },
      },
    },
  ]);

  assertEquals(projection.lines.map((line) => line.body), ["parent only"]);
  assertEquals(
    projection.internalWorkers[0].console.lines.map((line) => [
      line.kind,
      line.body,
      line.streaming,
    ]),
    [["assistant", "**child**", true]],
  );
});

Deno.test("console Worker views expose discovered descendants by saved Session with ancestry and duplicate-name disambiguation", () => {
  const projector = createConsoleProjector();
  projector.append([{
    eventId: "nested",
    event: {
      event: "internal_worker",
      data: {
        worker: {
          session_id: "child-session",
          name: "research",
          parent_session_id: "parent-session",
          kind: "sub_worker",
        },

        event: {
          event: "internal_worker",
          data: {
            worker: {
              session_id: "grandchild-session",
              name: "nested",
              parent_session_id: "child-session",
              kind: "sub_worker",
            },

            event: {
              event: "worker_state",
              data: { snapshot: workerState("running") },
            },
          },
        },
      },
    },
  }]);

  projector.append([{
    eventId: "peer",
    event: {
      event: "internal_worker",
      data: {
        worker: {
          session_id: "peer-other",
          name: "research",
          parent_session_id: "parent-session",
          kind: "sub_worker",
        },

        event: {
          event: "worker_state",
          data: { snapshot: workerState("idle") },
        },
      },
    },
  }]);

  const projection = projector.snapshot();
  const views = consoleWorkerViews(projection);
  assertEquals(views.map((view) => view.sessionId), [
    null,
    "child-session",
    "grandchild-session",
    "peer-other",
  ]);
  assertEquals(views[1].label, "research · ession");
  assertEquals(views[2].label, "research / nested");
  assertEquals(views[3].label, "research · -other");
  assertEquals(
    resolveConsoleWorkerView(projection, "grandchild-session").sessionId,
    "grandchild-session",
  );
});

Deno.test("console Worker view scroll restores manual offsets and auto-follow", () => {
  assertEquals(resolveConsoleViewScrollTop(undefined, 1000, 200), 1000);
  assertEquals(
    resolveConsoleViewScrollTop({ top: 100, autoFollow: true }, 1000, 200),
    1000,
  );
  assertEquals(
    resolveConsoleViewScrollTop({ top: 300, autoFollow: false }, 1000, 200),
    300,
  );
  assertEquals(
    resolveConsoleViewScrollTop({ top: 900, autoFollow: false }, 1000, 200),
    800,
  );
});

Deno.test("parent snapshot authoritatively replaces Internal Worker projections", () => {
  const event = snapshotEvent("/repo");
  if (event.event !== "snapshot") throw new Error("snapshot fixture expected");
  event.data.internal_workers = [{
    worker: {
      session_id: "replacement",
      name: "replacement",
      parent_session_id: "parent-session",
      kind: "sub_worker",
    },

    session: canonicalSession([{
      kind: "assistant_item",
      ts: 1,
      item: {
        kind: "tool_call",
        call_id: "committed-call",
        name: "Read",
        arguments: JSON.stringify({ file_path: "/repo/a.md" }),
      },
    }, {
      kind: "tool_result",
      ts: 2,
      item: {
        kind: "tool_result",
        call_id: "committed-call",
        summary: "read file",
        content: "content",
        is_error: false,
      },
    }]),
    status: "idle",
    in_flight: {
      blocks: [{
        kind: "tool_call",
        id: "committed-call",
        name: "Read",
        args: JSON.stringify({ file_path: "/repo/a.md" }),
        state: "done",
      }],
    },
    internal_workers: [],
  }];
  const projector = createConsoleProjector();
  projector.append([{
    eventId: "old",
    event: {
      event: "internal_worker",
      data: {
        worker: {
          session_id: "old",
          name: "old",
          parent_session_id: "parent-session",
          kind: "sub_worker",
        },

        event: {
          event: "worker_state",
          data: { snapshot: workerState("running") },
        },
      },
    },
  }]);
  const projection = projector.append([{ eventId: "snapshot", event }]);
  assertEquals(
    projection.internalWorkers.map((worker) => worker.worker.session_id),
    [
      "replacement",
    ],
  );
  const childLines = projection.internalWorkers[0].console.lines;
  assertEquals(childLines.length, 1);
  assertEquals(new Set(childLines.map((line) => line.id)).size, 1);
  assertEquals(childLines[0].kind, "tool");
});

Deno.test("terminal Internal Worker removal drops descendants and fences late events", () => {
  const worker = {
    session_id: "child-session",
    name: "child",
    parent_session_id: "parent-session",
    kind: "sub_worker" as const,
  };
  const nestedWorker = {
    session_id: "grandchild-session",
    name: "grandchild",
    parent_session_id: "child-session",
    kind: "sub_worker" as const,
  };
  const projector = createConsoleProjector();
  let projection = projector.append([{
    eventId: "child",
    event: {
      event: "internal_worker",
      data: {
        worker,

        event: {
          event: "internal_worker",
          data: {
            worker: nestedWorker,

            event: { event: "text_done", data: { text: "nested" } },
          },
        },
      },
    },
  }]);
  assertEquals(projection.internalWorkers.length, 1);
  assertEquals(
    projection.internalWorkers[0].console.internalWorkers.length,
    1,
  );

  projection = projector.append([{
    eventId: "removed",
    event: {
      event: "internal_worker_removed",
      data: { worker },
    },
  }, {
    eventId: "late",
    event: {
      event: "internal_worker",
      data: {
        worker,

        event: { event: "text_done", data: { text: "must stay removed" } },
      },
    },
  }]);
  assertEquals(projection.internalWorkers, []);

  const snapshot = snapshotEvent("/repo");
  projection = projector.append([{ eventId: "snapshot", event: snapshot }]);
  assertEquals(projection.internalWorkers, []);
  assertEquals(projection.removedInternalWorkers, {});
});

Deno.test("Internal Worker removal follows arrival order without a synthetic freshness counter", () => {
  const worker = {
    session_id: "child-session",
    name: "child",
    parent_session_id: "parent-session",
    kind: "sub_worker" as const,
  };
  const projector = createConsoleProjector();
  projector.append([{
    eventId: "current",
    event: {
      event: "internal_worker",
      data: {
        worker,

        event: { event: "text_done", data: { text: "current" } },
      },
    },
  }]);

  const projection = projector.append([{
    eventId: "removal",
    event: {
      event: "internal_worker_removed",
      data: { worker },
    },
  }]);
  assertEquals(projection.internalWorkers, []);
  assertEquals(projection.removedInternalWorkers, { "child-session": true });
});

Deno.test("snapshot restores TaskStore state from system history", () => {
  const taskSnapshot =
    `[Session TaskStore snapshot]\n\n\`\`\`json\n{\n  "tasks": [{"taskid": 3, "status": "pending", "subject": "Restored", "description": "From compaction"}]\n}\n\`\`\``;
  const event = snapshotEvent("/repo");
  if (event.event !== "snapshot") throw new Error("snapshot fixture expected");
  event.data.session = {
    pending_submissions: {

      notification_count: 0,
      head_id: null,
      submissions: [],
    },
    entries: [{
      entry_id: "task-reminder-1",
      timestamp: 1,
      provenance: "backend_instruction",
      kind: "system_item",
      item_kind: "task_reminder",
      content: taskSnapshot,
      data: {
        kind: "task_reminder",
        body: taskSnapshot,
        source: "automatic",
      },
    }],
  };

  const projection = projectConsole([{ eventId: "task-snapshot", event }]);
  assertEquals(projection.tasks, [{
    taskid: 3,
    status: "pending",
    subject: "Restored",
    description: "From compaction",
  }]);
  assertEquals(projection.taskNextId, 4);
});

Deno.test("overview hides typed task reminders after restoring TaskStore state", () => {
  const body =
    `[Session TaskStore snapshot]\n\n\`\`\`json\n{\n  "tasks": [{"taskid": 8, "status": "inprogress", "subject": "Visible in Tasks", "description": "Hidden in overview"}]\n}\n\`\`\``;
  const projection = projectConsole([{
    eventId: "task-reminder",
    event: {
      event: "system_item",
      data: {
        item: { kind: "task_reminder", body },
      },
    },
  }]);

  assertEquals(projection.tasks[0]?.taskid, 8);
  assertEquals(projection.lines[0]?.systemItemKind, "task_reminder");
  assertEquals(projectConsoleLines(projection.lines, "overview"), []);
  const normal = projectConsoleLines(projection.lines, "normal");
  assertEquals(normal.length, 1);
  assertEquals(normal[0].kind, "task_reminder");
  assertEquals(
    normal[0].body,
    "task reminder: [Session TaskStore snapshot]",
  );
});

Deno.test("overview hides thinking and aggregates uninterrupted tool activity", () => {
  const toolLine = (
    id: string,
    name: string,
    diff?: ConsoleLine["diff"],
  ): ConsoleLine => ({
    id,
    kind: "tool",
    title: `Call · ${name}`,
    body: name,
    source: "event",
    diff,
    toolCall: {
      id,
      name,
      argsStream: "",
      state: "done",
    },
  });

  const overview = projectOverviewLines([
    consoleLine("user", "user"),
    consoleLine("assistant-before", "assistant"),
    consoleLine("thought-before-tools", "thinking"),
    toolLine("read-a", "Read"),
    consoleLine("thought-between-tools", "thinking"),
    toolLine("read-b", "Read"),
    toolLine("bash-a", "Bash"),
    consoleLine("assistant-after-tools", "assistant"),
    toolLine("edit-a", "Edit", [
      { kind: "remove", oldNumber: 1, content: "old" },
      { kind: "add", newNumber: 1, content: "new" },
      { kind: "add", newNumber: 2, content: "next" },
    ]),
  ]);

  assertEquals(overview.map((line) => line.kind), [
    "user",
    "assistant",
    "activity",
    "assistant",
    "activity",
  ]);
  assertEquals(overview[2].body, "2 files read・ran 1 command");
  assertEquals(overview[4].body, "edited +2/-1");
});

Deno.test("overview folds image attachments into the surrounding tool run while Normal preserves them", () => {
  const tools: ConsoleLine[] = ["Read", "ViewImage", "ViewImage", "Bash"].map((name, index) => ({
    ...consoleLine(`tool-${index}`, "tool"),
    toolCall: { id: `call-${index}`, name, argsStream: "", state: "done" },
    ...(name === "ViewImage" ? {
      attachments: [{ attachment_id: `image-${index}`, media_type: "image/png", byte_len: 100 }],
    } : {}),
  }));
  const lines = [consoleLine("user", "user"), ...tools, consoleLine("answer", "assistant")];
  const overview = projectConsoleLines(lines, "overview");
  assertEquals(overview.map((line) => line.kind), ["user", "activity", "assistant"]);
  assertEquals(overview[1].body, "1 file read・ran 1 command・2 ViewImage");
  assertEquals(overview[1].attachments, undefined);
  assertEquals(overview[1].toolCall, undefined);
  assertEquals(projectConsoleLines(lines, "normal"), lines);
  assertEquals(lines[2].attachments?.[0].attachment_id, "image-1");
});

Deno.test("overview keeps tool failure counts without marking the activity as an error", () => {
  const overview = projectOverviewLines([
    consoleLine("thinking-active", "thinking"),
    {
      ...consoleLine("failed-read", "tool"),
      error: true,
      toolCall: {
        id: "failed-read",
        name: "Read",
        argsStream: "",
        state: "error",
        isError: true,
      },
    },
  ]);

  assertEquals(overview.length, 1);
  assertEquals(overview[0].kind, "activity");
  assertEquals(overview[0].body, "1 file read\n1 failed");
  assertEquals(overview[0].error, false);
});

Deno.test("RunEnd appends TUI-compatible request and token stats", () => {
  const events: ConsoleEventInput[] = [
    {
      eventId: "invoke",
      observedAtMs: 1_000,
      event: { event: "invoke_start", data: { kind: "user_send" } },
    },
    ...Array.from({ length: 5 }, (_, index) => ({
      eventId: `turn-${index}`,
      observedAtMs: 1_010 + index,
      event: { event: "turn_start", data: { turn: index + 1 } } as Event,
    })),
    {
      eventId: "usage",
      observedAtMs: 1_020,
      event: {
        event: "usage",
        data: {
          input_tokens: 60_000,
          cache_read_input_tokens: 3_500,
          output_tokens: 1_200,
        },
      },
    },
    {
      eventId: "run-end",
      observedAtMs: 621_000,
      event: { event: "run_end", data: { result: "finished" } },
    },
  ];

  const projection = projectConsole(events);
  const stats = projection.lines.filter((line) => line.kind === "run_stats");
  assertEquals(stats.length, 1);
  assertEquals(stats[0].body, "10m20s ・5 reqs ↑56.5k/↓1.2k");
  assertEquals(
    projectConsoleLines(projection.lines, "overview").at(-1)?.kind,
    "run_stats",
  );
  assertEquals(
    projectConsoleLines(projection.lines, "normal").at(-1)?.kind,
    "run_stats",
  );
});

Deno.test("new invoke resets stats before the next RunEnd", () => {
  const projector = createConsoleProjector();
  projector.append([
    {
      eventId: "first-invoke",
      event: { event: "invoke_start", data: { kind: "user_send" } },
    },
    {
      eventId: "first-turn",
      event: { event: "turn_start", data: { turn: 1 } },
    },
    {
      eventId: "first-usage",
      event: {
        event: "usage",
        data: { input_tokens: 1_000, output_tokens: 100 },
      },
    },
    {
      eventId: "first-end",
      event: { event: "run_end", data: { result: "finished" } },
    },
  ]);
  const projection = projector.append([
    {
      eventId: "second-invoke",
      event: { event: "invoke_start", data: { kind: "notify" } },
    },
    {
      eventId: "second-end",
      event: { event: "run_end", data: { result: "finished" } },
    },
  ]);

  assertEquals(projection.lines.at(-1)?.body, "0s ・0 reqs ↑0/↓0");
});

Deno.test("snapshot and replayed commits preserve one row per entry without consuming the next live reply", () => {
  const entry: SessionSnapshotEntry = {
    kind: "message", entry_id: "assistant-durable", timestamp: 1,
    provenance: "model_output", role: "assistant",
    content: [{ kind: "text", text: "same answer" }],
  };
  const snapshot = snapshotEvent("/repo") as SnapshotEvent;
  snapshot.data.session.entries = [entry];
  const events: ConsoleEventInput[] = [
    { eventId: "snapshot", event: snapshot },
    { eventId: "next-reply", event: { event: "text_done", data: { text: "next reply" } } },
    { eventId: "replayed-commit", event: { event: "session_entry_committed", data: { entry } } },
    { eventId: "replayed-again", event: { event: "session_entry_committed", data: { entry } } },
  ];
  const projector = createConsoleProjector();
  for (const event of events) projector.append([event]);
  const lines = projector.snapshot().lines;
  assertEquals(lines.map((line) => line.body), ["same answer", "next reply"]);
  assertEquals(lines.map((line) => line.entryId), ["assistant-durable", undefined]);
  assertEquals(new Set(lines.map((line) => line.id)).size, lines.length);
  assertEquals(projectConsole(events).lines, lines);
});

Deno.test("snapshot entry replay is idempotent by identity, not text, including direct SubWorkers", () => {
  const user: SessionSnapshotEntry = {
    kind: "user_input", entry_id: "user-durable", timestamp: 1,
    provenance: "human_input", segments: [{ kind: "text", content: "question" }],
  };
  const assistant: SessionSnapshotEntry = {
    kind: "message", entry_id: "assistant-durable", timestamp: 2,
    provenance: "model_output", role: "assistant",
    content: [{ kind: "text", text: "same answer" }],
  };
  const system: SessionSnapshotEntry = {
    kind: "system_item", entry_id: "system-durable", timestamp: 3,
    provenance: "backend_instruction", item_kind: "notice", content: "notice",
    data: { kind: "notice", body: "notice" },
  };
  const entries = [user, assistant, system, user, assistant, system,
    { ...assistant, entry_id: "another-assistant" }];
  const expectedIds = ["user-durable", "assistant-durable", "system-durable", "another-assistant"];
  assertEquals(projectSessionHistoryEntries(entries, null).map((line) => line.entryId), expectedIds);

  const child = { session_id: "child-session", name: "reviewer", kind: "sub_worker" as const };
  const snapshot = snapshotEvent("/repo") as SnapshotEvent;
  snapshot.data.internal_workers = [{
    worker: child,
    session: { ...snapshot.data.session, entries }, status: "idle",
    in_flight: { blocks: [] }, internal_workers: [],
  }];
  const events: ConsoleEventInput[] = [{ eventId: "parent-snapshot", event: snapshot }];
  for (const [index, entry] of [user, assistant, system].entries()) {
    events.push({ eventId: `parent-${index}`, event: {
      event: "internal_worker", data: {
        worker: child,
        event: { event: "session_entry_committed", data: { entry } },
      },
    } });
  }
  events.push({ eventId: "replayed-user", event: {
    event: "internal_worker", data: { worker: child, event: {
      event: "user_message", data: { entry_id: user.entry_id, segments: user.segments },
    } },
  } });
  const projection = projectConsole(events);
  assertEquals(projection.lines, []);
  const lines = resolveConsoleWorkerView(projection, child.session_id).console.lines;
  assertEquals(lines.map((line) => line.entryId), expectedIds);
  for (const mode of ["normal", "overview"] as const) {
    const visible = projectConsoleLines(lines, mode);
    assertEquals(new Set(visible.map((line) => line.id)).size, visible.length);
    assertEquals(visible.filter((line) => line.body === "same answer").length, 2);
  }
});

Deno.test("committed assistant identity reconciles the live block without text matching", () => {
  const lines = projectConsole([
    {
      eventId: "user-live",
      event: {
        event: "user_message",
        data: {
          entry_id: "user-entry",
          segments: [{ kind: "text", content: "question" }],
        },
      },
    },
    {
      eventId: "assistant-live",
      event: { event: "text_done", data: { text: "final answer" } },
    },
    {
      eventId: "assistant-commit",
      event: {
        event: "session_entry_committed",
        data: {
          entry: {
            entry_id: "assistant-entry",
            timestamp: 7,
            provenance: "model_output",
            kind: "message",
            role: "assistant",
            content: [{ kind: "text", text: "final answer" }],
          },
        },
      },
    },
  ]).lines;
  assertEquals(lines.filter((line) => line.kind === "assistant").length, 1);
  assertEquals(
    lines.find((line) => line.kind === "assistant")?.entryId,
    "assistant-entry",
  );
  assertEquals(
    lines.find((line) => line.kind === "user")?.entryId,
    "user-entry",
  );
});

Deno.test("committed tool identities reconcile one live call block", () => {
  const lines = projectConsole([
    {
      eventId: "tool-live",
      event: {
        event: "tool_call_done",
        data: { id: "call-1", name: "Read", arguments: '{"file_path":"a"}' },
      },
    },
    {
      eventId: "tool-call-commit",
      event: {
        event: "session_entry_committed",
        data: {
          entry: {
            entry_id: "tool-call-entry",
            timestamp: 8,
            provenance: "model_output",
            kind: "tool_call",
            call_id: "call-1",
            name: "Read",
            arguments: '{"file_path":"a"}',
          },
        },
      },
    },
    {
      eventId: "tool-result-live",
      event: {
        event: "tool_result",
        data: {
          id: "call-1",
          summary: "read",
          output: "contents",
          is_error: false,
        },
      },
    },
    {
      eventId: "tool-result-commit",
      event: {
        event: "session_entry_committed",
        data: {
          entry: {
            entry_id: "tool-result-entry",
            timestamp: 9,
            provenance: "tool_output",
            kind: "tool_result",
            call_id: "call-1",
            summary: "read",
            content: "contents",
            is_error: false,
            attachments: [{
              attachment_id: "attachment-1",
              media_type: "image/png",
              byte_len: 5_735_340,
            }],
          },
        },
      },
    },
  ]).lines;

  assertEquals(
    lines.filter((line) => line.toolCall?.id === "call-1").length,
    1,
  );
  assertEquals(lines[0].entryId, "tool-result-entry");
  assertEquals(lines[0].toolCall?.state, "done");
  assertEquals(lines[0].attachments, [{
    attachment_id: "attachment-1",
    media_type: "image/png",
    byte_len: 5_735_340,
  }]);
  assertEquals(
    projectConsoleLines(lines, "normal")[0].attachments,
    lines[0].attachments,
  );
  assertEquals(projectConsoleLines(lines, "overview")[0].kind, "activity");
  assertEquals(projectConsoleLines(lines, "overview")[0].attachments, undefined);
});

Deno.test("image rejection correction updates the existing tool result without duplicate rows", () => {
  const result: SessionSnapshotEntry = {
    kind: "tool_result", entry_id: "result-image", timestamp: 2,
    provenance: "tool_output", call_id: "image", summary: "Attached image", is_error: false,
    attachments: [{ attachment_id: "image-body", media_type: "image/png", byte_len: 100 }],
  };
  const lines = projectConsole([
    { eventId: "call", event: { event: "session_entry_committed", data: { entry: {
      kind: "tool_call", entry_id: "call-image", timestamp: 1, provenance: "model_output",
      call_id: "image", name: "ViewImage", arguments: "{}",
    } } } },
    { eventId: "original", event: { event: "session_entry_committed", data: { entry: result } } },
    { eventId: "correction", event: { event: "session_entry_committed", data: { entry: {
      ...result, timestamp: 3, summary: "Resize or crop and retry ViewImage", is_error: true, attachments: [],
    } } } },
  ]).lines;
  assertEquals(lines.length, 1);
  assertEquals(lines[0].entryId, "result-image");
  assertEquals(lines[0].toolCall?.state, "error");
  assertEquals(lines[0].attachments ?? [], []);
  assert(lines[0].body.includes("Resize or crop"), "show the model recovery instruction");
});

function readHistory(ids: string[], summary: string): ConsoleLine[] {
  const entries = ids.flatMap((id): SessionSnapshotEntry[] => [{
    kind: "tool_call", entry_id: `call-entry-${id}`, timestamp: 1,
    provenance: "model_output", call_id: id, name: "Read",
    arguments: JSON.stringify({ file_path: id }),
  }, {
    kind: "tool_result", entry_id: `result-entry-${id}`, timestamp: 2,
    provenance: "tool_output", call_id: id, summary, content: summary, is_error: false,
  }]);
  return projectSessionHistoryEntries(entries, null);
}

Deno.test("committed history reconciles overlapping Read groups before counting activity", () => {
  const history = readHistory(["a", "b", "c"], "retained");
  for (const ids of [["a", "b", "c"], ["a", "b"], ["b", "c"], ["a", "c"]]) {
    const merged = mergeCommittedHistoryLines(history, readHistory(ids, "current"));
    assertEquals(merged.length, 1);
    assertEquals(merged[0].toolCallCount, 3);
    assertEquals(merged[0].toolCallLines?.map((line) => line.toolCall?.id), ["a", "b", "c"]);
    assertEquals(merged[0].toolCallLines?.map((line) => line.toolCall?.summary),
      ["a", "b", "c"].map((id) => ids.includes(id) ? "current" : "retained"));
    assertEquals(projectOverviewLines(merged)[0].body, "3 files read");
    assertEquals(mergeCommittedHistoryLines(history, merged)[0].toolCallCount, 3);
  }
});

Deno.test("live system items reconcile with committed history by entry identity", () => {
  const item = {
    kind: "resident_summary_refresh",
    body: "Resident memory refresh",
    presentation: { kind: "context" },
  };
  const event: Event = {
    event: "system_item",
    data: { entry_id: "resident-refresh-1", item },
  };
  const current = projectConsole([
    { eventId: "live-1", event },
    { eventId: "live-retry", event },
  ]).lines;
  assertEquals(current.length, 1);
  assertEquals(current[0].entryId, "resident-refresh-1");

  const history = projectSessionHistoryEntries([{
    kind: "system_item",
    entry_id: "resident-refresh-1",
    timestamp: 1,
    provenance: "backend_instruction",
    item_kind: "resident_summary_refresh",
    content: item.body,
    data: item,
  }], null);
  const merged = mergeCommittedHistoryLines(history, current);
  assertEquals(merged.length, 1);
  assertEquals(merged[0].entryId, "resident-refresh-1");
  assertEquals(merged[0].body, item.body);
});

Deno.test("committed history keeps identical run failures with distinct entry identities", () => {
  const message = "the same failure happened again";
  const runError = (entryId: string): SessionSnapshotEntry => ({
    kind: "run_error",
    entry_id: entryId,
    timestamp: 1,
    provenance: "legacy_unknown",
    message,
    failure: "compaction",
  });
  const retained = projectSessionHistoryEntries([runError("run-error-1")], null);
  const current = projectSessionHistoryEntries([runError("run-error-2")], null);

  const merged = mergeCommittedHistoryLines(retained, current);
  assertEquals(merged.map((line) => line.entryId), ["run-error-1", "run-error-2"]);
  assertEquals(merged.map((line) => line.body), [message, message]);
  assertEquals(projectConsoleLines(merged, "normal").length, 2);
  assertEquals(projectConsoleLines(merged, "overview").length, 2);
});

Deno.test("committed history matches tool calls across live and durable result identities", () => {
  const retained: ConsoleLine = {
    ...consoleLine("tool-call-a", "tool"), entryId: "call-entry-a",
    toolCall: { id: "a", name: "Bash", argsStream: "", state: "running" },
  };
  for (const entryId of [undefined, "result-entry-a"]) {
    const current: ConsoleLine = {
      ...retained, entryId,
      toolCall: { ...retained.toolCall!, state: "done", summary: "latest result" },
    };
    const merged = mergeCommittedHistoryLines([retained], [current]);
    assertEquals(merged, [current]);
    assertEquals(projectOverviewLines(merged)[0].body, "ran 1 command");
  }
});

Deno.test("committed history restores retained separators inside compacted Read groups", () => {
  const separator = { ...consoleLine("assistant", "assistant"), entryId: "assistant-entry" };
  const history = [...readHistory(["a"], "retained"), separator, ...readHistory(["b"], "retained")];
  const merged = mergeCommittedHistoryLines(history, readHistory(["a", "b"], "current"));
  assertEquals(merged.map((line) => line.kind), ["tool", "assistant", "tool"]);
  assertEquals(merged.filter((line) => line.kind === "tool").map((line) => line.toolCallCount), [1, 1]);
  assertEquals(projectOverviewLines(merged).map((line) => line.kind), ["activity", "assistant", "activity"]);
});

Deno.test("committed history preserves unmatched current rows in stable entry order", () => {
  const history = [2, 3, 4, 5, 6].flatMap((turn) => {
    const user = consoleLine(`history-user-${turn}`, "user");
    user.entryId = `user-${turn}`;
    const assistant = consoleLine(`history-assistant-${turn}`, "assistant");
    assistant.entryId = `assistant-${turn}`;
    return [user, assistant];
  });
  const current = [1, 2, 3, 4, 5, 6].flatMap((turn) => {
    const user = consoleLine(`current-user-${turn}`, "user");
    user.entryId = `user-${turn}`;
    const assistant = consoleLine(`current-assistant-${turn}`, "assistant");
    assistant.entryId = `assistant-${turn}`;
    return [user, assistant];
  });

  const merged = mergeCommittedHistoryLines(history, current);
  assertEquals(
    merged.map((line) => line.entryId),
    [1, 2, 3, 4, 5, 6].flatMap((turn) => [
      `user-${turn}`,
      `assistant-${turn}`,
    ]),
  );
  assert(
    merged.every((line) => line.id.startsWith("current-")),
    "the ordered current snapshot must remain authoritative for overlapping entries",
  );
});

Deno.test("committed history places omitted retained rows between snapshot anchors", () => {
  const makeLine = (prefix: string, turn: number) => {
    const line = consoleLine(`${prefix}-${turn}`, "user");
    line.entryId = `user-${turn}`;
    return line;
  };
  const history = [2, 3, 4, 5, 6].map((turn) => makeLine("history", turn));
  const current = [1, 2, 6].map((turn) => makeLine("current", turn));

  assertEquals(
    mergeCommittedHistoryLines(history, current).map((line) => line.entryId),
    [1, 2, 3, 4, 5, 6].map((turn) => `user-${turn}`),
  );
});

Deno.test("committed history places current context before an interior first anchor", () => {
  const makeLine = (prefix: string, turn: number) => {
    const line = consoleLine(`${prefix}-${turn}`, "user");
    line.entryId = `user-${turn}`;
    return line;
  };
  const history = [6, 7, 8, 9, 10].map((turn) => makeLine("history", turn));
  const current = [1, 8, 10].map((turn) => makeLine("current", turn));

  assertEquals(
    mergeCommittedHistoryLines(history, current).map((line) => line.entryId),
    [1, 6, 7, 8, 9, 10].map((turn) => `user-${turn}`),
  );
});

Deno.test("committed history places a retained suffix before newer current-only rows", () => {
  const makeLine = (prefix: string, turn: number) => {
    const line = consoleLine(`${prefix}-${turn}`, "user");
    line.entryId = `user-${turn}`;
    return line;
  };
  const history = [2, 3, 4, 5, 6].map((turn) => makeLine("history", turn));
  const current = [1, 2, 7].map((turn) => makeLine("current", turn));

  assertEquals(
    mergeCommittedHistoryLines(history, current).map((line) => line.entryId),
    [1, 2, 3, 4, 5, 6, 7].map((turn) => `user-${turn}`),
  );
});

Deno.test("committed history inserts current live rows after their last stable anchor", () => {
  const historyUser = consoleLine("history-user", "user");
  historyUser.entryId = "user-1";
  const currentUser = consoleLine("current-user", "user");
  currentUser.entryId = "user-1";
  const live = consoleLine("live-assistant", "assistant");
  live.streaming = true;

  assertEquals(
    mergeCommittedHistoryLines([historyUser], [currentUser, live]).map((line) =>
      line.id
    ),
    ["current-user", "live-assistant"],
  );
});

Deno.test("typed Feature invocations remain visible in live and restored user messages", () => {
  const segment = { kind: "feature_invoke" as const, invocation: {
    invocation_id: "invoke-1", identity: "test/run", name: "run",
    arguments: [{ name: "path", value: { kind: "string" as const, value: "資料/a b" } }],
  } };
  assertEquals(segmentsToText([segment]), '/run(path="資料/a b")');
});

Deno.test("internal observation loss fences queued states until a paired parent snapshot", () => {
  for (const shutdown of [false, true]) {
    const projector = createConsoleProjector();
    const worker = {
      session_id: "child",
      name: "child",
      parent_session_id: "parent",
      kind: "sub_worker",
    } as const;
    const state: WorkerStateSnapshot = {
      flow: { kind: "none" },
      state_sequence: 4,
      last_command_id: 0,
      state: { kind: "busy", state: { kind: "run", state: "running" } },
    };
    const event = {
      event: "internal_worker",
      data: {
        worker,
        event: { event: "worker_state", data: { snapshot: state } },
      },
    } as const;
    const before = projector.append([{ eventId: "running", event }]);
    assertEquals(before.internalWorkers[0].console.status, "running");
    const ordinary = projector.append([{
      eventId: "diagnostic",
      event: {
        event: "internal_worker",
        data: {
          worker,
          event: {
            event: "error",
            data: { code: "internal", message: "ordinary diagnostic" },
          },
        },
      },
    }]);
    assertEquals(ordinary.internalWorkers[0].console.status, "running");
    const invalidation: Event = shutdown
      ? {
        event: "internal_worker",
        data: { worker, event: { event: "shutdown" } },
      }
      : { event: "internal_worker_observation_unavailable", data: { worker } };
    let projection = projector.append([{
      eventId: "lost",
      event: invalidation,
    }]);
    assertEquals(projection.internalWorkers[0].console.status, shutdown ? "shutdown" : null);
    assertEquals(before.internalWorkers[0].console.status, "running");
    projection = projector.append([{ eventId: "queued", event }]);
    assertEquals(projection.internalWorkers[0].console.workerState, null);
    const snapshot = snapshotEvent("/repo");
    if (snapshot.event !== "snapshot") {
      throw new Error("snapshot fixture expected");
    }
    snapshot.data.internal_workers = [{
      worker,
      state: null,
      status: "running",
      session: canonicalSession([]),
      in_flight: { blocks: [] },
      internal_workers: [],
    }];
    projector.append([{ eventId: "reconnect-unavailable", event: snapshot }]);
    projection = projector.append([{
      eventId: "queued-after-reconnect",
      event,
    }]);
    assertEquals(projection.internalWorkers[0].console.status, null);
    snapshot.data.internal_workers[0].state = state;
    projection = projector.append([{
      eventId: "reconnect-current",
      event: snapshot,
    }]);
    assertEquals(projection.internalWorkers[0].console.status, "running");
  }
});

function orderedChildSnapshot(
  sessionId: string,
  state: WorkerStateSnapshot | null,
  children: NonNullable<SnapshotEvent["data"]["internal_workers"]> = [],
): NonNullable<SnapshotEvent["data"]["internal_workers"]>[number] {
  return {
    worker: {
      session_id: sessionId,
      name: sessionId,
      parent_session_id: null,
      kind: "sub_worker",
    },
    state,
    status: "running",
    session: canonicalSession([]),
    in_flight: { blocks: [] },
    internal_workers: children,
  };
}

function sequencedState(
  sequence: number,
  status: WorkerStatus,
  marker?: string,
): WorkerStateSnapshot {
  return {
    ...workerState(status),
    state_sequence: sequence,
    last_finished_submission_request_id: marker,
  };
}

function parentWithChildren(
  children: NonNullable<SnapshotEvent["data"]["internal_workers"]>,
  sequence = 0,
): SnapshotEvent {
  const snapshot = snapshotEvent("/repo") as SnapshotEvent;
  snapshot.data.state = sequencedState(sequence, "idle");
  snapshot.data.internal_workers = children;
  return snapshot;
}

Deno.test("restore diagnostics replace and clear on the accessible parent without fake sessions", () => {
  const projector = createConsoleProjector();
  const child = orderedChildSnapshot("readable-child-session", sequencedState(1, "idle"));
  child.sub_worker_restore_diagnostics = [{
    child_id: "grandchild-registry-id", name: "unavailable-grandchild", error: "manifest missing",
  }];
  const snapshot = parentWithChildren([child], 1);
  snapshot.data.sub_worker_restore_diagnostics = [{
    child_id: "child-registry-id", name: "unavailable-child", error: "metadata corrupt",
  }];
  const before = projector.append([{ eventId: "restore-initial", event: snapshot }]);
  const diagnostics = (projection: typeof before) => projection.lines.filter(
    (line) => line.title === "SubWorker restore unavailable",
  );
  assertEquals(diagnostics(before).length, 1);
  assertEquals(diagnostics(before)[0].body,
    "unavailable-child (child-registry-id) — Not runnable; Session history and controls unavailable.\nmetadata corrupt");
  assertEquals(before.internalWorkers.map((worker) => worker.worker.session_id), ["readable-child-session"]);
  assertEquals(diagnostics(before.internalWorkers[0].console)[0].body,
    "unavailable-grandchild (grandchild-registry-id) — Not runnable; Session history and controls unavailable.\nmanifest missing");
  assertEquals(before.internalWorkers[0].console.internalWorkers, []);
  assertEquals(diagnostics(before)[0].alert, undefined);

  snapshot.data.sub_worker_restore_diagnostics[0].error = "metadata still missing";
  const replaced = projector.append([{ eventId: "restore-replaced", event: snapshot }]);
  assertEquals(diagnostics(replaced).length, 1);
  assertEquals(diagnostics(replaced)[0].body.includes("metadata still missing"), true);
  assertEquals(diagnostics(replaced)[0].body.includes("metadata corrupt"), false);
  assertEquals(diagnostics(before)[0].body.includes("metadata corrupt"), true);

  delete snapshot.data.sub_worker_restore_diagnostics;
  child.sub_worker_restore_diagnostics = [];
  const cleared = projector.append([{ eventId: "restore-cleared", event: snapshot }]);
  assertEquals(diagnostics(cleared), []);
  assertEquals(diagnostics(cleared.internalWorkers[0].console), []);
  assertEquals(cleared.internalWorkers.length, 1);
});

Deno.test("full parent snapshots preserve independent child and nested completion observations", () => {
  for (const parentSequence of [0, 100]) {
    const projector = createConsoleProjector();
    const grandchild = orderedChildSnapshot(
      "grandchild",
      sequencedState(30, "running"),
    );
    const child = orderedChildSnapshot("child", sequencedState(3, "running"), [
      grandchild,
    ]);
    const initial = parentWithChildren([child]);
    projector.append([{ eventId: "initial", event: initial }]);
    const childDone = sequencedState(4, "idle", "child-finished");
    const grandchildDone = sequencedState(31, "idle", "grandchild-finished");
    const before = projector.append([
      {
        eventId: "child-done",
        event: {
          event: "internal_worker",
          data: {
            worker: child.worker,
            event: { event: "worker_state", data: { snapshot: childDone } },
          },
        },
      },
      {
        eventId: "grandchild-done",
        event: {
          event: "internal_worker",
          data: {
            worker: child.worker,
            event: {
              event: "internal_worker",
              data: {
                worker: grandchild.worker,
                event: {
                  event: "worker_state",
                  data: { snapshot: grandchildDone },
                },
              },
            },
          },
        },
      },
    ]);
    // 子のsequenceより新しい親も、子の鮮度を保証しない。
    const after = projector.append([{
      eventId: "overlap",
      event: parentWithChildren([child], parentSequence),
    }]);
    assertEquals(after.internalWorkers[0].console.workerState, childDone);
    assertEquals(after.internalWorkers[0].console.status, "idle");
    assertEquals(
      after.internalWorkers[0].console.internalWorkers[0].console.workerState,
      grandchildDone,
    );
    assertEquals(before.internalWorkers[0].console.workerState, childDone);
    const advanced = projector.append([{
      eventId: "fresh",
      event: parentWithChildren([
        orderedChildSnapshot(
          "child",
          sequencedState(5, "running", "child-finished"),
          [grandchild],
        ),
      ], parentSequence),
    }]);
    assertEquals(advanced.internalWorkers[0].console.status, "running");
    assertEquals(
      advanced.internalWorkers[0].console.workerState?.state_sequence,
      5,
    );
    assertEquals(
      advanced.internalWorkers[0].console.internalWorkers[0].console
        .workerState,
      grandchildDone,
    );
  }
});

Deno.test("None and invalidation retain child fences until a current paired snapshot", () => {
  for (const loss of ["none", "unavailable", "shutdown"] as const) {
    const projector = createConsoleProjector();
    const grandchild = orderedChildSnapshot(
      "grandchild",
      sequencedState(40, "idle", "nested-done"),
    );
    const child = orderedChildSnapshot(
      "child",
      sequencedState(4, "idle", "done"),
      [grandchild],
    );
    projector.append([{
      eventId: "initial",
      event: parentWithChildren([child]),
    }]);
    const lost: Event = loss === "none"
      ? parentWithChildren([orderedChildSnapshot("child", null, [grandchild])])
      : loss === "unavailable"
      ? {
        event: "internal_worker_observation_unavailable",
        data: { worker: child.worker },
      }
      : {
        event: "internal_worker",
        data: { worker: child.worker, event: { event: "shutdown" } },
      };
    projector.append([{ eventId: "lost", event: lost }]);
    const stale = projector.append([{
      eventId: "stale-paired",
      event: parentWithChildren([
        orderedChildSnapshot("child", sequencedState(3, "running"), [
          grandchild,
        ]),
      ]),
    }]);
    assertEquals(stale.internalWorkers[0].console.workerState, null);
    assertEquals(stale.internalWorkers[0].console.observationStateSequence, 4);
    assertEquals(
      stale.internalWorkers[0].console.internalWorkers[0].console.workerState,
      null,
    );
    const lateSnapshot = parentWithChildren([grandchild]);
    lateSnapshot.data.state = sequencedState(99, "running");
    for (
      const event of [
        {
          event: "worker_state",
          data: { snapshot: sequencedState(99, "running") },
        },
        lateSnapshot,
        {
          event: "error",
          data: { code: "internal", message: "diagnostic only" },
        },
      ] as Event[]
    ) {
      const late = projector.append([{
        eventId: "late",
        event: {
          event: "internal_worker",
          data: { worker: child.worker, event },
        },
      }]);
      assertEquals(late.internalWorkers[0].console.workerState, null);
      assertEquals(late.internalWorkers[0].console.observationStateSequence, 4);
    }
    // Noneもhigh-waterを消さない。上の拒否されたseq99はfenceを進めない。
    projector.append([{
      eventId: "none-again",
      event: parentWithChildren([
        orderedChildSnapshot("child", null, [grandchild]),
      ]),
    }]);
    const recovered = projector.append([{
      eventId: "paired-current",
      event: parentWithChildren([child]),
    }]);
    assertEquals(recovered.internalWorkers[0].console.workerState, child.state);
    assertEquals(
      recovered.internalWorkers[0].console.observationUnavailable,
      false,
    );
    assertEquals(
      recovered.internalWorkers[0].console.internalWorkers[0].console
        .workerState,
      grandchild.state,
    );
    const newer = projector.append([{
      eventId: "paired-newer",
      event: parentWithChildren([
        orderedChildSnapshot("child", sequencedState(5, "running"), [
          grandchild,
        ]),
      ]),
    }]);
    assertEquals(
      newer.internalWorkers[0].console.workerState?.state_sequence,
      5,
    );
  }
});

Deno.test("snapshot reconciliation keeps session replacement and terminal removal semantics", () => {
  const projector = createConsoleProjector();
  const old = orderedChildSnapshot(
    "old",
    sequencedState(100, "idle", "old-done"),
  );
  projector.append([{ eventId: "old", event: parentWithChildren([old]) }]);
  projector.append([{
    eventId: "remove",
    event: { event: "internal_worker_removed", data: { worker: old.worker } },
  }]);
  const late = projector.append([{
    eventId: "late",
    event: {
      event: "internal_worker",
      data: {
        worker: old.worker,
        event: {
          event: "worker_state",
          data: { snapshot: sequencedState(101, "running") },
        },
      },
    },
  }]);
  assertEquals(late.internalWorkers.length, 0);
  const replacement = orderedChildSnapshot(
    "replacement",
    sequencedState(1, "running"),
  );
  replacement.worker.name = old.worker.name;
  const current = projector.append([{
    eventId: "replacement",
    event: parentWithChildren([replacement]),
  }]);
  assertEquals(
    current.internalWorkers[0].console.workerState,
    replacement.state,
  );
  const restored = projector.append([{
    eventId: "authoritative",
    event: parentWithChildren([old]),
  }]);
  assertEquals(restored.internalWorkers[0].console.workerState, old.state);
  assertEquals(restored.removedInternalWorkers, {});
});

Deno.test("nested None stays authoritative independently of a newer parent child state", () => {
  const projector = createConsoleProjector();
  const done = sequencedState(40, "idle", "nested-done");
  const nested = orderedChildSnapshot("nested", done);
  const parent = (state: WorkerStateSnapshot | null, sequence: number) =>
    parentWithChildren([
      orderedChildSnapshot("child", sequencedState(sequence, "running"), [
        orderedChildSnapshot("nested", state),
      ]),
    ]);
  projector.append([{ eventId: "initial", event: parent(done, 1) }]);
  const unavailable = projector.append([{
    eventId: "nested-none",
    event: parent(null, 2),
  }]);
  assertEquals(unavailable.internalWorkers[0].console.status, "running");
  assertEquals(
    unavailable.internalWorkers[0].console.internalWorkers[0].console.status,
    null,
  );
  const stale = projector.append([{
    eventId: "nested-stale",
    event: parent(sequencedState(39, "running"), 3),
  }]);
  assertEquals(stale.internalWorkers[0].console.workerState?.state_sequence, 3);
  assertEquals(
    stale.internalWorkers[0].console.internalWorkers[0].console.workerState,
    null,
  );
  const late = projector.append([{
    eventId: "nested-late",
    event: {
      event: "internal_worker",
      data: {
        worker: stale.internalWorkers[0].worker,
        event: {
          event: "internal_worker",
          data: {
            worker: nested.worker,
            event: {
              event: "worker_state",
              data: { snapshot: sequencedState(99, "running") },
            },
          },
        },
      },
    },
  }]);
  assertEquals(
    late.internalWorkers[0].console.internalWorkers[0].console.workerState,
    null,
  );
  const recovered = projector.append([{
    eventId: "nested-recovered",
    event: parent(done, 4),
  }]);
  assertEquals(
    recovered.internalWorkers[0].console.internalWorkers[0].console.workerState,
    done,
  );
});

Deno.test("discovery metadata preserves selected body, inflight and descendant placement across reloads", () => {
  const projector = createConsoleProjector();
  const nested = orderedChildSnapshot("nested", null);
  nested.session = null;
  nested.worker.parent_session_id = "child";
  const discovery = orderedChildSnapshot("child", null, [nested]);
  discovery.session = null;
  projector.append([{ eventId: "root", event: parentWithChildren([discovery]) }]);
  const selected = { ...discovery, session: canonicalSession([]), internal_workers: [] };
  projector.append([{ eventId: "selected", internalSessionId: "child",
    event: { event: "internal_worker_snapshot", data: { snapshot: selected } } }]);
  projector.append([{ eventId: "live", internalSessionId: "child",
    event: { event: "text_delta", data: { text: "inflight body" } } }]);
  const before = projector.snapshot().internalWorkers[0].console.lines;
  const refreshed = projector.append([{ eventId: "discovery-refresh",
    event: { event: "internal_worker_snapshot", data: { snapshot: discovery } } }]);
  assertEquals(refreshed.internalWorkers[0].console.lines, before);
  assertEquals(consoleWorkerViews(refreshed).map(view => view.sessionId), [null, "child", "nested"]);
  projector.append([{ eventId: "nested-live-discovery", event: {
    event: "internal_worker_snapshot", data: { snapshot: { ...nested, worker: { ...nested.worker, name: "renamed" } } },
  } }]);
  assertEquals(projector.snapshot().internalWorkers.length, 1);
  assertEquals(consoleWorkerViews(projector.snapshot())[2].label, "child / renamed");
  const reloaded = projector.append([{ eventId: "selected-reload", internalSessionId: "child",
    event: { event: "internal_worker_snapshot", data: { snapshot: selected } } }]);
  assertEquals(reloaded.internalWorkers[0].console.lines, []);
  assertEquals(consoleWorkerViews(reloaded).map(view => view.sessionId), [null, "child", "nested"]);
  assertEquals(reloaded.internalWorkers[0].console.workerState, null);
});

Deno.test("live model Greeting updates footer metadata without replacing transcript or Worker state", () => {
  const snapshot = snapshotEvent("/repo", [
    { kind: "message", role: "user", content: [{ kind: "text", text: "Keep the conversation" }] },
  ]) as SnapshotEvent;
  snapshot.data.greeting = { ...snapshot.data.greeting, model: "old-model", context_window: 200000, context_usage: { tokens: 2400, source: "estimated" } };
  const applied: SessionSnapshotEntry = { kind: "config_applied", entry_id: "live-model-boundary", timestamp: 2, provenance: "legacy_unknown", key: "core.model", previous: "old-model", value: "new-model" };
  const prefix: ConsoleEventInput[] = [
    { eventId: "snapshot", event: snapshot },
    { eventId: "committed", event: { event: "session_entry_committed", data: { entry: applied } } },
  ];
  const before = projectConsole(prefix);
  const greeting = { ...snapshot.data.greeting, model: "new-model", context_window: 32000, context_usage: { tokens: 1800, source: "estimated" as const } };
  const projector = createConsoleProjector();
  projector.append(prefix);
  const live = projector.append([{ eventId: "model-greeting", event: { event: "greeting", data: { greeting } } }]);
  assertEquals(live.lines, before.lines);
  assertEquals(live.workerState, before.workerState);
  assertEquals(live.tasks, before.tasks);
  assertEquals(live.workerMetadata, { model: "new-model", reasoning: null, contextWindow: 32000, contextTokens: 1800, contextSource: "estimated" });
  const reconnected = projectConsole([{ eventId: "reconnect", event: { ...snapshot, data: { ...snapshot.data, greeting } } }]);
  assertEquals(live.workerMetadata, reconnected.workerMetadata);
  const measured = projector.append([{ eventId: "new-context", event: { event: "context_usage", data: { usage: { tokens: 2000, source: "measured" } } } }]);
  assertEquals(measured.workerMetadata?.contextWindow, 32000);
  assertEquals(measured.workerMetadata?.contextTokens, 2000);
});
