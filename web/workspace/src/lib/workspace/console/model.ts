/** Session snapshotとprotocolイベントからtranscriptの表示projectionを構築する。
 * Overview／Normalは表示だけを変え、保存履歴やWorker状態の根拠を変更しない。
 * 実行状態はWorker snapshotで更新し、stream表示とWebSocket接続状態から推測しない。
 */
import type {
  Alert,
  CommandEvent,
  CommandSnapshot,
  CommandStreamSlice,
  ContextUsage,
  Event as ProtocolEvent,
  Greeting,
  InFlightBlock,
  InFlightCompaction,
  InFlightToolCallState,
  InternalWorkerRef,
  InternalWorkerSnapshot,
  ReasoningConfig,
  Segment,
  SessionSnapshotEntry,
  SessionToolAttachment,
  SubWorkerRestoreDiagnostic,
  WorkerState,
  WorkerStateSnapshot,
  WorkerStatus,
} from "#lib/generated/protocol.ts";
import { invocationInput } from "./composer-invocation.ts";
import { configValueLabel } from "./worker-config.ts";
import {
  attachAlertInFlightAnchor,
  deduplicateAlertLines,
  orderAlertLines,
  resolveCommittedAlertAnchors,
} from "./alert-order.ts";
import { stringify as stringifyYaml } from "yaml";
import {
  applyRunActivityEvent,
  emptyRunActivityStats,
  formatRunElapsedCompact,
  formatRunTokens,
  restoredRunActivity,
  type RunActivityStats,
} from "./run-status.ts";
import {
  applyTaskSnapshotText,
  applyTaskToolCall,
  type ConsoleTask,
} from "./tasks.ts";

export type ConsoleLineKind =
  | "user"
  | "assistant"
  | "thinking"
  | "tool"
  | "activity"
  | "task_reminder"
  | "run_stats"
  | "status"
  | "error"
  | "usage"
  | "system";

type ToolCallState =
  | "pending"
  | "streaming_args"
  | "running"
  | "done"
  | "error";

type ToolCallView = {
  id: string;
  name: string;
  argsStream: string;
  arguments?: string;
  state: ToolCallState;
  summary?: string;
  output?: string | null;
  isError?: boolean;
  cwd?: string | null;
  command?: CommandSnapshot;
  attachments?: SessionToolAttachment[];
};

export type ConsoleDiffLine = {
  kind: "context" | "add" | "remove";
  oldNumber?: number;
  newNumber?: number;
  content: string;
};

export type ConsoleViewMode = "overview" | "normal";

export type ConsoleCompaction = {
  phase?: InFlightCompaction["phase"];
  startedAtMs: number;
  internalWorkerSessionId?: string;
  activity: string[];
};

export type ConsoleLine = {
  id: string;
  kind: ConsoleLineKind;
  title: string;
  body: string;
  expandedBody?: string;
  toolCallLabel?: string;
  toolStatus?: string;
  detail?: string;
  compaction?: ConsoleCompaction;
  diff?: ConsoleDiffLine[];
  eventId?: string | null;
  /** Stable durable identity when this line originates from a committed entry. */
  entryId?: string;
  /** Calls/results can share a row while retaining distinct durable anchors. */
  sourceEntryIds?: string[];
  /** Durable creation time or first live observation; never reconnect time for Alerts. */
  timestampMs?: number;
  /** Live-Worker block identity, retained through committed-row replacement. */
  inFlightBlockId?: number;
  source: "event";
  streaming?: boolean;
  error?: boolean;
  toolCall?: ToolCallView;
  attachments?: SessionToolAttachment[];
  /** Number of calls represented by a lower-level aggregate line. */
  toolCallCount?: number;
  /** Original Read rows, retained so history can reconcile before aggregation. */
  toolCallLines?: ConsoleLine[];
  /** Typed `SystemItem.kind` used by presentation-only projections. */
  systemItemKind?: string;
  /** Original protocol Alert, retained for chronology and Alert-specific presentation. */
  alert?: Alert;
};

export type InternalWorkerProjection = {
  worker: InternalWorkerRef;
  status?: WorkerStatus;
  console: ConsoleProjection;
};

export type ConsoleViewScroll = {
  top: number;
  autoFollow: boolean;
};

export function resolveConsoleViewScrollTop(
  state: ConsoleViewScroll | undefined,
  scrollHeight: number,
  clientHeight: number,
): number {
  if (!state || state.autoFollow) return scrollHeight;
  return Math.min(state.top, Math.max(0, scrollHeight - clientHeight));
}

export type ConsoleWorkerView = {
  sessionId: string | null;
  label: string;
  console: ConsoleProjection;
  retained?: boolean;
};

export function consoleWorkerViews(
  projection: ConsoleProjection,
): ConsoleWorkerView[] {
  const children: { worker: InternalWorkerProjection; label: string }[] = [];
  function visit(console: ConsoleProjection, path: string[]) {
    for (const worker of console.internalWorkers) {
      if (worker.worker.kind !== "sub_worker") continue;
      const names = [...path, worker.worker.name || "subworker"];
      children.push({ worker, label: names.join(" / ") });
      visit(worker.console, names);
    }
  }
  visit(projection, []);
  const labels = children.map((child) => child.label);
  const labelCounts = new Map<string, number>();
  for (const label of labels) {
    labelCounts.set(label, (labelCounts.get(label) ?? 0) + 1);
  }
  return [
    { sessionId: null, label: "main", console: projection },
    ...children.map(({ worker }, index) => {
      const label = labels[index] ?? "subworker";
      return {
        sessionId: worker.worker.session_id,
        label: labelCounts.get(label) === 1
          ? label
          : `${label} · ${worker.worker.session_id.slice(-6)}`,
        console: worker.console,
        retained: worker.status === "stopped",
      };
    }),
  ];
}

export function resolveConsoleWorkerView(
  projection: ConsoleProjection,
  selectedSessionId: string | null,
): ConsoleWorkerView {
  const views = consoleWorkerViews(projection);
  return views.find((view) => view.sessionId === selectedSessionId) ?? views[0];
}

export type ConsoleWorkerMetadata = {
  model: string | null;
  reasoning: ReasoningConfig | null;
  contextWindow: number | null;
  contextTokens: number | null;
  contextSource: "measured" | "estimated" | null;
};

export type ConsoleProjection = {
  lines: ConsoleLine[];
  tasks: ConsoleTask[];
  taskNextId: number;
  /** Task calls arrive both live and committed; apply each call only once. */
  appliedTaskCallIds: ReadonlySet<string>;
  status: string | null;
  workerState: WorkerStateSnapshot | null;
  observationUnavailable: boolean;
  /** None／無効化後も同一sessionの古い観測を拒否するhigh-water。 */
  observationStateSequence: number;
  compaction: InFlightCompaction | null;
  usage: string | null;
  runActivity: RunActivityStats;
  cwd: string | null;
  workerMetadata: ConsoleWorkerMetadata | null;
  lastEventId: string | null;
  internalWorkers: InternalWorkerProjection[];
  /** Terminal child-session fences, reset only by an authoritative snapshot. */
  removedInternalWorkers: Record<string, true>;
};

export type WorkerTarget = {
  runtime_id: string;
  worker_id: string;
};

export type ConsoleEventInput = {
  eventId: string;
  event: ProtocolEvent;
  observedAtMs?: number;
  /** Session selected on an independent subscription, never a Runtime Worker. */
  internalSessionId?: string;
};

export function isConsoleProjectionEvent(event: ProtocolEvent): boolean {
  return event.event !== "completions";
}

function workerStatusFromState(snapshot: WorkerStateSnapshot): WorkerStatus {
  if (snapshot.state.kind === "idle") return "idle";
  if (
    snapshot.state.state.kind === "run" &&
    snapshot.state.state.state === "paused"
  ) return "paused";
  return "running";
}

function safeTokenCount(value: unknown, allowZero = true): number | null {
  return typeof value === "number" && Number.isSafeInteger(value) &&
      (allowZero ? value >= 0 : value > 0)
    ? value
    : null;
}

function metadataFromGreeting(greeting: Greeting): ConsoleWorkerMetadata {
  const contextWindow = safeTokenCount(greeting.context_window, false);
  const typedTokens = safeTokenCount(greeting.context_usage?.tokens);
  const legacyTokens = contextWindow === null
    ? null
    : safeTokenCount(greeting.context_tokens);
  const model = greeting.model.trim();
  return {
    model: model.length > 0 ? model : null,
    reasoning: greeting.reasoning ?? null,
    contextWindow,
    contextTokens: typedTokens ?? legacyTokens,
    contextSource: typedTokens !== null
      ? greeting.context_usage?.source ?? null
      : legacyTokens !== null
      ? "estimated"
      : null,
  };
}

function metadataWithUsage(
  metadata: ConsoleWorkerMetadata | null,
  inputTokens: number | null | undefined,
): ConsoleWorkerMetadata {
  const tokens = safeTokenCount(inputTokens);
  return {
    model: metadata?.model ?? null,
    reasoning: metadata?.reasoning ?? null,
    contextWindow: metadata?.contextWindow ?? null,
    contextTokens: tokens,
    contextSource: tokens === null ? null : "measured",
  };
}

function metadataWithContextUsage(
  metadata: ConsoleWorkerMetadata | null,
  usage: ContextUsage | null | undefined,
): ConsoleWorkerMetadata {
  const tokens = safeTokenCount(usage?.tokens);
  return {
    model: metadata?.model ?? null,
    reasoning: metadata?.reasoning ?? null,
    contextWindow: metadata?.contextWindow ?? null,
    contextTokens: tokens,
    contextSource: tokens === null ? null : usage?.source ?? null,
  };
}

function metadataWithoutContext(
  metadata: ConsoleWorkerMetadata | null,
): ConsoleWorkerMetadata | null {
  return metadata && {
    ...metadata,
    contextTokens: null,
    contextSource: null,
  };
}

export function emptyConsoleProjection(): ConsoleProjection {
  return {
    lines: [],
    tasks: [],
    taskNextId: 1,
    appliedTaskCallIds: new Set(),
    status: null,
    workerState: null,
    observationUnavailable: false,
    observationStateSequence: 0,
    compaction: null,
    usage: null,
    runActivity: emptyRunActivityStats(),
    cwd: null,
    workerMetadata: null,
    lastEventId: null,
    internalWorkers: [],
    removedInternalWorkers: {},
  };
}

export function projectConsole(
  events: ConsoleEventInput[] = [],
): ConsoleProjection {
  const projection = events.reduce(
    applyProtocolEvent,
    emptyConsoleProjection(),
  );
  return projectVisibleConsole(projection);
}

export function createConsoleProjector() {
  let projection = emptyConsoleProjection();
  return {
    reset(): ConsoleProjection {
      projection = emptyConsoleProjection();
      return projectVisibleConsole(projection);
    },
    append(events: ConsoleEventInput[]): ConsoleProjection {
      for (const event of events) {
        projection = applyProtocolEvent(projection, event);
      }
      return projectVisibleConsole(projection);
    },
    snapshot(): ConsoleProjection {
      return projectVisibleConsole(projection);
    },
  };
}

