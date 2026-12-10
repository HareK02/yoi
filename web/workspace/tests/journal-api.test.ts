declare const Deno: {
  test(name: string, fn: () => void | Promise<void>): void;
};
function assertEquals(actual: unknown, expected: unknown): void {
  if (JSON.stringify(actual) !== JSON.stringify(expected)) {
    throw new Error(
      `Expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`,
    );
  }
}
function assertThrows(fn: () => void): void {
  try {
    fn();
  } catch {
    return;
  }
  throw new Error("Expected rejection");
}
import {
  boundedParam,
  journalHref,
  loadJournal,
  offsetParam,
  parseJournalResponse,
} from "../src/lib/workspace/memory/journal-api.ts";

import {
  failedJob,
  finalizingJob,
  notRequiredJob,
} from "../test/journal-recording-fixture.ts";

// transport/parserの局所契約。認可と保存接続はRustの実router/store試験が所有する。
const selector = {
  memory_id: "memory",
  change_id: "change",
  candidate_id: "candidate",
};
const entry = {
  id: "entry",
  journal_id: "journal",
  position: 1,
  state: "fixed",
  title: "認証方式を整理した",
  correction_refs: [],
  content_token: "token",
  created_at: "2026-10-16T00:00:00Z",
  updated_at: "2026-10-16T00:00:00Z",
  fixed_at: null,
};
const journal = {
  id: "journal",
  subject_id: "subject",
  source_session_id: "session",
  title: "認証のSession",
  current_position_bytes: 0,
  process_order: 1,
  process_byte: 0,
  state_token: "token",
  created_at: entry.created_at,
  updated_at: entry.updated_at,
};
const original = { state: "missing", history_href: null };
function sessionsResponse(
  input_handoff: unknown,
  unreflected_sources = false,
  recording_job: unknown = null,
) {
  return {
    kind: "sessions",
    value: {
      items: [{
        journal,
        unreflected_sources,
        original_source: original,
        input_handoff,
        recording_job,
      }],
      next: null,
    },
  };
}
Deno.test("Journal input admission is independent of producer removal and Journal reflection", () => {
  for (const producer of ["released", "removing", "removed"]) {
    for (const status of ["pending", "admitted", "subject_deleted"]) {
      for (const unreflected of [false, true]) {
        const observation = {
          producer,
          status,
          cause: status === "pending" ? "job_pending" : null,
        };
        const parsed = parseJournalResponse(
          sessionsResponse(observation, unreflected),
          "sessions",
          "subject",
        ).items[0];
        assertEquals(parsed.input_handoff, observation);
        assertEquals(parsed.unreflected_sources, unreflected);
      }
    }
  }
  assertEquals(
    parseJournalResponse(sessionsResponse(null), "sessions").items[0]
      .input_handoff,
    null,
  );
});
Deno.test("Journal input handoff decodes bounded causes without inferring admission", () => {
  for (
    const cause of [
      null,
      "recording_disabled",
      "source_unavailable",
      "ownership_unknown",
      "job_pending",
      "job_failed",
      "execution_unconfirmed",
      "storage_unavailable",
    ]
  ) {
    const observation = { producer: "removed", status: "pending", cause };
    assertEquals(
      parseJournalResponse(sessionsResponse(observation), "sessions").items[0]
        .input_handoff,
      observation,
    );
  }
});
Deno.test("Journal input handoff rejects malformed and superseded observations", () => {
  for (
    const invalid of [
      undefined,
      {},
      { producer: "missing", status: "pending", cause: null },
      { producer: "removed", status: "completed", cause: null },
      { producer: "removed", completed: true, cause: null },
      { producer: "removed", status: "admitted", cause: "job_failed" },
      { producer: "released", status: "subject_deleted", cause: "job_pending" },
      { producer: "released", status: "pending", cause: "arbitrary_text" },
      { producer: "released", status: "pending" },
    ]
  ) {
    assertThrows(() =>
      parseJournalResponse(sessionsResponse(invalid), "sessions")
    );
  }
});
Deno.test("Journal sessions transport preserves admitted input with unreflected originals", async () => {
  const requests: { path: string; request: unknown }[] = [];
  const observation = { producer: "removed", status: "admitted", cause: null };
  const fetcher = ((path: string, init: RequestInit) => {
    requests.push({ path, request: JSON.parse(String(init.body)) });
    return Promise.resolve(Response.json(sessionsResponse(observation, true)));
  }) as typeof fetch;
  const request = { action: "sessions" as const, after: null, limit: 20 };
  const result = await loadJournal(fetcher, "workspace", "subject", request);
  assertEquals(result.error, null);
  assertEquals(result.data?.items[0].input_handoff, observation);
  assertEquals(result.data?.items[0].unreflected_sources, true);
  assertEquals(requests, [{
    path: "/api/w/workspace/subjektiv/subjects/subject/journal-browser",
    request,
  }]);
});
Deno.test("Journal parser preserves missing originals independently of linked saved entries", () => {
  const value = {
    selector,
    sources: [{
      link: {
        source_index: 0,
        original_source: "missing",
        connection: {
          state: "linked",
          journal_id: "journal",
          entry_id: "entry",
          target: "available",
          reconsideration: true,
        },
      },
      entry,
      original_source: original,
    }],
    total_sources: 8,
    next_source_index: 1,
  };
  const parsed = parseJournalResponse(
    { kind: "memory_sources", value },
    "memory_sources",
  );
  assertEquals(parsed.sources[0].entry?.title, entry.title);
  assertEquals(parsed.sources[0].original_source.state, "missing");
  assertEquals(parsed.next_source_index, 1);
  assertThrows(() =>
    parseJournalResponse({
      kind: "memory_sources",
      value: {
        ...value,
        sources: [{ ...value.sources[0], entry: { ...entry, id: "other" } }],
      },
    }, "memory_sources")
  );
});
Deno.test("Journal parser rejects wrong Subject, response kind, unbounded lists and unsafe history hrefs", () => {
  const value = {
    journal,
    entry,
    correction_targets: [{
      ...entry,
      journal_id: "another-journal",
      id: "another-entry",
    }],
    original_source: original,
  };
  assertEquals(
    parseJournalResponse({ kind: "entry", value }, "entry", "subject")
      .correction_targets[0].journal_id,
    "another-journal",
  );
  assertThrows(() =>
    parseJournalResponse({ kind: "entry", value }, "entry", "other-subject")
  );
  assertThrows(() => parseJournalResponse({ kind: "text", value }, "entry"));
  assertThrows(() =>
    parseJournalResponse({
      kind: "entries",
      value: { items: Array(33).fill(entry), next: null },
    }, "entries")
  );
  assertThrows(() =>
    parseJournalResponse({
      kind: "entry",
      value: {
        ...value,
        original_source: {
          state: "available",
          history_href: "javascript:alert(1)",
        },
      },
    }, "entry")
  );
  assertThrows(() =>
    parseJournalResponse({
      kind: "entry",
      value: { ...value, entry: { ...entry, state: "recorded" } },
    }, "entry")
  );
  assertThrows(() =>
    parseJournalResponse({
      kind: "text",
      value: {
        text: "x".repeat(16385),
        next_byte: null,
        content_token: "token",
      },
    }, "text")
  );
});
Deno.test("Journal transport reads immutable links without reconciling and rejects a mismatched selector", async () => {
  const requests: { path: string; request: unknown }[] = [];
  const fetcher = ((path: string, init: RequestInit) => {
    requests.push({ path, request: JSON.parse(String(init.body)) });
    return Promise.resolve(
      Response.json({
        kind: "memory_sources",
        value: {
          selector,
          sources: [],
          total_sources: 0,
          next_source_index: null,
        },
      }),
    );
  }) as typeof fetch;
  const request = {
    action: "memory_sources" as const,
    selector,
    source_offset: 3,
    limit: 20,
  };
  assertEquals(
    (await loadJournal(fetcher, "workspace", "subject", request)).error,
    null,
  );
  assertEquals(requests, [{
    path: "/api/w/workspace/subjektiv/subjects/subject/journal-browser",
    request,
  }]);
  const mismatch = await loadJournal(fetcher, "workspace", "subject", {
    ...request,
    selector: { ...selector, change_id: "other" },
  });
  assertEquals(mismatch.data, null);
  assertEquals(mismatch.error, "Journal API response is invalid");
});
Deno.test("Journal HTTP denial and transport failure remain failures, not empty pages", async () => {
  for (
    const [fetcher, status] of [
      [
        () => Promise.resolve(new Response("not authorized", { status: 403 })),
        403,
      ],
      [() => Promise.reject(new Error("offline")), undefined],
    ] as const
  ) {
    const value = await loadJournal(
      fetcher as typeof fetch,
      "workspace",
      "subject",
      {
        action: "entries",
        journal_id: null,
        query: null,
        after: null,
        limit: 20,
      },
    );
    assertEquals(value.data, null);
    assertEquals(value.status, status);
    assertEquals(value.error !== null, true);
  }
});
Deno.test("Journal links retain exact selected entry and bounded URL offsets", () => {
  const url = new URL(
    journalHref("workspace", "subject/a", {
      journal: "journal",
      entry: "entry&selected",
      q: "日本語",
    }),
    "https://example.com",
  );
  assertEquals(url.pathname, "/w/workspace/subjektiv/subject%2Fa/journal");
  assertEquals(url.searchParams.get("entry"), "entry&selected");
  assertEquals(
    boundedParam(new URLSearchParams({ q: "あ".repeat(5) }), "q", 14),
    null,
  );
  assertEquals(offsetParam(new URLSearchParams({ offset: "-1" }), "offset"), 0);
  assertEquals(
    offsetParam(new URLSearchParams({ offset: "27" }), "offset"),
    27,
  );
});

