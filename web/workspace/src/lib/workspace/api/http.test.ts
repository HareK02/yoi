import {
  HttpResponseError,
  loadJson,
  loadWorkspaceSkillCatalog,
  loadWorkspaceSkillDetail,
  workspaceApiJson,
  workspaceApiJsonWithBody,
  workspaceApiPath,
  workspaceRoute,
  workspaceSkillActivationPath,
  workspaceSkillCatalogPath,
  workspaceSkillDetailPath,
} from "./http.ts";
import { SKILL_API_LIMITS } from "#lib/generated/skill-api.ts";

declare const Deno: {
  test(name: string, fn: () => Promise<void> | void): void;
  readTextFile(path: string | URL): Promise<string>;
};

function assertEquals<T>(actual: T, expected: T): void {
  const actualJson = JSON.stringify(actual);
  const expectedJson = JSON.stringify(expected);
  if (actualJson !== expectedJson) {
    throw new Error(`Expected ${expectedJson}, got ${actualJson}`);
  }
}

function assert(condition: unknown, message: string): asserts condition {
  if (!condition) {
    throw new Error(message);
  }
}

Deno.test("workspace route helpers scope browser routes and API by immutable workspace id", () => {
  assertEquals(workspaceRoute("workspace 1"), "/w/workspace%201");
  assertEquals(
    workspaceRoute("workspace 1", "/tickets"),
    "/w/workspace%201/tickets",
  );
  assertEquals(
    workspaceApiPath("workspace 1", "/repositories/repo-a"),
    "/api/w/workspace%201/repositories/repo-a",
  );
});

Deno.test("root layout leaves Workspace selection explicit", async () => {
  const layout = await Deno.readTextFile(
    new URL("./../../../routes/+layout.ts", import.meta.url),
  );
  assert(
    !layout.includes('"/api/workspace"') &&
      !layout.includes("redirect(") &&
      layout.includes("listWorkspaces(fetch)") &&
      layout.includes("accessibleWorkspaces"),
    "root layout may list accessible Workspaces but must not infer or redirect to a singleton Workspace",
  );
});

Deno.test("Workspace route changes dispose old multiplexed subscription state", async () => {
  const [layout, multiplexer] = await Promise.all([
    Deno.readTextFile(
      new URL(
        "./../../../routes/w/[workspaceId]/+layout.svelte",
        import.meta.url,
      ),
    ),
    Deno.readTextFile(new URL("./../multiplexer.ts", import.meta.url)),
  ]);
  assert(
    layout.includes("disposeWorkspaceMultiplexer(workspaceId)") &&
      multiplexer.includes("multiplexers.delete(workspaceId)") &&
      multiplexer.includes("this.#subscriptions.clear()") &&
      multiplexer.includes("this.#socket?.close()"),
    "changing Workspace must dispose old subscriptions and transport state",
  );
});

Deno.test("Skill API paths use workspace backend scoped endpoints", () => {
  assertEquals(workspaceSkillCatalogPath("ws 1"), "/api/w/ws%201/skills");
  assertEquals(
    workspaceSkillDetailPath("ws 1", "triage-errors"),
    "/api/w/ws%201/skills/triage-errors",
  );
  assertEquals(
    workspaceSkillActivationPath("ws 1", "triage-errors"),
    "/api/w/ws%201/skills/triage-errors/activate",
  );
});

Deno.test("loadWorkspaceSkillCatalog fetches lightweight catalog", async () => {
  const result = await loadWorkspaceSkillCatalog(
    ((input: RequestInfo | URL) => {
      assertEquals(String(input), "/api/w/ws-1/skills");
      return Promise.resolve(
        new Response(
          JSON.stringify({
            authority: "workspace-config-skills-v1",
            projection: {
              tree_digest: "tree-digest",
            },
            entries: [{
              name: "triage-errors",
              description: "Use when triaging errors.",
              activation_status: "active",
              projection_status: "valid",
              provenance: {
                kind: "workspace",
                id: "workspace:triage-errors",
                virtual_path: "skills/triage-errors/SKILL.md",
                source_digest: "source-digest",
                tree_digest: "tree-digest",
              },
              overrides: [],
              diagnostics: [],
            }],
            diagnostics: [],
          }),
          { status: 200 },
        ),
      );
    }) as typeof fetch,
    "ws-1",
  );

  assertEquals(result.error, null);
  assertEquals(result.data?.entries[0].name, "triage-errors");
  assertEquals(JSON.stringify(result.data).includes("SKILL.md body"), false);
});