export function mergeCommittedHistoryLines(
  history: ConsoleLine[],
  current: ConsoleLine[],
): ConsoleLine[] {
  const historySource = history.flatMap((line) => line.toolCallLines ?? [line]);
  const currentSource = current.flatMap((line) => line.toolCallLines ?? [line]);
  const alerts = [...historySource, ...currentSource].filter((line) =>
    line.alert
  );
  const durableRows = new Map(
    historySource.filter((line) => !line.alert)
      .map((line) => [historyLineKey(line), line]),
  );
  const merged = mergeHistorySourceLines(
    historySource.filter((line) => !line.alert),
    currentSource.filter((line) => !line.alert).map((line) => {
      const key = historyLineKey(line);
      const durable = key ? durableRows.get(key) : undefined;
      if (!durable) return line;
      if (line.kind === "run_stats") return durable;
      // Keep the current row authoritative; borrow durable metadata only when
      // needed to place Alerts against a live or partially restored tool row.
      if (alerts.length === 0) return line;
      return {
        ...line,
        entryId: line.entryId ?? durable.entryId,
        sourceEntryIds: [
          ...new Set([
            ...(durable.sourceEntryIds ?? []),
            ...(durable.entryId ? [durable.entryId] : []),
            ...(line.sourceEntryIds ?? []),
            ...(line.entryId ? [line.entryId] : []),
          ]),
        ],
        timestampMs: line.entryId
          ? line.timestampMs ?? durable.timestampMs
          : durable.timestampMs ?? line.timestampMs,
      };
    }),
  );
  return aggregateReadToolLines(orderAlertLines([
    ...merged,
    ...alerts,
  ]));
}

function historyLineKey(line: ConsoleLine): string | undefined {
  // Calls and results have different entry IDs but update the same tool row.
  if (line.toolCall) return `tool:${line.toolCall.id}`;
  return line.entryId ? `entry:${line.entryId}` : undefined;
}

function mergeHistorySourceLines(
  history: ConsoleLine[],
  current: ConsoleLine[],
): ConsoleLine[] {
  const currentKeys = new Set(
    current.map(historyLineKey).filter((id): id is string => Boolean(id)),
  );
  const historyPositions = new Map<string, number>();
  history.forEach((line, index) => {
    const key = historyLineKey(line);
    if (key && !historyPositions.has(key)) {
      historyPositions.set(key, index);
    }
  });

  // Use stable entries that occur in the same order in both projections as
  // anchors. History-only rows are inserted in their retained interval, while
  // current-only rows retain the snapshot's authoritative order. This handles
  // Compact snapshots that preserve only a non-contiguous subset of context.
  const anchors: Array<{ history: number; current: number }> = [];
  let lastHistoryIndex = -1;
  current.forEach((line, currentIndex) => {
    const key = historyLineKey(line);
    const historyIndex = key ? historyPositions.get(key) : undefined;
    if (historyIndex !== undefined && historyIndex > lastHistoryIndex) {
      anchors.push({ history: historyIndex, current: currentIndex });
      lastHistoryIndex = historyIndex;
    }
  });

  if (anchors.length === 0) {
    return [
      ...history.filter((line) => {
        const key = historyLineKey(line);
        return key === undefined || !currentKeys.has(key);
      }),
      ...current,
    ];
  }

  const merged: ConsoleLine[] = [];
  let historyCursor = 0;
  let currentCursor = 0;
  const appendHistoryInterval = (end: number) => {
    for (; historyCursor < end; historyCursor += 1) {
      const line = history[historyCursor]!;
      const key = historyLineKey(line);
      if (key === undefined || !currentKeys.has(key)) {
        merged.push(line);
      }
    }
  };
  for (const [index, anchor] of anchors.entries()) {
    if (index === 0) {
      // Current rows before the first shared entry can be older retained
      // context that the newest history page starts after.
      merged.push(...current.slice(currentCursor, anchor.current));
      appendHistoryInterval(anchor.history);
    } else {
      appendHistoryInterval(anchor.history);
      merged.push(...current.slice(currentCursor, anchor.current));
    }
    merged.push(current[anchor.current]!);
    historyCursor = anchor.history + 1;
    currentCursor = anchor.current + 1;
  }
  appendHistoryInterval(history.length);
  merged.push(...current.slice(currentCursor));
  return merged;
}

export function projectSessionHistoryEntries(
  entries: SessionSnapshotEntry[],
  cwd: string | null,
): ConsoleLine[] {
  return projectVisibleConsole(
    snapshotProjectionFromSession("history", { entries }, cwd),
  ).lines;
}

export function projectVisibleConsole(
  projection: ConsoleProjection,
): ConsoleProjection {
  return {
    ...projection,
    lines: aggregateReadToolLines(orderAlertLines(projection.lines)),
    internalWorkers: projection.internalWorkers.map((worker) => ({
      ...worker,
      console: projectVisibleConsole(worker.console),
    })),
  };
}

function isOverviewThinkingLine(line: ConsoleLine): boolean {
  return line.kind === "thinking";
}

function representedToolCallCount(line: ConsoleLine): number {
  return Math.max(1, line.toolCallCount ?? 1);
}

function overviewToolActivityLine(group: ConsoleLine[]): ConsoleLine {
  const first = group[0]!;
  const last = group[group.length - 1]!;
  let readCount = 0;
  let searchCount = 0;
  let commandCount = 0;
  let editCount = 0;
  let writeCount = 0;
  let additions = 0;
  let deletions = 0;
  let failedCount = 0;
  let activeCount = 0;
  let readActive = false;
  let searchActive = false;
  let commandActive = false;
  let editActive = false;
  let writeActive = false;
  const otherCounts = new Map<string, number>();

  for (const line of group) {
    const count = representedToolCallCount(line);
    const name = line.toolCall?.name ?? "Tool";
    const state = line.toolCall?.state;
    if (state === "error" || line.error || line.toolCall?.isError) {
      failedCount += count;
    }
    const callActive = state === "pending" || state === "streaming_args" ||
      state === "running";
    if (callActive) activeCount += count;

    switch (name) {
      case "Read":
        readCount += count;
        readActive ||= callActive;
        break;
      case "Glob":
      case "Grep":
      case "WebSearch":
      case "SearchSessionEntries":
        searchCount += count;
        searchActive ||= callActive;
        break;
      case "Bash":
        commandCount += count;
        commandActive ||= callActive;
        break;
      case "Edit":
        editCount += count;
        editActive ||= callActive;
        if (state === "done") {
          additions += line.diff?.filter((diff) =>
            diff.kind === "add"
          ).length ?? 0;
          deletions += line.diff?.filter((diff) =>
            diff.kind === "remove"
          ).length ?? 0;
        }
        break;
      case "Write":
        writeCount += count;
        writeActive ||= callActive;
        break;
      default:
        otherCounts.set(name, (otherCounts.get(name) ?? 0) + count);
        break;
    }
  }

  const active = activeCount > 0;
  const primary: string[] = [];
  if (readCount > 0) {
    primary.push(
      readActive
        ? `reading ${readCount} file${readCount === 1 ? "" : "s"}`
        : `${readCount} file${readCount === 1 ? "" : "s"} read`,
    );
  }
  if (searchCount > 0) {
    primary.push(
      searchActive
        ? `searching ${searchCount} time${searchCount === 1 ? "" : "s"}`
        : `searched ${searchCount} time${searchCount === 1 ? "" : "s"}`,
    );
  }
  if (commandCount > 0) {
    primary.push(
      commandActive
        ? `running ${commandCount} command${commandCount === 1 ? "" : "s"}`
        : `ran ${commandCount} command${commandCount === 1 ? "" : "s"}`,
    );
  }
  for (
    const [name, count] of [...otherCounts].sort(([left], [right]) =>
      left.localeCompare(right)
    )
  ) {
    primary.push(count === 1 ? name : `${count} ${name}`);
  }

  const changes: string[] = [];
  if (editCount > 0) {
    if (editActive) {
      changes.push(`editing ${editCount} file${editCount === 1 ? "" : "s"}`);
    } else if (additions > 0 || deletions > 0) {
      changes.push(`edited +${additions}/-${deletions}`);
    } else {
      changes.push(`edited ${editCount} file${editCount === 1 ? "" : "s"}`);
    }
  }
  if (writeCount > 0) {
    changes.push(
      writeActive
        ? `writing ${writeCount} file${writeCount === 1 ? "" : "s"}`
        : `wrote ${writeCount} file${writeCount === 1 ? "" : "s"}`,
    );
  }
  if (failedCount > 0) changes.push(`${failedCount} failed`);

  return {
    id: `activity-${first.id}-${last.id}`,
    kind: "activity",
    title: "Activity",
    body: [primary.join("・"), ...changes].filter(Boolean).join("\n"),
    source: "event",
    streaming: active,
    error: false,
  };
}

/**
 * Builds the overview-only Console presentation. Protocol projection retains
 * full tool and thinking state for reconciliation, but the visible history
 * hides thinking and folds each uninterrupted tool run into one activity.
 */
export function projectOverviewLines(lines: ConsoleLine[]): ConsoleLine[] {
  const overview: ConsoleLine[] = [];
  let toolGroup: ConsoleLine[] = [];

  const flushTools = () => {
    if (toolGroup.length === 0) return;
    overview.push(overviewToolActivityLine(toolGroup));
    toolGroup = [];
  };

  for (const line of lines) {
    if (line.systemItemKind === "task_reminder") continue;
    if (isOverviewThinkingLine(line)) continue;
    if (line.kind === "tool" && line.toolCall) {
      toolGroup.push(line);
      continue;
    }
    flushTools();
    overview.push(line);
  }
  flushTools();
  return overview;
}

export function projectNormalLines(lines: ConsoleLine[]): ConsoleLine[] {
  return lines.map((line) => {
    if (line.systemItemKind !== "task_reminder") return line;
    const first = line.body
      .split("\n")
      .map((part) => part.trim())
      .find(Boolean);
    return {
      ...line,
      kind: "task_reminder",
      title: "Task reminder",
      body: first ? `task reminder: ${first}` : "task reminder",
      detail: undefined,
    };
  });
}

export function projectConsoleLines(
  lines: ConsoleLine[],
  mode: ConsoleViewMode,
): ConsoleLine[] {
  return mode === "overview"
    ? projectOverviewLines(lines)
    : projectNormalLines(lines);
}

function appendSnapshotInFlightLines(
  projection: ConsoleProjection,
  blocks: InFlightBlock[],
  eventId: string,
  cwd: string | null,
  blockIds: number[] = [],
  observedAtMs?: number,
): void {
  blocks.forEach((block, index) => {
    const blockEventId = `${eventId}:${index}`;
    switch (block.kind) {
      case "text":
        appendStreaming(
          projection,
          blockEventId,
          "assistant",
          "assistant streaming",
          block.text,
        );
        if (block.finished) {
          finalizeStreaming(
            projection,
            "assistant",
            blockEventId,
            "assistant",
            block.text,
          );
        }
        break;
      case "thinking":
        startStreaming(projection, blockEventId, "thinking", "Thinking...");
        if (block.text) {
          appendStreaming(
            projection,
            blockEventId,
            "thinking",
            "Thinking...",
            block.text,
          );
        }
        if (block.finished) {
          finalizeStreaming(
            projection,
            "thinking",
            blockEventId,
            "Thought",
            block.text,
          );
        }
        break;
      case "tool_call":
        upsertToolCall(projection, blockEventId, block.id, {
          name: block.name,
          argsStream: block.args,
          arguments: block.state === "done" ? block.args : undefined,
          state: inFlightToolState(block.state),
          cwd,
        });
        break;
    }
    const rowIndex = projection.lines.findLastIndex((line) =>
      line.eventId === blockEventId
    );
    if (rowIndex >= 0) {
      projection.lines[rowIndex] = {
        ...projection.lines[rowIndex],
        inFlightBlockId: blockIds[index],
        timestampMs: projection.lines[rowIndex].timestampMs ?? observedAtMs,
      };
    }
  });
}

