import { invocationInput } from "./composer-invocation.ts";
import { CLIENT_COMMANDS } from "#lib/generated/protocol.ts";
import type { Segment } from "#lib/generated/protocol.ts";
import type { GenericConfigCommand } from "./worker-config.ts";

export type WorkerConsoleInputKind =
  | "user"
  | "notify"
  | "compact"
  | "register_peer";

export type WorkerConsoleInputRequest = {
  kind: WorkerConsoleInputKind;
  content: string;
  // Flow segmentは同名でも新規インスタンスの開始要求。既存の固定された
  // active Flowを継続するときは、Flow segmentなしの通常テキストを送る。
  segments?: Segment[];
};

export type ComposerCommandResult =
  | {
    ok: true;
    request?: WorkerConsoleInputRequest;
    action?: "rewind";
    config?: GenericConfigCommand;
    notice?: string;
  }
  | { ok: false; message: string };

type CommandSpec = {
  usage: string;
  description: string;
};

// Command names, aliases, usage, and descriptions are owned by the Rust
// protocol crate's shared spec table; this client only adds execution.
const WEB_COMMANDS = CLIENT_COMMANDS.filter((spec) =>
  spec.surfaces.includes("web")
);

export const COMMANDS: Record<string, CommandSpec> = Object.fromEntries(
  WEB_COMMANDS.flatMap((spec) => {
    const entry: CommandSpec = {
      usage: `:${spec.usage}`,
      description: spec.description,
    };
    return [
      [spec.name, entry],
      ...spec.aliases.map((alias) => [alias, entry] as const),
    ];
  }),
);

export function buildComposerRequest(value: string): ComposerCommandResult {
  const content = value.trim();
  if (!content) {
    return { ok: false, message: "Input is empty." };
  }
  if (content.startsWith(":")) {
    return buildColonCommand(content.slice(1));
  }
  const segments = parseSigilSegments(content);
  return {
    ok: true,
    request: {
      kind: "user",
      content,
      segments: segments.some((segment) => segment.kind !== "text")
        ? segments
        : undefined,
    },
  };
}

export interface ComposerSegmentsRequestOptions {
  preserveExactText?: boolean;
}

export function buildComposerSegmentsRequest(
  sourceSegments: readonly Segment[],
  options: ComposerSegmentsRequestOptions = {},
): ComposerCommandResult {
  if (sourceSegments.some((segment) => segment.kind === "unknown")) {
    return { ok: false, message: "Finish or remove incomplete structured input before sending." };
  }
  const hasRichSegment = sourceSegments.some((segment) => segment.kind !== "text");
  if (!hasRichSegment) {
    const content = sourceSegments.map(segmentContent).join("");
    if (!options.preserveExactText || content.trimStart().startsWith(":")) {
      return buildComposerRequest(content);
    }
    if (!content.trim()) {
      return { ok: false, message: "Input is empty." };
    }
    const segments = coalesceTextSegments(
      sourceSegments.flatMap((segment) =>
        segment.kind === "text"
          ? parseSigilSegments(segment.content)
          : [segment]
      ),
    );
    return {
      ok: true,
      request: { kind: "user", content, segments },
    };
  }

  const content = sourceSegments.map(segmentContent).join("");
  if (!content.trim()) {
    return { ok: false, message: "Input is empty." };
  }
  const leadingText = sourceSegments[0]?.kind === "text"
    ? sourceSegments[0].content
    : "";
  if (leadingText.trimStart().startsWith(":")) {
    return {
      ok: false,
      message:
        "Commands cannot include paste or attachment chips. Remove the chip or send it as a message.",
    };
  }

  const segments: Segment[] = [];
  for (const segment of sourceSegments) {
    if (segment.kind === "text") {
      segments.push(...parseSigilSegments(segment.content));
    } else {
      segments.push(segment);
    }
  }
  return {
    ok: true,
    request: {
      kind: "user",
      content,
      segments: coalesceTextSegments(segments),
    },
  };
}

function segmentContent(segment: Segment): string {
  switch (segment.kind) {
    case "text":
    case "paste":
      return segment.content;
    case "file_ref":
      return `@${segment.path}`;
    case "flow":
      return segment.selector;
    case "feature_invoke":
      return invocationInput(segment.invocation);
    case "paste_artifact":
      return "[Restored paste]";
    case "uploaded_file":
      return `[Attached file: ${segment.file.file_name}]`;
    default:
      return "";
  }
}