Deno.test("latest retained Job preserves accepted result, finalization and application independently", () => {
  for (const job of [null, finalizingJob, failedJob, notRequiredJob]) {
    for (const unreflected of [false, true]) {
      const parsed = parseJournalResponse(
        sessionsResponse(null, unreflected, job),
        "sessions",
        "subject",
      ).items[0];
      assertEquals(parsed.recording_job, job);
      assertEquals(parsed.unreflected_sources, unreflected);
      assertEquals(parsed.journal.process_byte, journal.process_byte);
      assertEquals(parsed.original_source, original);
    }
  }
});

Deno.test("domain result handling failure preserves the completed execution observation", () => {
  const job = {
    ...notRequiredJob,
    result_handling: {
      job_id: notRequiredJob.job_id,
      attempt_id: notRequiredJob.attempt_id,
      state: "failed" as const,
      detail: "Retirement remains owned by the Journal receiver",
      updated_at: "2026-12-10T00:00:00Z",
    },
  };
  assertEquals(
    parseJournalResponse(sessionsResponse(null, true, job), "sessions")
      .items[0].recording_job,
    job,
  );
  assertThrows(() =>
    parseJournalResponse(
      sessionsResponse(null, true, {
        ...job,
        result_handling: { ...job.result_handling, state: "running" },
      }),
      "sessions",
    )
  );
});