const COMMAND_STREAM_DISPLAY_BYTES = 32 * 1024;

function appendSnapshotCommands(
  projection: ConsoleProjection,
  commands: CommandSnapshot[],
  eventId: string,
): void {
  commands.forEach((command) =>
    upsertCommandSnapshot(projection, eventId, command)
  );
}

function upsertCommandSnapshot(
  projection: ConsoleProjection,
  eventId: string,
  command: CommandSnapshot,
  source: "snapshot" | CommandEvent["kind"] = "snapshot",
): void {
  const toolCallId = command.tool_call_id;
  if (toolCallId === null) {
    reportCommandCorrelationError(
      projection,
      eventId,
      command.command_id,
      source,
      toolCallId,
    );
    return;
  }
  const existingIndex = findToolCallLineIndex(projection, toolCallId);
  if (existingIndex < 0) {
    reportCommandCorrelationError(
      projection,
      eventId,
      command.command_id,
      source,
      toolCallId,
    );
    return;
  }
  const existing = projection.lines[existingIndex].toolCall!;
  upsertToolCall(projection, eventId, toolCallId, {
    name: existing.name,
    state: existing.state,
    command,
  });
}

function applyCommandEvent(
  projection: ConsoleProjection,
  eventId: string,
  event: CommandEvent,
): void {
  if (event.kind === "started") {
    upsertCommandSnapshot(projection, eventId, {
      command_id: event.command_id,
      tool_call_id: event.tool_call_id,
      status: "running",
      started_at_ms: event.observed_at_ms,
      observed_at_ms: event.observed_at_ms,
      last_output_at_ms: null,
      stdout: emptyCommandStream(),
      stderr: emptyCommandStream(),
      exit_code: null,
    }, "started");
    return;
  }

  const index = projection.lines.findIndex((line) =>
    line.toolCall?.command?.command_id === event.command_id
  );
  if (index < 0) {
    reportCommandCorrelationError(
      projection,
      eventId,
      event.command_id,
      event.kind,
    );
    return;
  }

  const existing = projection.lines[index].toolCall!.command!;
  if (event.kind === "terminal") {
    upsertCommandSnapshot(projection, eventId, {
      ...existing,
      status: event.status,
      exit_code: event.exit_code,
      observed_at_ms: event.observed_at_ms,
    }, "terminal");
    return;
  }
  const updatedStream = appendCommandStream(
    event.stream === "stdout" ? existing.stdout : existing.stderr,
    event.start_offset,
    event.end_offset,
    event.content,
  );
  upsertCommandSnapshot(projection, eventId, {
    ...existing,
    observed_at_ms: event.observed_at_ms,
    last_output_at_ms: event.observed_at_ms,
    stdout: event.stream === "stdout" ? updatedStream : existing.stdout,
    stderr: event.stream === "stderr" ? updatedStream : existing.stderr,
  }, "output");
}

function reportCommandCorrelationError(
  projection: ConsoleProjection,
  eventId: string,
  commandId: string,
  source: "snapshot" | CommandEvent["kind"],
  toolCallId?: string | null,
): void {
  const id = `command-correlation-error-${commandId}`;
  if (projection.lines.some((item) => item.id === id)) return;
  const target = toolCallId ? `tool call \`${toolCallId}\`` : "a tool call";
  projection.lines.push({
    ...line(
      eventId,
      "error",
      "Command telemetry error",
      `Command ${source} telemetry for \`${commandId}\` could not be correlated with ${target}.`,
      undefined,
      false,
      true,
    ),
    id,
  });
}

function emptyCommandStream(): CommandStreamSlice {
  return { start_offset: 0, end_offset: 0, content: "", truncated: false };
}

function appendCommandStream(
  existing: CommandStreamSlice,
  startOffset: number,
  endOffset: number,
  content: string,
): CommandStreamSlice {
  if (endOffset <= existing.end_offset) return existing;
  const contiguous = startOffset === existing.end_offset;
  const combined = contiguous ? `${existing.content}${content}` : content;
  const tail = combined.length > COMMAND_STREAM_DISPLAY_BYTES
    ? combined.slice(-COMMAND_STREAM_DISPLAY_BYTES)
    : combined;
  return {
    start_offset: endOffset - tail.length,
    end_offset: endOffset,
    content: tail,
    truncated: existing.truncated || !contiguous ||
      tail.length < combined.length ||
      startOffset > 0,
  };
}

function retainSnapshotAlerts(
  previous: ConsoleProjection,
  restored: ConsoleProjection,
): ConsoleProjection {
  const entryIndexes = new Map<string, number>();
  const blockIndexes = new Map<number, number>();
  previous.lines.forEach((line, index) => {
    const { entryId, inFlightBlockId } = line;
    if (entryId !== undefined && !entryIndexes.has(entryId)) {
      entryIndexes.set(entryId, index);
    }
    if (inFlightBlockId !== undefined && !blockIndexes.has(inFlightBlockId)) {
      blockIndexes.set(inFlightBlockId, index);
    }
  });
  const lines = restored.lines.map((line) => {
    // Preserve the first matching source row, including when both keys match.
    const entryIndex = line.entryId === undefined
      ? undefined
      : entryIndexes.get(line.entryId);
    const blockIndex = line.inFlightBlockId === undefined
      ? undefined
      : blockIndexes.get(line.inFlightBlockId);
    const known = previous.lines[
      Math.min(
        entryIndex ?? previous.lines.length,
        blockIndex ?? previous.lines.length,
      )
    ];
    return known
      ? {
        ...line,
        inFlightBlockId: line.inFlightBlockId ?? known.inFlightBlockId,
        timestampMs: line.entryId
          ? line.timestampMs
          : known.timestampMs ?? line.timestampMs,
      }
      : line;
  });
  const alerts = previous.lines.filter((line) =>
    line.alert && !(line.error && hasDurableRunFailure(restored, line.body))
  );
  return {
    ...restored,
    lines: deduplicateAlertLines([...lines, ...alerts]),
    internalWorkers: restored.internalWorkers.map((worker) => {
      const known = previous.internalWorkers.find((old) =>
        old.worker.session_id === worker.worker.session_id
      );
      return known
        ? {
          ...worker,
          console: retainSnapshotAlerts(known.console, worker.console),
        }
        : worker;
    }),
  };
}

function appendSubWorkerRestoreDiagnostics(
  projection: ConsoleProjection,
  diagnostics: SubWorkerRestoreDiagnostic[],
  eventId: string,
): void {
  for (const [index, diagnostic] of diagnostics.entries()) {
    // 親snapshotの現在診断。alert履歴として保持せず、Sessionや操作対象も作らない。
    projection.lines.push({
      id: `${eventId}:sub-worker-restore:${index}`,
      kind: "error",
      title: "SubWorker restore unavailable",
      body:
        `${diagnostic.name} (${diagnostic.child_id}) — Not runnable; Session history and controls unavailable.\n${diagnostic.error}`,
      eventId,
      source: "event",
      error: true,
    });
  }
}

function projectInternalWorkerSnapshot(
  snapshot: InternalWorkerSnapshot,
  eventId: string,
  cwd: string | null,
  previous?: ConsoleProjection,
): InternalWorkerProjection {
  // Discovery snapshots do not replace a separately subscribed Session's body.
  const cached = previous ?? emptyConsoleProjection();
  let console = snapshot.session == null
    ? { ...cached, lines: [...cached.lines], tasks: [...cached.tasks] }
    : snapshotProjectionFromSession(
      `${eventId}:internal:${snapshot.worker.session_id}:snapshot`,
      snapshot.session,
      cwd,
    );
  // 親のsequenceは子の鮮度を証明しない。同一sessionのhigh-waterだけを使う。
  if (previous) {
    console.workerState = previous.workerState;
    console.status = previous.status;
    console.observationUnavailable = previous.observationUnavailable;
    console.observationStateSequence = previous.observationStateSequence;
  }
  if (
    snapshot.state &&
    snapshot.state.state_sequence >= console.observationStateSequence
  ) {
    // paired親snapshotだけが無効化済みの子観測を回復できる。
    console.observationUnavailable = false;
    applyWorkerStateSnapshot(console, snapshot.state);
  }
  if (snapshot.session != null) {
    console.runActivity = restoredRunActivity(snapshot.session.entries);
  }
  if (snapshot.greeting) {
    console.workerMetadata = metadataFromGreeting(snapshot.greeting);
  }
  if (snapshot.session != null) {
    appendSnapshotInFlightLines(
      console,
      snapshot.in_flight?.blocks ?? [],
      `${eventId}:internal:${snapshot.worker.session_id}:in-flight`,
      cwd,
      snapshot.in_flight?.block_ids,
    );
    appendSnapshotCommands(
      console,
      snapshot.in_flight?.commands ?? [],
      `${eventId}:internal:${snapshot.worker.session_id}:command`,
    );
  }
  const snapshotErrorId =
    `internal:${snapshot.worker.session_id}:snapshot-error`;
  console.lines = console.lines.filter((line) => line.id !== snapshotErrorId);
  if (snapshot.error) {
    console.lines.push({
      id: snapshotErrorId,
      kind: "error",
      title: "Error",
      body: snapshot.error,
      eventId,
      source: "event",
      error: true,
    });
  }
  const diagnosticId = `internal:${snapshot.worker.session_id}:diagnostic`;
  console.lines = console.lines.filter((line) =>
    !line.id.startsWith(`${diagnosticId}:sub-worker-restore:`)
  );
  appendSubWorkerRestoreDiagnostics(
    console,
    snapshot.sub_worker_restore_diagnostics ?? [],
    diagnosticId,
  );
  const children = snapshot.internal_workers ?? [];
  const retainedChildren =
    previous?.internalWorkers.filter((known) =>
      !children.some((child) =>
        child.worker.session_id === known.worker.session_id
      )
    ) ?? [];
  console.internalWorkers = [
    ...children.map((child) =>
      projectInternalWorkerSnapshot(
        child,
        eventId,
        cwd,
        previous?.internalWorkers.find((known) =>
          known.worker.session_id === child.worker.session_id
        )?.console,
      )
    ),
    ...retainedChildren,
  ];
  if (snapshot.session != null && snapshot.in_flight?.compaction) {
    console = applyInFlightCompaction(console, snapshot.in_flight.compaction);
  }
  if (!snapshot.state || console.observationUnavailable) {
    invalidateObservation(console);
  }
  return { worker: snapshot.worker, status: snapshot.status, console };
}

const RUNTIME_COMPACTION_LINE_ID = "compaction-runtime";

function isCompactionService(worker: InternalWorkerRef): boolean {
  return worker.kind !== "sub_worker" &&
    worker.kind.service.kind === "compaction";
}

function activeCompactionServiceSessionId(
  projection: ConsoleProjection,
): string | undefined {
  const candidates = projection.internalWorkers.filter((worker) =>
    isCompactionService(worker.worker)
  );
  return candidates.length === 1 ? candidates[0]?.worker.session_id : undefined;
}