function buildColonCommand(commandLine: string): ComposerCommandResult {
  const [name = "", ...argv] = commandLine.trim().split(/\s+/).filter(Boolean);
  if (!name) {
    return {
      ok: false,
      message: "Empty command. Type :help for available commands.",
    };
  }
  switch (name) {
    case "help":
    case "?":
      return helpCommand(argv);
    case "noop":
      if (argv.length > 0) {
        return invalidUsage("noop");
      }
      return { ok: true, notice: "noop: no action" };
    case "compact":
      if (argv.length > 0) {
        return invalidUsage("compact");
      }
      return {
        ok: true,
        request: { kind: "compact", content: "" },
        notice: "compact requested",
      };
    case "rewind":
    case "rollback":
      if (argv.length > 0) {
        return invalidUsage("rewind");
      }
      return {
        ok: true,
        action: "rewind",
      };
    case "peer":
      if (argv.length !== 1) {
        return invalidUsage("peer");
      }
      return {
        ok: true,
        request: { kind: "register_peer", content: argv[0] },
        notice: `peer metadata registration requested with \`${argv[0]}\``,
      };
    case "notify": {
      const message = commandLine.trim().slice(name.length).trimStart();
      if (!message) {
        return invalidUsage("notify");
      }
      return { ok: true, request: { kind: "notify", content: message } };
    }
    case "config": {
      const rest = commandLine.trim().slice(name.length).trimStart();
      const [sub = "", ...subArgv] = rest.length > 0 ? rest.split(/\s+/) : [];
      if (rest.length === 0 || sub === "list") {
        if (subArgv.length > 0) return invalidUsage("config");
        return { ok: true, config: { kind: "list" } };
      }
      if (sub === "show") {
        if (subArgv.length > 1) return invalidUsage("config");
        return {
          ok: true,
          config: { kind: "show", ...(subArgv[0] ? { key: subArgv[0] } : {}) },
        };
      }
      if (sub === "set") {
        const key = subArgv[0] ?? "";
        const afterSet = rest.slice(sub.length).trimStart();
        const valueRaw = afterSet.slice(key.length).trim();
        if (!key || !valueRaw) return invalidUsage("config");
        let value: unknown;
        try {
          value = JSON.parse(valueRaw);
        } catch {
          value = valueRaw;
        }
        return { ok: true, config: { kind: "set", key, value } };
      }
      return invalidUsage("config");
    }
    default:
      return {
        ok: false,
        message: `Unknown command: ${name}. Type :help for available commands.`,
      };
  }
}

function helpCommand(argv: string[]): ComposerCommandResult {
  if (argv.length > 1) {
    return invalidUsage("help");
  }
  const name = argv[0];
  if (name) {
    const spec = COMMANDS[name];
    if (!spec) {
      return {
        ok: false,
        message: `Unknown command: ${name}. Type :help for available commands.`,
      };
    }
    return {
      ok: true,
      notice: `command: ${name} — usage: ${spec.usage}. ${spec.description}`,
    };
  }
  const list = WEB_COMMANDS
    .map((spec) => `${spec.name} (${COMMANDS[spec.name].usage})`)
    .join(", ");
  return {
    ok: true,
    notice: `available commands: ${list}. A Flow segment requests a new Flow instance, even for the same name. An active Flow rejects new starts without changing the existing instance. To continue the pinned active Flow, send normal text without a Flow segment.`,
  };
}

function invalidUsage(name: string): ComposerCommandResult {
  return {
    ok: false,
    message: `Invalid arguments. Usage: ${COMMANDS[name].usage}`,
  };
}

export function parseSigilSegments(input: string): Segment[] {
  const segments: Segment[] = [];
  const pattern = /(^|\s)([@])([^\s]+)/g;
  let cursor = 0;
  let match: RegExpExecArray | null;
  while ((match = pattern.exec(input)) !== null) {
    const leading = match[1] ?? "";
    const sigil = match[2];
    const value = match[3];
    const atomStart = match.index + leading.length;
    if (atomStart > cursor) {
      segments.push({ kind: "text", content: input.slice(cursor, atomStart) });
    }
    segments.push(sigilSegment(sigil, value));
    cursor = atomStart + sigil.length + value.length;
  }
  if (cursor < input.length) {
    segments.push({ kind: "text", content: input.slice(cursor) });
  }
  return coalesceTextSegments(
    segments.length > 0 ? segments : [{ kind: "text", content: input }],
  );
}

function sigilSegment(sigil: string, value: string): Segment {
  switch (sigil) {
    case "@":
      return { kind: "file_ref", path: value };
    default:
      return { kind: "text", content: `${sigil}${value}` };
  }
}

function coalesceTextSegments(segments: Segment[]): Segment[] {
  const coalesced: Segment[] = [];
  for (const segment of segments) {
    const last = coalesced.at(-1);
    if (segment.kind === "text" && last?.kind === "text") {
      last.content += segment.content;
    } else {
      coalesced.push(segment);
    }
  }
  return coalesced;
}