Deno.test("Job parser accepts every public state without inferring lifecycle transitions", () => {
  const variants = {
    state: ["pending", "finalizing", "completed", "failed"],
    attempt_state: [
      "reserved",
      "dispatching",
      "dispatched",
      "completed",
      "failed",
    ],
    application: [null, "applied", "not_required"],
    cleanup_state: [null, "pending", "executing", "completed", "failed"],
    input_disposition: ["available", "reclaimed", "erased"],
    result_accepted: [false, true],
  };
  for (const [key, values] of Object.entries(variants)) {
    for (const value of values) {
      const job = { ...finalizingJob, [key]: value };
      assertEquals(
        parseJournalResponse(sessionsResponse(null, true, job), "sessions")
          .items[0].recording_job,
        job,
      );
    }
  }
  for (
    const state of [
      "known",
      "legacy_without_facts",
      "unsupported",
      "corrupt",
      "not_visible",
    ]
  ) {
    for (const key of ["failure", "cleanup_failure"]) {
      const job = {
        ...failedJob,
        [key]: { state, domain: null, reason: null, explanation: null },
      };
      assertEquals(
        parseJournalResponse(sessionsResponse(null, true, job), "sessions")
          .items[0].recording_job,
        job,
      );
    }
  }
});

Deno.test("Job parser requires explicit nullable fields, typed enums and bounded identities", () => {
  const parse = (job: unknown) =>
    parseJournalResponse(sessionsResponse(null, true, job), "sessions");
  for (const key of Object.keys(finalizingJob)) {
    const job: Record<string, unknown> = { ...finalizingJob };
    delete job[key];
    assertThrows(() => parse(job));
  }
  const missing = sessionsResponse(null);
  delete (missing.value.items[0] as Partial<typeof missing.value.items[0]>)
    .recording_job;
  assertThrows(() => parseJournalResponse(missing, "sessions"));
  for (
    const job of [
      {},
      [],
      false,
      "failed",
      { ...finalizingJob, state: "success" },
      { ...finalizingJob, attempt_state: "running" },
      { ...finalizingJob, result_accepted: "true" },
      { ...finalizingJob, application: "success" },
      { ...finalizingJob, cleanup_state: "done" },
      { ...finalizingJob, input_disposition: "removed" },
      { ...finalizingJob, job_id: "" },
      { ...finalizingJob, attempt_id: "\nunsafe" },
      { ...finalizingJob, job_id: "x".repeat(513) },
      ...[-1, 1.5, NaN, Infinity, Number.MAX_SAFE_INTEGER + 1, "1"].map(
        (attempt) => ({ ...finalizingJob, attempt }),
      ),
    ]
  ) assertThrows(() => parse(job));
  for (const key of ["failure", "cleanup_failure"]) {
    for (
      const failure of [
        {},
        [],
        "timeout",
        { ...failedJob.failure, state: "missing" },
        { ...failedJob.failure, domain: 1 },
        { ...failedJob.failure, reason: false },
        { ...failedJob.failure, explanation: {} },
        { ...failedJob.failure, explanation: "x".repeat(16385) },
      ]
    ) assertThrows(() => parse({ ...failedJob, [key]: failure }));
    for (const field of ["state", "domain", "reason", "explanation"]) {
      const failure: Record<string, unknown> = { ...failedJob.failure };
      delete failure[field];
      assertThrows(() => parse({ ...failedJob, [key]: failure }));
    }
  }
});

Deno.test("sessions transport exposes failed Job while source and checkpoint remain independent, read-only facts", async () => {
  const requests: unknown[] = [];
  const fetcher = ((_url: string, init: RequestInit) => {
    requests.push(JSON.parse(String(init.body)));
    return Promise.resolve(
      Response.json(
        sessionsResponse(
          { producer: "released", status: "admitted", cause: null },
          true,
          failedJob,
        ),
      ),
    );
  }) as typeof fetch;
  const request = { action: "sessions" as const, after: null, limit: 20 };
  const result = await loadJournal(fetcher, "workspace", "subject", request);
  assertEquals(result.error, null);
  assertEquals(result.data?.items[0].recording_job, failedJob);
  assertEquals(result.data?.items[0].original_source, original);
  assertEquals(result.data?.items[0].unreflected_sources, true);
  assertEquals(requests, [request]);
});