function compactionActivity(
  projection: ConsoleProjection,
  sessionId: string | undefined,
): string[] {
  if (!sessionId) return [];
  const worker = projection.internalWorkers.find(
    (candidate) => candidate.worker.session_id === sessionId,
  );
  if (!worker) return [];
  return worker.console.lines
    .filter((line) => line.kind === "tool")
    .slice(-12)
    .map((line) =>
      line.toolCall
        ? `${line.toolCall.name} — ${line.toolCall.state}`
        : line.body || line.title
    )
    .filter((value, index, values) =>
      value.length > 0 && values.indexOf(value) === index
    );
}

function applyInFlightCompaction(
  projection: ConsoleProjection,
  progress: InFlightCompaction | null,
): ConsoleProjection {
  const lineIndex = projection.lines.findIndex((line) =>
    line.id === RUNTIME_COMPACTION_LINE_ID
  );
  const existing = lineIndex >= 0
    ? projection.lines[lineIndex]?.compaction
    : undefined;
  if (!progress) {
    return {
      ...projection,
      compaction: null,
      lines: projection.lines.filter((line) =>
        line.id !== RUNTIME_COMPACTION_LINE_ID
      ),
    };
  }

  const internalWorkerSessionId = existing?.internalWorkerSessionId ??
    activeCompactionServiceSessionId(projection);
  const observedActivity = compactionActivity(
    projection,
    internalWorkerSessionId,
  );
  const compaction: ConsoleCompaction = {
    phase: progress.phase,
    startedAtMs: progress.started_at_ms,
    internalWorkerSessionId,
    activity: observedActivity.length > 0
      ? observedActivity
      : existing?.activity ?? [],
  };
  const line: ConsoleLine = {
    id: RUNTIME_COMPACTION_LINE_ID,
    source: "event",
    kind: "status",
    title: "Compaction",
    body: "",
    streaming: true,
    compaction,
  };
  const lines = [...projection.lines];
  if (lineIndex >= 0) lines[lineIndex] = line;
  else lines.push(line);
  return { ...projection, compaction: progress, lines };
}

function refreshCompactionActivity(
  projection: ConsoleProjection,
  worker: InternalWorkerRef,
): ConsoleProjection {
  let changed = false;
  const lines = projection.lines.map((line) => {
    const compaction = line.compaction;
    if (!compaction) return line;
    const internalWorkerSessionId = compaction.internalWorkerSessionId ??
      (line.id === RUNTIME_COMPACTION_LINE_ID && isCompactionService(worker) &&
          activeCompactionServiceSessionId(projection) === worker.session_id
        ? worker.session_id
        : undefined);
    if (internalWorkerSessionId !== worker.session_id) return line;
    changed = true;
    return {
      ...line,
      compaction: {
        ...compaction,
        internalWorkerSessionId,
        activity: compactionActivity(projection, internalWorkerSessionId),
      },
    };
  });
  return changed ? { ...projection, lines } : projection;
}

function applyWorkerStateSnapshot(
  projection: ConsoleProjection,
  incoming: WorkerStateSnapshot,
): void {
  if (
    projection.observationUnavailable ||
    incoming.state_sequence < projection.observationStateSequence
  ) return;
  projection.observationStateSequence = incoming.state_sequence;
  projection.workerState = incoming;
  projection.status = workerStatusFromState(incoming);
}

function invalidateObservation(projection: ConsoleProjection): void {
  projection.observationUnavailable = true;
  projection.status = null;
  projection.workerState = null;
  projection.internalWorkers = projection.internalWorkers.map((child) => {
    const console = { ...child.console };
    invalidateObservation(console);
    return { ...child, console };
  });
}

export function applyProtocolEvent(
  projection: ConsoleProjection,
  envelope: ConsoleEventInput,
): ConsoleProjection {
  const { internalSessionId, ...localEnvelope } = envelope;
  if (internalSessionId !== undefined) {
    return {
      ...projection,
      internalWorkers: projection.internalWorkers.map((child) => ({
        ...child,
        ...(child.worker.session_id === internalSessionId &&
            envelope.event.event === "internal_worker_snapshot" &&
            envelope.event.data.snapshot.worker.session_id === internalSessionId
          ? projectInternalWorkerSnapshot(
            envelope.event.data.snapshot,
            envelope.eventId,
            projection.cwd,
            child.console,
          )
          : {
            console: child.worker.session_id === internalSessionId
              ? applyProtocolEvent(child.console, localEnvelope)
              : applyProtocolEvent(child.console, envelope),
          }),
      })),
    };
  }
  const event = envelope.event;
  if (
    projection.observationUnavailable &&
    (event.event === "worker_state" || event.event === "snapshot" ||
      event.event === "internal_worker")
  ) return projection;
  const next: ConsoleProjection = {
    lines: [...projection.lines],
    tasks: [...projection.tasks],
    taskNextId: projection.taskNextId,
    appliedTaskCallIds: projection.appliedTaskCallIds,
    status: projection.status,
    workerState: projection.workerState,
    observationUnavailable: projection.observationUnavailable,
    observationStateSequence: projection.observationStateSequence,
    compaction: projection.compaction,
    usage: projection.usage,
    runActivity: applyRunActivityEvent(
      projection.runActivity,
      event,
      envelope.observedAtMs ?? 0,
    ),
    cwd: projection.cwd,
    workerMetadata: projection.workerMetadata,
    lastEventId: envelope.eventId,
    internalWorkers: [...projection.internalWorkers],
    removedInternalWorkers: { ...projection.removedInternalWorkers },
  };

  switch (event.event) {
    case "user_message":
      if (
        event.data.entry_id &&
        next.lines.some((line) => line.entryId === event.data.entry_id)
      ) break;
      next.lines.push({
        ...line(
          envelope.eventId,
          "user",
          "User",
          segmentsToText(event.data.segments),
        ),
        entryId: event.data.entry_id ?? undefined,
      });
      break;
    case "session_entry_committed": {
      // A snapshot may already include this commit. Check before reconciling so
      // replay cannot consume a later, unrelated live assistant block.
      if (isRepeatedSessionEntry(next, event.data.entry)) break;
      const replacement = reconcileCommittedSessionEntry(
        next,
        event.data.entry,
      );
      applySessionEntry(next, envelope.eventId, event.data.entry);
      if (replacement !== undefined) {
        const replacementIndex = replacement.index;
        const committedIndex = next.lines.findIndex((line) =>
          line.entryId === event.data.entry.entry_id
        );
        if (committedIndex >= 0) {
          const [committed] = next.lines.splice(committedIndex, 1);
          committed.inFlightBlockId = replacement.inFlightBlockId;
          next.lines.splice(replacementIndex, 0, committed);
          const stats = next.lines[replacementIndex + 1];
          if (stats?.kind === "run_stats" && !stats.entryId) {
            next.lines[replacementIndex + 1] = {
              ...stats,
              entryId: `run-stats:${committed.entryId}`,
            };
          }
        }
      }
      break;
    }
    case "system_item": {
      const entryId = event.data.entry_id ?? undefined;
      if (entryId && next.lines.some((line) => line.entryId === entryId)) break;
      next.lines.push({
        ...systemItemLine(envelope.eventId, event.data.item),
        entryId,
      });
      applyTaskSystemItem(next, event.data.item);
      break;
    }
    case "text_delta":
      appendStreaming(
        next,
        envelope.eventId,
        "assistant",
        "assistant streaming",
        event.data.text,
      );
      break;
    case "text_done":
      finalizeStreaming(
        next,
        "assistant",
        envelope.eventId,
        "assistant",
        event.data.text,
      );
      break;
    case "thinking_start":
      startStreaming(next, envelope.eventId, "thinking", "Thinking...");
      break;
    case "thinking_delta":
      appendStreaming(
        next,
        envelope.eventId,
        "thinking",
        "Thinking...",
        event.data.text,
      );
      break;
    case "thinking_done":
      finalizeStreaming(
        next,
        "thinking",
        envelope.eventId,
        "Thought",
        event.data.text,
      );
      break;
    case "tool_call_start":
      upsertToolCall(next, envelope.eventId, event.data.id, {
        name: event.data.name,
        state: "pending",
      });
      break;
    case "tool_call_args_delta":
      appendToolArgs(next, envelope.eventId, event.data.id, event.data.json);
      break;
    case "tool_call_done":
      upsertToolCall(next, envelope.eventId, event.data.id, {
        name: event.data.name,
        arguments: event.data.arguments,
        argsStream: event.data.arguments,
        state: "running",
      });
      applyTaskTool(next, event.data.id, event.data.name, event.data.arguments);
      break;
    case "tool_result":
      attachToolResult(next, envelope.eventId, event.data.id, {
        summary: event.data.summary,
        output: event.data.output,
        isError: event.data.is_error,
      });
      break;
    case "usage":
      next.usage = usageText(event.data);
      next.workerMetadata = metadataWithUsage(
        next.workerMetadata,
        event.data.input_tokens,
      );
      break;
    case "context_usage":
      next.workerMetadata = metadataWithContextUsage(
        next.workerMetadata,
        event.data.usage,
      );
      break;
    case "error":
      if (hasDurableRunFailure(next, event.data.message)) break;
      next.lines.push(
        line(
          envelope.eventId,
          "error",
          `error · ${event.data.code}`,
          event.data.message,
          undefined,
          false,
          true,
        ),
      );
      break;
    case "greeting":
      next.cwd = event.data.greeting.cwd;
      next.workerMetadata = metadataFromGreeting(event.data.greeting);
      break;
    case "snapshot": {
      next.cwd = event.data.greeting.cwd;
      next.workerMetadata = metadataFromGreeting(event.data.greeting);
      const snapshot = snapshotProjectionFromSession(
        envelope.eventId,
        event.data.session,
        next.cwd,
      );
      next.lines = snapshot.lines;
      next.tasks = snapshot.tasks;
      next.taskNextId = snapshot.taskNextId;
      next.appliedTaskCallIds = snapshot.appliedTaskCallIds;
      appendSnapshotInFlightLines(
        next,
        event.data.in_flight?.blocks ?? [],
        `${envelope.eventId}:snapshot-in-flight`,
        next.cwd,
        event.data.in_flight?.block_ids,
        envelope.observedAtMs,
      );
      appendSnapshotCommands(
        next,
        event.data.in_flight?.commands ?? [],
        `${envelope.eventId}:snapshot-command`,
      );
      appendSubWorkerRestoreDiagnostics(
        next,
        event.data.sub_worker_restore_diagnostics ?? [],
        envelope.eventId,
      );
      next.internalWorkers = (event.data.internal_workers ?? []).map((worker) =>
        projectInternalWorkerSnapshot(
          worker,
          envelope.eventId,
          next.cwd,
          projection.internalWorkers.find((known) =>
            known.worker.session_id === worker.worker.session_id
          )?.console,
        )
      );
      const retained = retainSnapshotAlerts(projection, next);
      next.lines = retained.lines;
      next.internalWorkers = retained.internalWorkers;
      next.removedInternalWorkers = {};
      const withCompaction = applyInFlightCompaction(
        next,
        event.data.in_flight?.compaction ?? null,
      );
      next.lines = withCompaction.lines;
      next.compaction = withCompaction.compaction;
      applyWorkerStateSnapshot(next, event.data.state);
      break;
    }
    case "internal_worker_snapshot": {
      const snapshot = event.data.snapshot;
      if (
        Object.hasOwn(next.removedInternalWorkers, snapshot.worker.session_id)
      ) break;
      let merged = false;
      function update(
        children: InternalWorkerProjection[],
      ): InternalWorkerProjection[] {
        return children.map((child) => {
          if (child.worker.session_id === snapshot.worker.session_id) {
            merged = true;
            return projectInternalWorkerSnapshot(
              snapshot,
              envelope.eventId,
              next.cwd,
              child.console,
            );
          }
          return {
            ...child,
            console: {
              ...child.console,
              internalWorkers: update(child.console.internalWorkers),
            },
          };
        });
      }
      next.internalWorkers = update(next.internalWorkers);
      if (!merged) {
        function insert(
          children: InternalWorkerProjection[],
        ): InternalWorkerProjection[] {
          return children.map((child) => {
            if (child.worker.session_id === snapshot.worker.parent_session_id) {
              merged = true;
              return {
                ...child,
                console: {
                  ...child.console,
                  internalWorkers: [
                    ...child.console.internalWorkers,
                    projectInternalWorkerSnapshot(
                      snapshot,
                      envelope.eventId,
                      next.cwd,
                    ),
                  ],
                },
              };
            }
            return {
              ...child,
              console: {
                ...child.console,
                internalWorkers: insert(child.console.internalWorkers),
              },
            };
          });
        }
        next.internalWorkers = insert(next.internalWorkers);
        if (!merged) {
          next.internalWorkers.push(
            projectInternalWorkerSnapshot(snapshot, envelope.eventId, next.cwd),
          );
        }
      }
      return refreshCompactionActivity(next, snapshot.worker);
    }
    case "internal_worker": {
      if (
        Object.hasOwn(
          next.removedInternalWorkers,
          event.data.worker.session_id,
        )
      ) break;
      const existingIndex = next.internalWorkers.findIndex((worker) =>
        worker.worker.session_id === event.data.worker.session_id
      );
      const existing = existingIndex >= 0
        ? next.internalWorkers[existingIndex]
        : {
          worker: event.data.worker,
          console: emptyConsoleProjection(),
        };
      const updated: InternalWorkerProjection = {
        ...existing,
        worker: event.data.worker,
        console: applyProtocolEvent(existing.console, {
          eventId:
            `${envelope.eventId}:internal:${event.data.worker.session_id}`,
          event: event.data.event,
          observedAtMs: envelope.observedAtMs,
        }),
      };
      if (existingIndex >= 0) next.internalWorkers[existingIndex] = updated;
      else next.internalWorkers.push(updated);
      return refreshCompactionActivity(next, event.data.worker);
    }
    case "internal_worker_observation_unavailable": {
      next.internalWorkers = next.internalWorkers.map((child) => {
        if (child.worker.session_id !== event.data.worker.session_id) {
          return child;
        }
        const console = { ...child.console };
        invalidateObservation(console);
        return { ...child, console };
      });
      break;
    }
    case "internal_worker_removed": {
      const existingIndex = next.internalWorkers.findIndex((worker) =>
        worker.worker.session_id === event.data.worker.session_id
      );
      next.removedInternalWorkers[event.data.worker.session_id] = true;
      if (existingIndex >= 0) next.internalWorkers.splice(existingIndex, 1);
      break;
    }
    case "worker_state":
      applyWorkerStateSnapshot(next, event.data.snapshot);
      break;
    case "command_acknowledged":
      // Replayed admission evidence must not overwrite a later live state.
      break;
    case "command":
      applyCommandEvent(next, envelope.eventId, event.data.event);
      break;
    case "segment_rotated": {
      const retainedErrors = next.lines.filter((line) =>
        line.kind === "error" || line.alert
      );
      const retainedCompaction = next.lines.filter((line) =>
        line.id === RUNTIME_COMPACTION_LINE_ID
      );
      const segment = snapshotProjectionFromSession(
        envelope.eventId,
        event.data.session,
        next.cwd,
      );
      next.lines = [...segment.lines, ...retainedErrors, ...retainedCompaction];
      next.tasks = segment.tasks;
      next.taskNextId = segment.taskNextId;
      next.appliedTaskCallIds = segment.appliedTaskCallIds;
      next.workerMetadata = metadataWithoutContext(next.workerMetadata);
      break;
    }
    case "invoke_start":
    case "turn_start":
    case "turn_end":
    case "llm_call_start":
    case "llm_call_end":
    case "llm_retry":
    case "llm_continuation":
      break;
    case "run_end": {
      const anchor = next.lines.findLast((line) =>
        line.kind === "assistant" || line.kind === "user" ||
        line.kind === "tool" || line.kind === "system"
      );
      const summary = runStatsLine(
        envelope.eventId,
        next.runActivity,
        envelope.observedAtMs ?? next.runActivity.startedAtMs ?? 0,
      );
      if (anchor?.entryId) summary.entryId = `run-stats:${anchor.entryId}`;
      const previous = next.lines.findIndex((line) =>
        summary.entryId && line.entryId === summary.entryId
      );
      if (previous >= 0) next.lines[previous] = summary;
      else next.lines.push(summary);
      break;
    }
    case "alert":
      appendAlertLine(next, envelope.eventId, event.data);
      break;
    case "memory_worker":
    case "completions":
    case "workers_listed":
    case "worker_restored":
    case "peer_registered":
      // These are protocol/status/control events. TUI Console does not append
      // them to the conversation surface; browser Console should not either.
      break;
    case "rewind_applied": {
      const retained = snapshotProjectionFromSession(
        envelope.eventId,
        event.data.session,
        next.cwd,
      );
      next.lines = retained.lines;
      next.tasks = retained.tasks;
      next.taskNextId = retained.taskNextId;
      next.appliedTaskCallIds = retained.appliedTaskCallIds;
      next.usage = null;
      next.runActivity = emptyRunActivityStats();
      next.workerMetadata = metadataWithoutContext(next.workerMetadata);
      break;
    }
    case "compaction_progress":
      return applyInFlightCompaction(next, event.data.compaction ?? null);
    case "compact_start":
    case "compact_failed":
      // Durable lifecycle events are retained only as historical protocol
      // compatibility. Runtime progress is the sole Console block authority.
      break;
    case "compact_done":
      next.workerMetadata = metadataWithoutContext(next.workerMetadata);
      break;
    case "shutdown":
      invalidateObservation(next);
      next.status = "shutdown";
      break;
  }

  next.lines = next.lines.map((line) =>
    line.timestampMs === undefined && line.eventId === envelope.eventId
      ? { ...line, timestampMs: envelope.observedAtMs }
      : line
  );
  return next;
}