Deno.test("Skill loaders redact and bound non-success response diagnostics", async () => {
  const secret = "SENSITIVE-SKILL-BODY-CONTENT".repeat(300);
  const result = await loadWorkspaceSkillCatalog(
    (() =>
      Promise.resolve(new Response(secret, { status: 500 }))) as typeof fetch,
    "ws-1",
  );

  assertEquals(result.data, null);
  assertEquals(result.error, "Skill API request failed with HTTP 500");
  assert(
    !result.error?.includes(secret.slice(0, 64)),
    "Skill API diagnostic must not expose response body content",
  );
  assert(
    (result.error?.length ?? 0) <= 256,
    "Skill API diagnostic must remain bounded",
  );
});

Deno.test("Skill loaders stop reading success responses above the wire byte limit", async () => {
  const oversized = `{"body":"${
    "x".repeat(SKILL_API_LIMITS.maxResponseBytes + 1)
  }"}`;
  const result = await loadWorkspaceSkillDetail(
    (() =>
      Promise.resolve(
        new Response(oversized, { status: 200 }),
      )) as typeof fetch,
    "ws-1",
    "release",
  );

  assertEquals(result.data, null);
  assertEquals(result.error, "Skill API response exceeds its byte limit");
  assert(
    !result.error?.includes(oversized.slice(0, 64)),
    "Skill API diagnostic must not expose oversized response content",
  );
});

Deno.test("Skill loaders retain only matched codes and the observed tree", async () => {
  const treeDigest = `sha256:${"c".repeat(64)}`;
  for (
    const [status, code, digest, known] of [
      [502, "skill_evaluation_failed", treeDigest, true],
      [502, "skill_projection_missing", treeDigest, true],
      [502, "skill_projection_invalid", treeDigest, true],
      [404, "skill_not_found", treeDigest, true],
      [403, "skill_projection_invalid", treeDigest, false],
      [502, "private", treeDigest, false],
      [502, "skill_projection_invalid", "sha256:private", false],
    ] as const
  ) {
    const result = await loadWorkspaceSkillDetail(
      () =>
        Promise.resolve(Response.json({
          error: "private",
          message: "private",
          diagnostics: [
            { code, severity: "error", message: "private" },
            { code: "skill_tree_digest", severity: "info", message: digest },
          ],
        }, { status })),
      "ws-1",
      "triage-errors",
    );
    assertEquals(result.skillFailure, known ? { code, treeDigest } : undefined);
    assert(!JSON.stringify(result).includes("private"), "raw HTTP failure");
  }
});

const policy = { diagnosticLabel: "Test", maxResponseBytes: 1024 };
const jsonHeaders = { "content-type": "application/json" };
const diagnostic = (code: string) => ({
  error: "Conflict",
  message: "PRIVATE",
  diagnostics: [{ severity: "error", code, message: "PRIVATE" }],
});
function fail(body: BodyInit) {
  return new Response(body, { status: 409, headers: jsonHeaders });
}

Deno.test("Worker removal is a closed pin refusal only with the matching conflict status", async () => {
  const code = "workspace_worker_retention_removal_conflict";
  const result = await loadJson(
    async () => Response.json(diagnostic(code), { status: 409 }),
    "/pin",
    undefined,
    undefined,
    policy,
  );
  assertEquals(result.failure, { status: 409, kind: "diagnostic", code });
  assert(
    result.error?.includes("Pin state was not changed because Worker removal"),
    "explain the removal refusal",
  );
  assert(
    !result.error?.includes("PRIVATE"),
    "do not forward arbitrary server text",
  );
  const mismatched = await loadJson(
    async () => Response.json(diagnostic(code), { status: 403 }),
    "/pin",
    undefined,
    undefined,
    policy,
  );
  assertEquals(mismatched.failure, { status: 403, kind: "invalid" });
});

