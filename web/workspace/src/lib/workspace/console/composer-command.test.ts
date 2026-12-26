import {
  buildComposerRequest,
  buildComposerSegmentsRequest,
  parseSigilSegments,
} from "./composer-command.ts";

declare const Deno: { test(name: string, fn: () => void): void };

function assertEquals<T>(actual: T, expected: T): void {
  const a = JSON.stringify(actual);
  const e = JSON.stringify(expected);
  if (a !== e) throw new Error(`Expected ${e}, got ${a}`);
}

Deno.test("compact and rewind remain explicit Composer commands", () => {
  assertEquals(buildComposerSegmentsRequest([{ kind: "text", content: ":compact" }]), {
    ok: true, request: { kind: "compact", content: "" }, notice: "compact requested",
  });
  assertEquals(buildComposerRequest(":rewind"), {
    ok: true, action: "rewind",
  });
});

Deno.test("parseSigilSegments turns file sigils into file refs", () => {
  assertEquals(parseSigilSegments("read @src/main.rs"), [
    { kind: "text", content: "read " },
    { kind: "file_ref", path: "src/main.rs" },
  ]);
});

Deno.test("parseSigilSegments leaves hash sigils as plain text", () => {
  assertEquals(parseSigilSegments("ask #memory"), [{
    kind: "text",
    content: "ask #memory",
  }]);
});

Deno.test("Flow starts require an explicit segment while the same selector text remains continuation input", () => {
  const selector = "builtin:coder-review";
  assertEquals(buildComposerSegmentsRequest([{ kind: "flow", selector }]), {
    ok: true,
    request: {
      kind: "user",
      content: selector,
      segments: [{ kind: "flow", selector }],
    },
  });
  assertEquals(buildComposerRequest(selector), {
    ok: true,
    request: { kind: "user", content: selector },
  });
});

Deno.test("uploaded-file-only input remains a typed run request", () => {
  const file = {
    artifact_id: "01900000-0000-7000-8000-000000000001",
    file_name: "notes.md",
    media_type: "text/markdown",
    created_at_ms: 1,
    availability: "available" as const,
    byte_len: 12,
    sha256: "a".repeat(64),
  };
  assertEquals(buildComposerSegmentsRequest([{ kind: "uploaded_file", file }]), {
    ok: true,
    request: {
      kind: "user",
      content: "[Attached file: notes.md]",
      segments: [{ kind: "uploaded_file", file }],
    },
  });
});

Deno.test("config command parses list, show, and set with JSON values", () => {
  assertEquals(buildComposerRequest(":config"), {
    ok: true,
    config: { kind: "list" },
  });
  assertEquals(buildComposerRequest(":config show"), {
    ok: true,
    config: { kind: "show" },
  });
  assertEquals(buildComposerRequest(":config show core.compaction"), {
    ok: true,
    config: { kind: "show", key: "core.compaction" },
  });
  assertEquals(buildComposerRequest(':config set core.compaction {"threshold": 300}'), {
    ok: true,
    config: { kind: "set", key: "core.compaction", value: { threshold: 300 } },
  });
  assertEquals(buildComposerRequest(":config set core.compaction null"), {
    ok: true,
    config: { kind: "set", key: "core.compaction", value: null },
  });
  assertEquals(buildComposerRequest(":config set feature.x some-token"), {
    ok: true,
    config: { kind: "set", key: "feature.x", value: "some-token" },
  });
  assertEquals(buildComposerRequest(":config set"), {
    ok: false,
    message: "Invalid arguments. Usage: :config [show [key] | set <key> <value>]",
  });
  assertEquals(buildComposerRequest(":config wat"), {
    ok: false,
    message: "Invalid arguments. Usage: :config [show [key] | set <key> <value>]",
  });
});

Deno.test("notify command exposes the operation instead of a System-role input", () => {
  assertEquals(buildComposerRequest(":notify reread the Ticket"), {
    ok: true,
    request: { kind: "notify", content: "reread the Ticket" },
  });
  assertEquals(buildComposerRequest(":system reread the Ticket"), {
    ok: false,
    message: "Unknown command: system. Type :help for available commands.",
  });
});