export function segmentsToText(segments: Segment[]): string {
  return segments
    .map((segment) => {
      switch (segment.kind) {
        case "text":
          return segment.content;
        case "paste":
          return segment.content ||
            `[paste ${segment.id}: ${segment.chars} chars / ${segment.lines} lines]`;
        case "paste_artifact":
          return `[Large paste artifact ${segment.artifact.artifact_id}: ${segment.artifact.byte_len} bytes, ${segment.artifact.media_type}, ${segment.artifact.availability}, created ${segment.artifact.created_at_ms} ms, sha256 ${segment.artifact.sha256}]`;
        case "uploaded_file":
          return `[Attachment: ${segment.file.file_name} · ${segment.file.media_type} · ${segment.file.byte_len} bytes · ${segment.file.availability}]`;
        case "feature_invoke":
          return invocationInput(segment.invocation);
        case "file_ref":
          return `@file ${segment.path}`;
        case "unknown":
          return "[unknown segment]";
      }
    })
    .join("\n");
}

function runStatsLine(
  eventId: string,
  stats: RunActivityStats,
  endedAtMs: number,
): ConsoleLine {
  const elapsedMs = endedAtMs - (stats.startedAtMs ?? endedAtMs);
  return line(
    eventId,
    "run_stats",
    "Run stats",
    `${formatRunElapsedCompact(elapsedMs)} ・${stats.requests} reqs ↑${
      formatRunTokens(stats.uploadTokens)
    }/↓${formatRunTokens(stats.outputTokens)}`,
  );
}

function line(
  eventId: string,
  kind: ConsoleLineKind,
  title: string,
  body: string,
  detail?: string,
  streaming = false,
  error = false,
): ConsoleLine {
  return {
    id: `event-${eventId}-${kind}-${slugify(title)}-${body.length}`,
    kind,
    title,
    body,
    detail,
    eventId,
    source: "event",
    streaming,
    error,
  };
}

function systemItemLine(eventId: string, item: unknown): ConsoleLine {
  if (!isRecord(item)) {
    return line(eventId, "system", "System item", jsonPreview(item));
  }
  const itemKind = stringField(item, "kind") ?? "item";
  const title = `System · ${itemKind.replaceAll("_", " ")}`;
  const body = stringField(item, "body") ?? stringField(item, "message") ??
    stringField(item, "content") ?? jsonPreview(item);
  return {
    ...line(eventId, "system", title, body),
    systemItemKind: itemKind,
  };
}

function upsertStatusLine(
  projection: ConsoleProjection,
  id: string,
  eventId: string,
  body: string,
  streaming: boolean,
  error = false,
): void {
  const lineId = `status-${id}`;
  const index = projection.lines.findIndex((item) => item.id === lineId);
  const item: ConsoleLine = {
    id: lineId,
    kind: error ? "error" : "status",
    title: error ? "Status error" : "Status",
    body,
    eventId,
    source: "event",
    streaming,
    error,
  };
  if (index >= 0) {
    projection.lines[index] = item;
  } else {
    projection.lines.push(item);
  }
}

function runFailureMessagesMatch(left: string, right: string): boolean {
  return left.length > 0 && right.length > 0 &&
    (left === right || left.endsWith(right) || right.endsWith(left));
}

function isDurableRunFailure(line: ConsoleLine): boolean {
  return line.kind === "error" &&
    (line.title === "Run error" || line.title === "Compaction failed");
}

function hasDurableRunFailure(
  projection: ConsoleProjection,
  message: string,
): boolean {
  return projection.lines.some((line) =>
    isDurableRunFailure(line) && runFailureMessagesMatch(line.body, message)
  );
}

function appendDurableRunFailure(
  projection: ConsoleProjection,
  eventId: string,
  entryId: string | undefined,
  message: string,
  failure: string | undefined,
): void {
  if (
    entryId && projection.lines.some((line) => line.entryId === entryId)
  ) return;
  projection.lines = projection.lines.filter((line) => {
    if (isDurableRunFailure(line)) return true;
    return !(line.kind === "error" &&
      runFailureMessagesMatch(line.body, message));
  });
  projection.lines.push({
    ...line(
      eventId,
      "error",
      failure === "compaction" ? "Compaction failed" : "Run error",
      message,
      undefined,
      false,
      true,
    ),
    entryId,
  });
}

function appendAlertLine(
  projection: ConsoleProjection,
  eventId: string,
  alert: Alert,
): void {
  const isError = alert.level === "error";
  if (isError && hasDurableRunFailure(projection, alert.message)) return;
  projection.lines = attachAlertInFlightAnchor(projection.lines, alert);
  projection.lines = deduplicateAlertLines([...projection.lines, {
    ...line(
      eventId,
      isError ? "error" : "status",
      `Alert · ${alert.source}`,
      alert.message,
      undefined,
      false,
      isError,
    ),
    alert,
    timestampMs: alert.timestamp_ms,
  }]);
}

function findLastLineIndex(
  lines: ConsoleLine[],
  predicate: (line: ConsoleLine) => boolean,
): number {
  for (let index = lines.length - 1; index >= 0; index -= 1) {
    if (predicate(lines[index])) {
      return index;
    }
  }
  return -1;
}