Deno.test("same HTTP status preserves distinct allowlisted diagnostics, never arbitrary fields or ambiguous JSON", async () => {
  for (const code of ["ticket_conflict", "ticket_locked"] as const) {
    const result = await loadJson(
      async () => Response.json(diagnostic(code), { status: 409 }),
      "/PRIVATE",
      undefined,
      undefined,
      policy,
    );
    assertEquals(result.failure, { status: 409, kind: "diagnostic", code });
    assert(
      result.error?.includes(code === "ticket_locked" ? "locked" : "conflicts"),
      "Missing cause",
    );
    assert(!JSON.stringify(result).includes("PRIVATE"), "Free text exposed");
  }
  const good = diagnostic("ticket_locked");
  for (
    const invalid of [{ ...good, error: "Internal Server Error" }, {
      ...good,
      message: "",
    }]
  ) {
    const result = await loadJson(
      async () => fail(JSON.stringify(invalid)),
      "/test",
    );
    assertEquals(result.failure?.kind, "invalid");
    assertEquals(result.status, 409);
  }
  for (
    const body of [
      JSON.stringify(diagnostic("PRIVATE")),
      JSON.stringify(diagnostic("ticket_not_found")),
      JSON.stringify({
        ...good,
        diagnostics: [...good.diagnostics, ...good.diagnostics],
      }),
      JSON.stringify(good).replace('"code":', '"code":"PRIVATE","code":'),
    ]
  ) {
    const result = await loadJson(async () => fail(body), "/PRIVATE");
    assertEquals(result.status, 409);
    assert(
      result.failure?.kind !== "diagnostic" &&
        !JSON.stringify(result).includes("PRIVATE"),
      "Untrusted diagnostic",
    );
  }
});

Deno.test("only validated Problems retain closed reason and safe support UUID", async () => {
  const correlation = "01900000-0000-7000-8000-000000000001";
  const failure = {
    version: 1,
    required_extensions: [],
    domain: "repository",
    category: "invalid_input",
    reason: "unknown_repository",
    details_version: 1,
    details: { reason: "unknown_repository", operation: "summary_by_key" },
    explanation: "PRIVATE",
    context: {
      operations: [],
      diagnostics: [],
      causes: [],
      correlation,
      supplementary_omitted: false,
    },
  };
  const receive = async (yoi_failure: unknown, status = 404) => {
    const result = await loadJson(
      async () =>
        Response.json({
          type: "urn:yoi:problem:repository",
          instance: "/PRIVATE",
          title: "PRIVATE",
          detail: "PRIVATE",
          status,
          yoi_failure,
        }, {
          status: 404,
          headers: {
            "content-type": "application/problem+json; charset=utf-8",
          },
        }),
      "/PRIVATE",
    );
    assert(!JSON.stringify(result).includes("PRIVATE"), "Problem leaked");
    assertEquals(result.status, 404);
    return result.failure;
  };
  const safe = {
    status: 404,
    kind: "problem" as const,
    domain: failure.domain,
    reason: failure.reason,
  };
  assertEquals(await receive(failure), { ...safe, correlation });
  assertEquals(
    await receive({
      ...failure,
      context: { ...failure.context, correlation: "/PRIVATE" },
    }),
    safe,
  );
  assertEquals((await receive(failure, 409))?.kind, "invalid");
  assertEquals(
    (await receive({
      ...failure,
      details: { ...failure.details, reason: "PRIVATE" },
    }))?.kind,
    "invalid",
  );
  assertEquals(
    (await receive({ ...failure, required_extensions: ["PRIVATE"] }))?.kind,
    "unsupported",
  );
});

Deno.test("read, decode, limit and cleanup failures preserve status in loaders and thrown receipts; no resends", async () => {
  const brokenCancel = () => {
    throw new Error("PRIVATE");
  };
  const original = globalThis.fetch;
  try {
    for (
      const [kind, response, discardFailed] of [
        ["invalid_utf8", () => fail(new Uint8Array([255]))],
        ["invalid_json", () => fail("{PRIVATE")],
        ["too_large", () => fail("x".repeat(32769))],
        ["read_failed", () =>
          fail(
            new ReadableStream({
              start(c) {
                c.error(Error("PRIVATE"));
              },
            }),
          )],
        ["other_media", () =>
          new Response("<p>PRIVATE</p>", {
            status: 409,
            headers: { "content-type": "text/html" },
          })],
        [
          "other_media",
          () =>
            new Response(new ReadableStream({ cancel: brokenCancel }), {
              status: 409,
            }),
          true,
        ],
        [
          "too_large",
          () =>
            new Response(new ReadableStream({ cancel: brokenCancel }), {
              status: 409,
              headers: { ...jsonHeaders, "content-length": "999999" },
            }),
          true,
        ],
        ["too_large", () =>
          fail(
            new ReadableStream({
              start(c) {
                c.enqueue(new Uint8Array(32769));
              },
              cancel: brokenCancel,
            }),
          ), true],
      ] as const
    ) {
      let calls = 0;
      globalThis.fetch = async () => {
        calls++;
        return response();
      };
      const result = await loadJson(
        fetch,
        "/PRIVATE",
        undefined,
        undefined,
        policy,
      );
      assertEquals(result.status, 409);
      assertEquals(result.failure?.kind, kind);
      assertEquals(result.failure?.discardFailed, discardFailed);
      assert(
        !JSON.stringify(result).includes("PRIVATE"),
        "Raw response exposed",
      );
      for (const max of [undefined, 1024]) {
        const thrown = await workspaceApiJsonWithBody(
          "/PRIVATE",
          { method: "POST", body: "PRIVATE" },
          undefined,
          max,
        ).catch((e) => e);
        assert(thrown instanceof HttpResponseError, "Missing typed response");
        assertEquals(thrown.status, 409);
        assertEquals(thrown.failure, result.failure);
        assert(
          !String(thrown).includes("PRIVATE"),
          "Raw error or path exposed",
        );
      }
      assertEquals(calls, 3);
    }
    globalThis.fetch = async () => {
      throw Error("PRIVATE (409)");
    };
    const result = await loadJson(fetch, "/PRIVATE");
    assertEquals(result.status, undefined);
    assertEquals(result.failure, undefined);
    const thrown = await workspaceApiJson("/PRIVATE").catch((e) => e);
    assert(
      thrown instanceof Error && !(thrown instanceof HttpResponseError),
      "Invented response",
    );
    assert(!`${thrown}${result.error}`.includes("PRIVATE"), "Transport leaked");
  } finally {
    globalThis.fetch = original;
  }
});

Deno.test("the smaller policy bound applies to errors; 2xx validation and size stay distinct", async () => {
  const small = { ...policy, maxResponseBytes: 3 };
  const load = (response: Response) =>
    loadJson(async () => response, "/PRIVATE", undefined, undefined, small);
  assertEquals(await load(Response.json(123)), { data: 123, error: null });
  assertEquals(
    (await load(Response.json(1234))).error,
    "Test response exceeds its byte limit",
  );
  assertEquals(
    (await load(new Response("{"))).error,
    "Test response could not be decoded as JSON",
  );
  assertEquals(
    (await load(Response.json(diagnostic("ticket_locked"), { status: 409 })))
      .failure?.kind,
    "too_large",
  );
  const invalid = await loadJson(
    async () => Response.json(123),
    "/PRIVATE",
    undefined,
    () => {
      throw Error("PRIVATE");
    },
    small,
  );
  assertEquals(invalid.error, "Test response is invalid");
});

Deno.test("only a canonical empty-diagnostics envelope carries the legacy status receipt", async () => {
  const legacy = { error: "Conflict", message: "PRIVATE", diagnostics: [] };
  for (
    const [body, kind] of [
      [legacy, "legacy_status"],
      [{ ...legacy, error: "Not Found" }, "unsupported"],
      [{ ...legacy, message: "" }, "unsupported"],
      [{ ...legacy, extra: true }, "unsupported"],
      [{ message: "PRIVATE", error: "Conflict" }, "unsupported"],
    ] as const
  ) {
    const result = await loadJson(
      async () => Response.json(body, { status: 409 }),
      "/PRIVATE",
    );
    assertEquals(result.failure?.kind, kind);
    assertEquals(result.status, 409);
    assert(
      !JSON.stringify(result).includes("PRIVATE"),
      "Legacy response exposed",
    );
  }
});

Deno.test("post-edit failures describe the known stage without trusting response prose or IDs", async () => {
  for (
    const [code, status, statusText, stage] of [
      [
        "ticket_post_preimage_unavailable",
        500,
        "Internal Server Error",
        "this edit was not attempted",
      ],
      [
        "ticket_post_projection_unavailable",
        500,
        "Internal Server Error",
        "The edit transaction succeeded",
      ],
      [
        "ticket_post_projection_unavailable",
        403,
        "Forbidden",
        "The edit transaction succeeded",
      ],
    ] as const
  ) {
    for (
      const legacy of ["", " Reference: 018f813c-f14b-7336-b451-5aa242b18b0c"]
    ) {
      const message = `PRIVATE${legacy}`;
      const payload = {
        error: statusText,
        message,
        diagnostics: [{ code, message, severity: "error" }],
      };
      const result = await loadJson(
        async () => Response.json(payload, { status }),
        "/post",
      );
      assertEquals(result.failure, { status, kind: "diagnostic", code });
      assert(result.error?.includes(stage), "Post failure stage was lost");
      assert(
        !JSON.stringify(result).includes("PRIVATE"),
        "Untrusted text was exposed",
      );
      assert(
        !JSON.stringify(result).includes("018f813c"),
        "Legacy UUID was exposed",
      );
      const denied = await loadJson(
        async () =>
          Response.json({ ...payload, error: "Not Found" }, { status: 404 }),
        "/post",
      );
      assertEquals(denied.failure, { status: 404, kind: "invalid" });
    }
  }
});