function startStreaming(
  projection: ConsoleProjection,
  eventId: string,
  kind: "assistant" | "thinking",
  title: string,
): void {
  projection.lines.push(line(eventId, kind, title, "", undefined, true));
}

function appendStreaming(
  projection: ConsoleProjection,
  eventId: string,
  kind: "assistant" | "thinking",
  title: string,
  delta: string,
): void {
  const index = findLastLineIndex(
    projection.lines,
    (item) => item.kind === kind && item.streaming === true,
  );
  if (index >= 0) {
    const existing = projection.lines[index];
    projection.lines[index] = {
      ...existing,
      body: `${existing.body}${delta}`,
      eventId,
    };
    return;
  }
  projection.lines.push(line(eventId, kind, title, delta, undefined, true));
}

function finalizeStreaming(
  projection: ConsoleProjection,
  kind: "assistant" | "thinking",
  eventId: string,
  title: string,
  body: string,
): void {
  const index = findLastLineIndex(
    projection.lines,
    (item) => item.kind === kind && item.streaming === true,
  );
  if (index >= 0) {
    const existing = projection.lines[index];
    projection.lines[index] = {
      ...existing,
      body: body || existing.body,
      streaming: false,
      title,
      eventId,
    };
    return;
  }
  projection.lines.push(line(eventId, kind, title, body));
}

function upsertToolCall(
  projection: ConsoleProjection,
  eventId: string,
  id: string,
  update: Partial<Omit<ToolCallView, "id">>,
): ConsoleLine {
  const index = findToolCallLineIndex(projection, id);
  if (index < 0) {
    const created = toolLine(eventId, {
      id,
      name: update.name ?? "Tool",
      argsStream: update.argsStream ?? "",
      arguments: update.arguments,
      state: update.state ?? "pending",
      summary: update.summary,
      output: update.output,
      isError: update.isError,
      cwd: update.cwd ?? projection.cwd,
    });
    projection.lines.push(created);
    return created;
  }

  const existing = projection.lines[index];
  const updated = refreshedToolLine({
    ...existing,
    eventId,
    toolCall: {
      ...existing.toolCall!,
      ...update,
      id,
      name: update.name ?? existing.toolCall!.name,
      cwd: update.cwd ?? existing.toolCall!.cwd ?? projection.cwd,
    },
  });
  projection.lines[index] = updated;
  return updated;
}

function appendToolArgs(
  projection: ConsoleProjection,
  eventId: string,
  id: string,
  delta: string,
): void {
  const index = findToolCallLineIndex(projection, id);
  if (index < 0) {
    projection.lines.push(toolLine(eventId, {
      id,
      name: "Tool",
      argsStream: delta,
      state: "streaming_args",
      cwd: projection.cwd,
    }));
    return;
  }
  const existing = projection.lines[index];
  const toolCall = existing.toolCall!;
  projection.lines[index] = refreshedToolLine({
    ...existing,
    eventId,
    toolCall: {
      ...toolCall,
      argsStream: `${toolCall.argsStream}${delta}`,
      state: "streaming_args",
    },
  });
}

function attachToolResult(
  projection: ConsoleProjection,
  eventId: string,
  id: string,
  result: Pick<ToolCallView, "summary" | "output" | "isError" | "attachments">,
): void {
  const index = findToolCallLineIndex(projection, id);
  if (index < 0) {
    const fallback = refreshedToolLine({
      ...toolLine(eventId, {
        id,
        name: "Tool",
        argsStream: "",
        state: result.isError ? "error" : "done",
        cwd: projection.cwd,
        ...result,
      }),
      title: result.isError ? "Call · Tool result error" : "Call · Tool result",
    });
    projection.lines.push(fallback);
    return;
  }
  const existing = projection.lines[index];
  projection.lines[index] = refreshedToolLine({
    ...existing,
    eventId,
    toolCall: {
      ...existing.toolCall!,
      ...result,
      state: result.isError ? "error" : "done",
    },
  });
}

function findToolCallLineIndex(
  projection: ConsoleProjection,
  id: string,
): number {
  for (let index = projection.lines.length - 1; index >= 0; index -= 1) {
    if (projection.lines[index].toolCall?.id === id) {
      return index;
    }
  }
  return -1;
}

function toolLine(eventId: string, toolCall: ToolCallView): ConsoleLine {
  return refreshedToolLine({
    id: `tool-call-${toolCall.id}`,
    kind: "tool",
    title: `Call · ${toolCall.name}`,
    body: "",
    detail: undefined,
    eventId,
    source: "event",
    streaming: true,
    error: false,
    toolCall,
  });
}

function refreshedToolLine(item: ConsoleLine): ConsoleLine {
  const toolCall = item.toolCall;
  if (!toolCall) {
    return item;
  }
  const commandTerminal = toolCall.command !== undefined &&
    toolCall.command.status !== "running";
  const commandError = toolCall.command !== undefined &&
    ["failed", "timed_out", "cancelled"].includes(toolCall.command.status);
  return {
    ...item,
    title: item.title.startsWith("Call · Tool result")
      ? item.title
      : `Call · ${toolCall.name}`,
    body: renderToolResponse(toolCall),
    expandedBody: renderToolResponse(toolCall, true),
    toolCallLabel: toolCallSignature(toolCall),
    toolStatus: toolCallStatus(toolCall),
    detail: toolCallDetail(toolCall),
    diff: toolCall.name === "Edit" ? editDiff(toolCall) : undefined,
    attachments: toolCall.attachments,
    streaming: !["done", "error"].includes(toolCall.state) && !commandTerminal,
    error: toolCall.state === "error" || commandError,
  };
}

function renderToolResponse(toolCall: ToolCallView, expanded = false): string {
  switch (toolCall.name) {
    case "Read":
      return renderReadTool(toolCall);
    case "Write":
      return renderWriteTool(toolCall);
    case "Edit":
      return renderEditTool(toolCall);
    case "Glob":
      return renderSearchTool(toolCall);
    case "Grep":
      return renderGrepTool(toolCall, expanded);
    case "Bash":
      return renderBashTool(toolCall, expanded);
    default:
      return renderDefaultTool(toolCall, expanded);
  }
}

function toolCallSignature(toolCall: ToolCallView): string {
  const args = parsedArgs(toolCall);
  switch (toolCall.name) {
    case "Read":
      return `Read(${readPath(toolCall)})`;
    case "Write":
    case "Edit": {
      const path = displayPath(
        stringField(args, "file_path") ?? "?",
        toolCall.cwd,
      );
      return `${toolCall.name}(${path})`;
    }
    case "Glob":
      return `Glob(${
        stringField(args, "pattern") ?? genericCallArguments(toolCall)
      })`;
    case "Grep":
      return `Grep(${
        stringField(args, "pattern") ?? genericCallArguments(toolCall)
      })`;
    case "Bash": {
      const command = stringField(args, "command");
      return `Bash(${
        command ? `$ ${singleLine(command)}` : genericCallArguments(toolCall)
      })`;
    }
    default:
      return `${toolCall.name}(${genericCallArguments(toolCall)})`;
  }
}

function genericCallArguments(toolCall: ToolCallView): string {
  const raw = toolCall.arguments ?? toolCall.argsStream;
  if (!raw.trim()) return "";
  const parsed = parseJson(raw);
  if (parsed === undefined) return singleLine(raw);
  const serialized = JSON.stringify(parsed) ?? "null";
  return isRecord(parsed) ? serialized.slice(1, -1) : serialized;
}

function singleLine(value: string): string {
  return value.replace(/\s+/g, " ").trim();
}

function toolCallStatus(toolCall: ToolCallView): string {
  return toolCall.name === "Bash"
    ? commandStateSuffix(toolCall)
    : stateSuffix(toolCall.state);
}

function aggregateReadToolLines(lines: ConsoleLine[]): ConsoleLine[] {
  const result: ConsoleLine[] = [];
  let index = 0;
  while (index < lines.length) {
    const item = lines[index];
    if (item.toolCall?.name !== "Read") {
      result.push(item);
      index += 1;
      continue;
    }

    const group: ConsoleLine[] = [];
    while (index < lines.length && lines[index].toolCall?.name === "Read") {
      group.push(lines[index]);
      index += 1;
    }
    result.push(readAggregateLine(group));
  }
  return result;
}

function readAggregateLine(group: ConsoleLine[]): ConsoleLine {
  const calls = group.map((line) => line.toolCall!).filter(Boolean);
  const count = calls.length;
  const inProgress = calls.some((call) =>
    !["done", "error"].includes(call.state)
  );
  const hasError = calls.some((call) => call.state === "error");
  const paths = calls.map(readPath);
  const visiblePaths = inProgress ? paths.slice(-3) : paths;
  const attachments = group.flatMap((line) => line.attachments ?? []);
  const body = compactLines([
    visiblePaths.map((path) => `  ${path}`).join("\n"),
    inProgress && paths.length > visiblePaths.length
      ? `  … (${paths.length - visiblePaths.length} earlier)`
      : undefined,
  ]);
  return {
    id: `tool-read-aggregate-${calls.map((call) => call.id).join("-")}`,
    kind: "tool",
    title: "Call · Read",
    body,
    toolCallLabel: `Read(${count} file${plural(count)})`,
    toolStatus: hasError ? "failed" : inProgress ? "reading…" : "done",
    detail: calls.map(readDetail).join("\n\n"),
    eventId: group.at(-1)?.eventId,
    entryId: group.at(-1)?.entryId,
    source: "event",
    streaming: inProgress,
    error: hasError,
    attachments,
    toolCall: {
      ...calls[0]!,
      attachments,
      state: hasError ? "error" : inProgress ? "running" : "done",
      isError: hasError,
    },
    toolCallCount: count,
    toolCallLines: group,
  };
}

function readPath(toolCall: ToolCallView): string {
  return displayPath(readRawPath(toolCall), toolCall.cwd);
}

function readRawPath(toolCall: ToolCallView): string {
  const args = parsedArgs(toolCall);
  return stringField(args, "file_path") ?? "?";
}

function readDetail(toolCall: ToolCallView): string {
  return compactLines([
    `id: ${toolCall.id}`,
    `state: ${stateSuffix(toolCall.state)}`,
    `path: ${readPath(toolCall)}`,
    toolCall.summary
      ? `summary: ${
        normalizeKnownToolResult(toolCall.name, toolCall.summary, toolCall.cwd)
      }`
      : undefined,
  ]);
}

function renderReadTool(_toolCall: ToolCallView): string {
  return "";
}

function renderWriteTool(toolCall: ToolCallView): string {
  return knownToolResultText(toolCall) ?? "";
}

function renderEditTool(toolCall: ToolCallView): string {
  return knownToolResultText(toolCall) ?? "";
}

function editDiff(toolCall: ToolCallView): ConsoleDiffLine[] | undefined {
  const args = parsedArgs(toolCall);
  const oldString = stringField(args, "old_string");
  const newString = stringField(args, "new_string");
  if (oldString === undefined && newString === undefined) {
    return undefined;
  }
  return diffLines(oldString ?? "", newString ?? "");
}

function diffLines(oldText: string, newText: string): ConsoleDiffLine[] {
  const oldLines = oldText.split(/\r?\n/);
  const newLines = newText.split(/\r?\n/);
  const table = lcsTable(oldLines, newLines);
  const rows: ConsoleDiffLine[] = [];
  let oldIndex = 0;
  let newIndex = 0;
  while (oldIndex < oldLines.length && newIndex < newLines.length) {
    if (oldLines[oldIndex] === newLines[newIndex]) {
      rows.push({
        kind: "context",
        oldNumber: oldIndex + 1,
        newNumber: newIndex + 1,
        content: oldLines[oldIndex],
      });
      oldIndex += 1;
      newIndex += 1;
    } else if (
      table[oldIndex + 1]?.[newIndex] >= table[oldIndex]?.[newIndex + 1]
    ) {
      rows.push({
        kind: "remove",
        oldNumber: oldIndex + 1,
        content: oldLines[oldIndex],
      });
      oldIndex += 1;
    } else {
      rows.push({
        kind: "add",
        newNumber: newIndex + 1,
        content: newLines[newIndex],
      });
      newIndex += 1;
    }
  }
  while (oldIndex < oldLines.length) {
    rows.push({
      kind: "remove",
      oldNumber: oldIndex + 1,
      content: oldLines[oldIndex],
    });
    oldIndex += 1;
  }
  while (newIndex < newLines.length) {
    rows.push({
      kind: "add",
      newNumber: newIndex + 1,
      content: newLines[newIndex],
    });
    newIndex += 1;
  }
  return rows;
}

function lcsTable(oldLines: string[], newLines: string[]): number[][] {
  const rows = Array.from(
    { length: oldLines.length + 1 },
    () => Array(newLines.length + 1).fill(0),
  );
  for (let oldIndex = oldLines.length - 1; oldIndex >= 0; oldIndex -= 1) {
    for (let newIndex = newLines.length - 1; newIndex >= 0; newIndex -= 1) {
      rows[oldIndex][newIndex] = oldLines[oldIndex] === newLines[newIndex]
        ? rows[oldIndex + 1][newIndex + 1] + 1
        : Math.max(rows[oldIndex + 1][newIndex], rows[oldIndex][newIndex + 1]);
    }
  }
  return rows;
}

function renderSearchTool(toolCall: ToolCallView): string {
  return knownToolResultText(toolCall) ?? "";
}

function renderGrepTool(toolCall: ToolCallView, expanded: boolean): string {
  const result = knownToolResultText(toolCall);
  return expanded ? result ?? "" : cappedResultSection(result, 5) ?? "";
}

function renderBashTool(toolCall: ToolCallView, expanded: boolean): string {
  if (["done", "error"].includes(toolCall.state)) {
    const result = resultText(toolCall);
    return expanded ? result ?? "" : cappedDisplaySection(result, 10) ?? "";
  }
  return renderLiveCommandOutput(toolCall.command) ?? "";
}

function commandStateSuffix(toolCall: ToolCallView): string {
  const command = toolCall.command;
  if (!command) return stateSuffix(toolCall.state);
  if (command.status === "completed") {
    return command.exit_code === null
      ? "completed"
      : `completed (exit ${command.exit_code})`;
  }
  if (command.status === "failed") {
    return command.exit_code === null
      ? "failed"
      : `failed (exit ${command.exit_code})`;
  }
  if (command.status === "timed_out") return "timed out";
  if (command.status === "cancelled") return "cancelled";
  return "running…";
}

function commandTiming(command?: CommandSnapshot): string | undefined {
  if (!command) return undefined;
  const elapsed = Math.max(0, command.observed_at_ms - command.started_at_ms);
  if (command.status !== "running") return `elapsed ${durationLabel(elapsed)}`;
  if (command.last_output_at_ms === null) {
    return `elapsed ${durationLabel(elapsed)} · awaiting first output`;
  }
  const lastOutputElapsed = Math.max(
    0,
    command.last_output_at_ms - command.started_at_ms,
  );
  return `elapsed ${durationLabel(elapsed)} · last output at +${
    durationLabel(lastOutputElapsed)
  }`;
}

function durationLabel(milliseconds: number): string {
  if (milliseconds < 1000) return `${milliseconds}ms`;
  return `${(milliseconds / 1000).toFixed(milliseconds < 10_000 ? 1 : 0)}s`;
}

function renderLiveCommandOutput(
  command?: CommandSnapshot,
): string | undefined {
  if (!command) return undefined;
  const stdout = compactLines([
    command.stdout.truncated ? "[… earlier stdout omitted]" : undefined,
    command.stdout.content,
  ]);
  const stderr = compactLines([
    command.stderr.truncated ? "[… earlier stderr omitted]" : undefined,
    command.stderr.content,
  ]);
  return compactLines([
    stdout,
    stderr ? `stderr:\n${stderr}` : undefined,
  ]);
}

function renderDefaultTool(toolCall: ToolCallView, expanded: boolean): string {
  const result = resultText(toolCall);
  return expanded ? result ?? "" : cappedDisplaySection(result, 3) ?? "";
}

function toolCallDetail(toolCall: ToolCallView): string {
  return compactLines([
    `id: ${toolCall.id}`,
    `state: ${stateSuffix(toolCall.state)}`,
    toolCall.command
      ? `command: ${commandTiming(toolCall.command)}`
      : undefined,
    toolCall.summary
      ? `summary: ${
        normalizeKnownToolResult(toolCall.name, toolCall.summary, toolCall.cwd)
      }`
      : undefined,
    argsText(toolCall) ? `arguments:\n${argsText(toolCall)}` : undefined,
  ]);
}

function resultText(toolCall: ToolCallView): string | undefined {
  const text = toolCall.output || toolCall.summary;
  return text ? formatJsonResponseAsYaml(text) : undefined;
}

function formatJsonResponseAsYaml(text: string): string {
  const trimmed = text.trim();
  if (
    !(
      (trimmed.startsWith("{") && trimmed.endsWith("}")) ||
      (trimmed.startsWith("[") && trimmed.endsWith("]"))
    )
  ) {
    return text;
  }

  try {
    const parsed: unknown = JSON.parse(trimmed);
    if (parsed === null || typeof parsed !== "object") {
      return text;
    }
    return stringifyYaml(parsed).trimEnd();
  } catch {
    return text;
  }
}

function knownToolResultText(toolCall: ToolCallView): string | undefined {
  const text = resultText(toolCall);
  if (!text) return undefined;
  return normalizeKnownToolResult(toolCall.name, text, toolCall.cwd);
}

function normalizeKnownToolResult(
  toolName: string,
  text: string,
  cwd: string | null | undefined,
): string {
  if (!cwd) return text;
  switch (toolName) {
    case "Read":
      return normalizeReadResultPaths(text, cwd);
    case "Grep":
      return normalizeLineStartPaths(text, cwd);
    case "Glob":
      return normalizeLineStartPaths(text, cwd);
    case "Edit":
    case "Write":
      return normalizeEditResultPaths(text, cwd);
    default:
      return text;
  }
}

function displayPath(path: string, cwd: string | null | undefined): string {
  if (!cwd || !path.startsWith("/")) return path;
  const normalizedCwd = cwd.endsWith("/") ? cwd.slice(0, -1) : cwd;
  if (path === normalizedCwd) return ".";
  const prefix = `${normalizedCwd}/`;
  return path.startsWith(prefix) ? path.slice(prefix.length) : path;
}

function normalizeReadResultPaths(text: string, cwd: string): string {
  return text.split("\n").map((line) => {
    const readMatch = line.match(
      /^(Read \d+ line\(s\)(?: \[[^\]]+\])?(?: of \d+)? from )(.+)$/,
    );
    if (readMatch) {
      return `${readMatch[1]}${displayPath(readMatch[2], cwd)}`;
    }
    return normalizeKnownPathSuffix(line, cwd);
  }).join("\n");
}

function normalizeEditResultPaths(text: string, cwd: string): string {
  return text.split("\n").map((line) => {
    const simpleMatch = line.match(
      /^(Edited |Wrote |Created |Overwrote |Deleted )(.+?)( \(.+\))?$/,
    );
    if (simpleMatch) {
      return `${simpleMatch[1]}${displayPath(simpleMatch[2], cwd)}${
        simpleMatch[3] ?? ""
      }`;
    }
    return normalizeKnownPathSuffix(line, cwd);
  }).join("\n");
}

function normalizeKnownPathSuffix(line: string, cwd: string): string {
  const match = line.match(
    /^(.*\b(?:from|path|file not found|not a directory): )(.+)$/,
  );
  if (!match) return line;
  return `${match[1]}${displayPath(match[2], cwd)}`;
}

function normalizeLineStartPaths(text: string, cwd: string): string {
  const normalizedCwd = cwd.endsWith("/") ? cwd.slice(0, -1) : cwd;
  const prefix = `${normalizedCwd}/`;
  return text.split("\n").map((line) => {
    if (line === normalizedCwd) return ".";
    return line.startsWith(prefix) ? line.slice(prefix.length) : line;
  }).join("\n");
}

function argsText(toolCall: ToolCallView): string {
  const raw = toolCall.arguments ?? toolCall.argsStream;
  if (!raw.trim()) {
    return "";
  }
  const parsed = parseJson(raw);
  return parsed === undefined ? raw : stringifyYaml(parsed).trimEnd();
}

function parsedArgs(
  toolCall: ToolCallView,
): Record<string, unknown> | undefined {
  const parsed = parseJson(toolCall.arguments ?? toolCall.argsStream);
  return isRecord(parsed) ? parsed : undefined;
}

function stringField(
  value: Record<string, unknown> | undefined,
  key: string,
): string | undefined {
  const field = value?.[key];
  return typeof field === "string" ? field : undefined;
}

function arrayField(value: Record<string, unknown>, key: string): unknown[] {
  const field = value[key];
  return Array.isArray(field) ? field : [];
}

function compactLines(lines: Array<string | undefined | null | false>): string {
  return lines.filter((line): line is string => Boolean(line)).join("\n");
}

function cappedDisplaySection(
  value: string | undefined,
  maxLines: number,
): string | undefined {
  if (!value) {
    return undefined;
  }
  const lines = value.split(/\r?\n/);
  if (lines.length <= maxLines) {
    return value;
  }
  if (maxLines <= 0) {
    return undefined;
  }
  const shown = lines.slice(0, maxLines);
  shown[maxLines - 1] = `… +${lines.length - maxLines + 1} more lines`;
  return shown.join("\n");
}

function cappedResultSection(
  value: string | undefined,
  maxResults: number,
): string | undefined {
  if (!value || maxResults <= 0) {
    return undefined;
  }
  const lines = value.split(/\r?\n/).filter((line) => line.length > 0);
  if (lines.length <= maxResults) {
    return lines.join("\n");
  }
  return [
    ...lines.slice(0, maxResults),
    `… +${lines.length - maxResults} more results`,
  ].join("\n");
}

function usageText(
  data: {
    input_tokens: number | null;
    output_tokens: number | null;
    cache_read_input_tokens?: number | null;
  },
): string {
  return `input ${data.input_tokens ?? "unknown"} · output ${
    data.output_tokens ?? "unknown"
  } · cache ${data.cache_read_input_tokens ?? "unknown"}`;
}

function applyTaskTool(
  projection: ConsoleProjection,
  callId: string,
  name: string,
  argumentsJson: string,
): void {
  if (name !== "TaskCreate" && name !== "TaskUpdate") return;
  if (projection.appliedTaskCallIds.has(callId)) return;
  // Fence task mutations, not tool-row reconciliation or corrected results.
  // Copy on write so previously returned projections remain unchanged.
  projection.appliedTaskCallIds = new Set(projection.appliedTaskCallIds).add(
    callId,
  );
  const state = applyTaskToolCall(
    { tasks: projection.tasks, nextTaskId: projection.taskNextId },
    name,
    argumentsJson,
  );
  projection.tasks = state.tasks;
  projection.taskNextId = state.nextTaskId;
}

function applyTaskSnapshot(projection: ConsoleProjection, text: string): void {
  const state = applyTaskSnapshotText(
    { tasks: projection.tasks, nextTaskId: projection.taskNextId },
    text,
  );
  projection.tasks = state.tasks;
  projection.taskNextId = state.nextTaskId;
}

function applyTaskSystemItem(
  projection: ConsoleProjection,
  item: unknown,
): void {
  if (!isRecord(item)) return;
  const body = item["body"];
  if (typeof body === "string") applyTaskSnapshot(projection, body);
}

function snapshotProjectionFromSession(
  eventId: string,
  snapshot: unknown,
  cwd: string | null,
): ConsoleProjection {
  const projection: ConsoleProjection = {
    lines: [],
    tasks: [],
    taskNextId: 1,
    appliedTaskCallIds: new Set(),
    status: null,
    workerState: null,
    observationUnavailable: false,
    observationStateSequence: 0,
    compaction: null,
    usage: null,
    runActivity: emptyRunActivityStats(),
    cwd,
    workerMetadata: null,
    lastEventId: eventId,
    internalWorkers: [],
    removedInternalWorkers: {},
  };
  const entries = isRecord(snapshot) ? arrayField(snapshot, "entries") : [];
  entries.forEach((entry, index) =>
    applySessionEntry(projection, `${eventId}-snapshot-${index}`, entry)
  );
  return projection;
}

function reconcileCommittedSessionEntry(
  projection: ConsoleProjection,
  entry: SessionSnapshotEntry,
): { index: number; inFlightBlockId?: number } | undefined {
  if (entry.kind !== "message" || entry.role !== "assistant") return;
  const turnStart = findLastLineIndex(
    projection.lines,
    (line) => line.kind === "user",
  );
  for (let index = turnStart + 1; index < projection.lines.length; index += 1) {
    const line = projection.lines[index];
    if (
      line.kind === "assistant" &&
      !line.entryId &&
      line.streaming !== true
    ) {
      projection.lines = resolveCommittedAlertAnchors(
        projection.lines,
        line.inFlightBlockId,
        entry.entry_id,
      );
      projection.lines.splice(index, 1);
      return { index, inFlightBlockId: line.inFlightBlockId };
    }
  }
}

function isRepeatedSessionEntry(
  projection: ConsoleProjection,
  entry: Record<string, unknown>,
): boolean {
  // Tool entries update an existing call row, and a result may be corrected
  // under the same entry_id (for example, provider image rejection).
  const kind = stringField(entry, "kind");
  if (kind === "tool_call" || kind === "tool_result") return false;
  const entryId = stringField(entry, "entry_id");
  return entryId !== undefined &&
    projection.lines.some((line) => line.entryId === entryId);
}

function applySessionEntry(
  projection: ConsoleProjection,
  fallbackEventId: string,
  value: unknown,
): void {
  if (!isRecord(value) || isRepeatedSessionEntry(projection, value)) return;
  const eventId = stringField(value, "entry_id") ?? fallbackEventId;
  const lineCountBefore = projection.lines.length;
  const entryKind = stringField(value, "kind");
  switch (entryKind) {
    case "user_input":
      projection.lines.push(
        line(
          eventId,
          "user",
          "User",
          segmentsToText(arrayField(value, "segments") as Segment[]),
        ),
      );
      break;
    case "message":
      applyLoggedItem(projection, eventId, {
        kind: "message",
        role: value["role"],
        content: value["content"],
      });
      break;
    case "tool_call":
      applyLoggedItem(projection, eventId, {
        kind: "tool_call",
        call_id: value["call_id"],
        name: value["name"],
        arguments: value["arguments"],
      });
      break;
    case "tool_result":
      applyLoggedItem(projection, eventId, {
        kind: "tool_result",
        call_id: value["call_id"],
        summary: value["summary"],
        content: value["content"],
        is_error: value["is_error"],
        attachments: value["attachments"],
      });
      break;
    case "system_item": {
      const item = value["data"];
      projection.lines.push(systemItemLine(eventId, item ?? value));
      applyTaskSystemItem(projection, item);
      break;
    }
    case "run_stats": {
      const elapsed = safeTokenCount(value["elapsed_ms"]);
      const requests = safeTokenCount(value["requests"]);
      const upload = safeTokenCount(value["upload_tokens"]);
      const output = safeTokenCount(value["output_tokens"]);
      if (
        elapsed !== null && requests !== null && upload !== null &&
        output !== null
      ) {
        projection.lines.push(runStatsLine(eventId, {
          startedAtMs: 0,
          requests,
          uploadTokens: upload,
          outputTokens: output,
        }, elapsed));
      }
      break;
    }
    case "config_applied": {
      const key = stringField(value, "key");
      if (!key) break;
      projection.lines.push(line(
        eventId,
        "status",
        key === "core.model" ? "Model applied" : `Setting applied · ${key}`,
        `${configValueLabel(value["previous"])} → ${configValueLabel(value["value"])}`,
      ));
      break;
    }
    case "run_yielded":
    case "run_resumed":
    case "run_cancelled":
      // Durable logical-Run transitions and intentional cancellation are
      // replayable lifecycle state, not errors or Console progress rows.
      break;
    case "run_error":
      appendDurableRunFailure(
        projection,
        eventId,
        stringField(value, "entry_id"),
        stringField(value, "message") ?? "Worker run failed.",
        stringField(value, "failure"),
      );
      break;
    default:
      break;
  }
  const entryId = stringField(value, "entry_id");
  const timestampMs = typeof value["timestamp"] === "number"
    ? value["timestamp"]
    : undefined;
  const stampLine = (index: number) => {
    const line = projection.lines[index];
    if (!line || line.eventId !== eventId) return;
    const sourceEntryIds = new Set(line.sourceEntryIds ?? []);
    if (line.entryId) sourceEntryIds.add(line.entryId);
    if (entryId) sourceEntryIds.add(entryId);
    projection.lines[index] = {
      ...line,
      entryId: entryId ?? line.entryId,
      sourceEntryIds: [...sourceEntryIds],
      timestampMs: entryKind === "tool_result"
        ? line.timestampMs ?? timestampMs
        : timestampMs ?? line.timestampMs,
    };
  };
  if (entryKind === "run_error") {
    // Failure reconciliation can remove transient rows before appending.
    stampLine(projection.lines.length - 1);
  } else if (
    (entryKind === "tool_call" || entryKind === "tool_result") &&
    projection.lines.length === lineCountBefore
  ) {
    stampLine(
      projection.lines.findLastIndex((line) => line.eventId === eventId),
    );
  } else {
    for (
      let index = lineCountBefore;
      index < projection.lines.length;
      index += 1
    ) {
      stampLine(index);
    }
  }
}

function applyLoggedUserInput(
  projection: ConsoleProjection,
  eventId: string,
  entry: Record<string, unknown>,
): void {
  let body = segmentsToText(arrayField(entry, "segments") as Segment[]);
  if (!body && stringField(entry, "kind") === "annotated_user_input") {
    body = loggedUserText(arrayField(entry, "history"));
  }
  projection.lines.push(line(eventId, "user", "User", body));
}

function loggedUserText(history: unknown[]): string {
  for (const historyEntry of history) {
    if (!isRecord(historyEntry) || !isRecord(historyEntry["item"])) continue;
    const item = historyEntry["item"];
    if (
      stringField(item, "kind") !== "message" ||
      stringField(item, "role") !== "user"
    ) {
      continue;
    }
    return loggedContentText(arrayField(item, "content"));
  }
  return "";
}

function applyLoggedHistoryEntry(
  projection: ConsoleProjection,
  eventId: string,
  historyEntry: unknown,
): void {
  if (!isRecord(historyEntry)) return;
  applyLoggedItem(projection, eventId, historyEntry["item"]);
}

function applyLoggedSystemEntry(
  projection: ConsoleProjection,
  eventId: string,
  historyEntry: unknown,
): void {
  if (!isRecord(historyEntry)) return;
  projection.lines.push(systemItemLine(eventId, historyEntry["item"]));
  applyTaskSystemItem(projection, historyEntry["item"]);
}

function applyLoggedItem(
  projection: ConsoleProjection,
  eventId: string,
  item: unknown,
): void {
  if (!isRecord(item)) return;
  switch (stringField(item, "kind")) {
    case "message": {
      const body = loggedContentText(arrayField(item, "content"));
      switch (stringField(item, "role")) {
        case "user":
          projection.lines.push(line(eventId, "user", "User", body));
          break;
        case "assistant":
          projection.lines.push(line(eventId, "assistant", "assistant", body));
          break;
        case "system":
          applyTaskSnapshot(projection, body);
          break;
        default:
          break;
      }
      break;
    }
    case "reasoning": {
      const text = stringField(item, "text") ??
        arrayField(item, "summary").filter((value) => typeof value === "string")
          .join("\n");
      if (text) {
        projection.lines.push(line(eventId, "thinking", "Thought", text));
      }
      break;
    }
    case "tool_call": {
      const name = stringField(item, "name") ?? "Tool";
      const argumentsJson = stringField(item, "arguments") ?? "";
      const callId = stringField(item, "call_id") ?? eventId;
      upsertToolCall(
        projection,
        eventId,
        callId,
        {
          name,
          arguments: argumentsJson,
          argsStream: argumentsJson,
          state: "running",
        },
      );
      applyTaskTool(projection, callId, name, argumentsJson);
      break;
    }
    case "tool_result":
      attachToolResult(
        projection,
        eventId,
        stringField(item, "call_id") ?? eventId,
        {
          summary: stringField(item, "summary") ?? "",
          output: stringField(item, "content"),
          isError: item["is_error"] === true,
          attachments: arrayField(
            item,
            "attachments",
          ) as SessionToolAttachment[],
        },
      );
      break;
    default:
      break;
  }
}

function loggedContentText(parts: unknown[]): string {
  return parts
    .map((part) => {
      if (!isRecord(part)) return "";
      switch (stringField(part, "kind")) {
        case "text":
          return stringField(part, "text") ?? "";
        case "refusal":
          return stringField(part, "refusal") ?? "";
        default:
          return "";
      }
    })
    .filter(Boolean)
    .join("\n");
}

function inFlightToolState(
  state: InFlightToolCallState | undefined,
): ToolCallState {
  switch (state) {
    case "streaming_args":
      return "streaming_args";
    case "done":
      return "running";
    case "pending":
    default:
      return "pending";
  }
}

function plural(count: number): string {
  return count === 1 ? "" : "s";
}

function stateSuffix(state: ToolCallState): string {
  switch (state) {
    case "pending":
      return "pending";
    case "streaming_args":
      return "streaming args";
    case "running":
      return "running";
    case "done":
      return "done";
    case "error":
      return "error";
  }
}

function firstLine(value: string): string {
  return value.split(/\r?\n/, 1)[0] ?? "";
}

function slugify(value: string): string {
  return value.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(
    /^-|-$/g,
    "",
  ) || "event";
}

function parseJson(value: string): unknown {
  try {
    return JSON.parse(value);
  } catch {
    return undefined;
  }
}

function jsonPreview(value: unknown): string {
  try {
    return JSON.stringify(value, null, 2) ?? "null";
  } catch {
    return String(value);
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
