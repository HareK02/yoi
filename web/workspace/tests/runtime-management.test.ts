declare const Deno: {
  test(name: string, fn: () => void | Promise<void>): void;
};

import {
  controlProblem,
  controlProblemResponse,
} from "../src/lib/workspace/failure/runtime-control.test-fixtures.ts";
import {
  loadRuntimeJson,
  RuntimeControlHttpError,
} from "../src/lib/workspace/failure/runtime-control.ts";
import type { RepositoryApiError } from "../src/lib/generated/repository-api.ts";
import type { RuntimeManagementApiError } from "../src/lib/generated/runtime-api.ts";
import {
  createRemoteRuntime,
  parseRuntimeRemovalOperationResponse,
  parseRuntimeTrustConflict,
  parseRuntimeTrustKeyRevealResponse,
  parseWorkspaceRuntimeDetail,
  parseWorkspaceRuntimeList,
  previewRuntimePublicKeyFingerprint,
  removalNotice,
  removeRemoteRuntime,
  revokeRuntimeTrustKey,
  RuntimeManagementAccessDenied,
  RuntimeManagementValidationError,
  RuntimeRegistrationUnresolved,
  RuntimeRemovalError,
  RuntimeRevocationObservationUnavailable,
  RuntimeRevocationUnresolved,
  RuntimeTrustConflictError,
  RuntimeTrustRequestError,
  RuntimeTrustRouteFence,
  updateRemoteRuntime,
} from "../src/lib/workspace/api/runtime-management.ts";

function assert(condition: unknown, message: string): asserts condition {
  if (!condition) throw new Error(message);
}

function assertThrows(operation: () => unknown, expected: string): void {
  try {
    operation();
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    if (message.includes(expected)) return;
    throw new Error(
      `expected error containing ${expected}, received ${message}`,
    );
  }
  throw new Error("expected operation to throw");
}

function runtime() {
  return {
    management: {
      built_in: false,
      config_managed: true,
      removable: false,
      endpoint_configured: true,
      token_ref_configured: false,
      binding: {
        binding_id: "binding-3",
        revoked_at: null,
      },
    },
    runtime_id: "arcadia",
    label: "Arcadia",
    kind: "remote",
    status: "started",
    source: {
      kind: "remote_http",
      status: "active",
      identity_authority: "server_runtime_configuration",
      note: "Configured by Server authority",
    },
    host_ids: ["host-a"],
    worker_creation_available: true,
    os: "linux",
    arch: "x86_64",
    diagnostics: [],
  };
}

function detail() {
  return {
    workspace_id: "workspace-a",
    runtime: runtime(),
    endpoint: "https://runtime.example.test",
    trust_key: {
      status: "active",
      fingerprint: "SHA256:current",
      binding_id: "binding-3",
      created_at: "2026-09-01T12:00:00Z",
      updated_at: "2026-09-01T13:00:00Z",
      revoked_at: null,
    },
    recent_audit: [{
      action: "created",
      actor_account_id: "account-a",
      old_fingerprint: null,
      new_fingerprint: "SHA256:current",
      binding_id: "binding-3",
      at: "2026-09-01T13:00:00Z",
    }],
  };
}

Deno.test("Runtime list and detail parsers return generated Runtime DTO shapes", () => {
  const list = parseWorkspaceRuntimeList({
    workspace_id: "workspace-a",
    limit: 200,
    items: [runtime()],
    source: "workspace-control-plane",
    diagnostics: [],
  });
  assert(
    list.items[0]?.runtime_id === "arcadia",
    "Runtime ID was not preserved",
  );

  assert(
    list.items[0]?.management.binding?.binding_id === "binding-3",
    "binding identity was not preserved",
  );

  const parsed = parseWorkspaceRuntimeDetail(detail());
  assert(
    parsed.trust_key.binding_id === "binding-3",
    "binding identity was not preserved",
  );
  assert(
    parsed.recent_audit[0]?.binding_id === "binding-3",
    "audit binding_id was not normalized",
  );
});

Deno.test("Runtime list parser accepts the built-in Runtime's internal binding", () => {
  const embedded = runtime();
  embedded.runtime_id = "embedded";
  embedded.label = "Embedded Runtime";
  embedded.kind = "embedded";
  embedded.management.built_in = true;
  embedded.management.endpoint_configured = false;
  const binding = embedded.management.binding as Partial<
    typeof embedded.management.binding
  >;
  delete binding.revoked_at;

  const list = parseWorkspaceRuntimeList({
    workspace_id: "workspace-a",
    limit: 200,
    items: [embedded],
    source: "workspace-control-plane",
    diagnostics: [],
  });
  assert(
    list.items[0]?.management.binding?.revoked_at === null,
    "built-in Runtime binding was not preserved",
  );
});

Deno.test("Runtime list accepts migrated remote bindings without Workspace identity metadata", () => {
  const migrated = runtime();
  const binding = migrated.management.binding as Partial<
    typeof migrated.management.binding
  >;
  delete binding.revoked_at;
  const list = parseWorkspaceRuntimeList({
    workspace_id: "workspace-a",
    limit: 200,
    items: [migrated],
    source: "fixture",
    diagnostics: [],
  });
  assert(
    list.items[0]?.management.binding?.binding_id === "binding-3",
    "migrated binding was rejected",
  );
  assert(
    list.items[0]?.management.binding?.revoked_at === null,
    "missing revocation should remain unrevoked",
  );
});

Deno.test("Runtime binding rejects cached approval and copied Workspace identity fields", () => {
  for (
    const field of [
      "state",
      "connection_state",
      "verification",
      "workspace_key_id",
      "workspace_trust_id",
    ]
  ) {
    const payload = detail();
    Object.assign(payload.runtime.management.binding, { [field]: "obsolete" });
    assertThrows(
      () => parseWorkspaceRuntimeDetail(payload),
      "not part of the wire contract",
    );
  }
});

Deno.test("Runtime validators reject unknown object keys and enum variants", () => {
  assertThrows(
    () => parseWorkspaceRuntimeDetail({ ...detail(), head_tree: "stale" }),
    "head_tree is not part",
  );

  const futureSource = structuredClone(detail());
  futureSource.runtime.source.kind = "future_transport";
  assertThrows(
    () => parseWorkspaceRuntimeDetail(futureSource),
    "contains an unknown enum value",
  );

  assertThrows(
    () =>
      parseRuntimeTrustConflict({
        error: "future_conflict",
        message: "conflict",
        current_binding_id: "binding-4",
        current_fingerprint: "SHA256:new",
      }),
    "contains an unknown enum value",
  );
});

Deno.test("Runtime validators reject invalid binding identities and bounded collection overflow", () => {
  const invalidBinding = structuredClone(detail());
  Object.assign(invalidBinding.trust_key, { binding_id: 1 });
  assertThrows(
    () => parseWorkspaceRuntimeDetail(invalidBinding),
    "must be a string",
  );

  const tooMuchAudit = structuredClone(detail());
  tooMuchAudit.recent_audit = Array.from(
    { length: 21 },
    () => structuredClone(detail().recent_audit[0]),
  );
  assertThrows(
    () => parseWorkspaceRuntimeDetail(tooMuchAudit),
    "must contain at most 20 items",
  );

  const tooManyItems = Array.from({ length: 201 }, () => runtime());
  assertThrows(
    () =>
      parseWorkspaceRuntimeList({
        workspace_id: "workspace-a",
        limit: 200,
        items: tooManyItems,
        source: "workspace-control-plane",
        diagnostics: [],
      }),
    "must contain at most 200 items",
  );
});

Deno.test("Runtime detail rejects unbounded strings and incoherent trust state", () => {
  assertThrows(
    () =>
      parseRuntimeTrustKeyRevealResponse({
        public_key: "x".repeat(16 * 1024 + 1),
      }),
    "must be at most 16384 UTF-8 bytes",
  );

  const activeWithoutFingerprint = structuredClone(detail()) as Record<
    string,
    unknown
  >;
  (activeWithoutFingerprint.trust_key as Record<string, unknown>).fingerprint =
    null;
  assertThrows(
    () => parseWorkspaceRuntimeDetail(activeWithoutFingerprint),
    "must include fingerprint",
  );
});

Deno.test("mismatched revoke fingerprint never sends a request", async () => {
  let requests = 0;
  const fetchImpl: typeof fetch = () => {
    requests += 1;
    return Promise.reject(new Error("request must not be sent"));
  };
  let rejected = false;
  try {
    await revokeRuntimeTrustKey(
      "workspace-a",
      "runtime-a",
      { expected_binding_id: "binding-3" },
      "sha256:current",
      "sha256:different",
      fetchImpl,
    );
  } catch (error) {
    rejected = error instanceof Error &&
      error.message.includes("current fingerprint exactly");
  }
  assert(rejected, "mismatched fingerprint should be rejected locally");
  assert(requests === 0, "mismatched fingerprint sent a revoke request");
});

Deno.test("Runtime metadata update never sends public key authority", async () => {
  let requestedUrl = "";
  let requestedMethod = "";
  let requestedBody: unknown = null;
  const fetchImpl = ((input: string | URL | Request, init?: RequestInit) => {
    requestedUrl = String(input);
    requestedMethod = init?.method ?? "GET";
    requestedBody = JSON.parse(String(init?.body));
    return Promise.resolve(Response.json(detail()));
  }) as typeof fetch;

  await updateRemoteRuntime(
    "workspace-a",
    "arcadia",
    {
      display_name: "Updated Runtime",
      endpoint: "https://runtime.example.test/v2",
    },
    fetchImpl,
  );

  assert(
    requestedUrl === "/api/w/workspace-a/runtimes/arcadia",
    `unexpected update URL: ${requestedUrl}`,
  );
  assert(requestedMethod === "POST", "Runtime update must use POST");
  assert(
    JSON.stringify(requestedBody) ===
      JSON.stringify({
        display_name: "Updated Runtime",
        endpoint: "https://runtime.example.test/v2",
      }),
    `unexpected update body: ${JSON.stringify(requestedBody)}`,
  );
  const body = requestedBody as Record<string, unknown>;
  assert(!("public_bundle" in body), "metadata update sent public_bundle");
  assert(!("public_key" in body), "metadata update sent public_key");
});

Deno.test("Runtime removal accepts only a verified direct result and bounds errors", async () => {
  const success = {
    operation_id: "original",
    workspace_id: "workspace-a",
    runtime_id: "runtime-a",
    state: "succeeded",
    binding_removed: true,
    runtime_registration_removed: true,
    created_at: "2026-01-01T00:00:00Z",
    updated_at: "2026-01-01T00:00:01Z",
    completed_at: "2026-01-01T00:00:01Z",
  };
  const json = (body: BodyInit) =>
    new Response(body, { headers: { "content-type": "application/json" } });
  const broken = new ReadableStream<Uint8Array>({
    start(controller) {
      controller.enqueue(new TextEncoder().encode(JSON.stringify(success)));
    },
    pull(controller) {
      controller.error(new Error("PRIVATE"));
    },
  });
  const conflict = { error: "Conflict", message: "PRIVATE", diagnostics: [] };
  const stale = { ...conflict, error: "stale_binding" };
  const preflight =
    "Runtime binding conflict: runtime_removal_active_worker_blocked";
  const blocked = {
    code: "runtime_removal_active_worker_blocked",
    severity: "error",
    message: "PRIVATE",
  };
  for (
    const [expected, response] of [
      ["transport", null],
      ["stream", json(broken)],
      ["encoding", json(new Uint8Array([255]))],
      ["size", json(" ".repeat(512 * 1024) + JSON.stringify(success))],
      ["json", json("{PRIVATE")],
      [
        "json",
        json(
          '{"operation\\u005fid":"PRIVATE",' + JSON.stringify(success).slice(1),
        ),
      ],
      ["format", new Response(JSON.stringify(success))],
      ["status", Response.json(success, { status: 202 })],
      ["rejected", Response.json(conflict, { status: 409 })],
      [
        "active_workers",
        Response.json({ ...conflict, message: preflight }, { status: 409 }),
      ],
      [
        "rejected",
        Response.json({ ...conflict, message: preflight + " PRIVATE" }, {
          status: 409,
        }),
      ],
      [
        "rejected",
        Response.json(
          { ...conflict, error: "Bad Request", message: preflight },
          { status: 400 },
        ),
      ],
      ["stale_binding", Response.json(stale, { status: 409 })],
      ["format", Response.json(stale, { status: 400 })],
      [
        "format",
        Response.json({ ...stale, diagnostics: [blocked] }, { status: 409 }),
      ],
      [
        "format",
        Response.json({ ...stale, error: "unknown" }, { status: 409 }),
      ],
      [
        "active_workers",
        Response.json({ ...conflict, diagnostics: [blocked] }, { status: 409 }),
      ],
      [
        "format",
        Response.json({
          ...conflict,
          diagnostics: [{ ...blocked, severity: "invalid" }],
        }, { status: 409 }),
      ],
      [
        "format",
        Response.json({
          ...conflict,
          diagnostics: [{ ...blocked, code: "other" }],
        }, { status: 409 }),
      ],
      [
        "format",
        Response.json({ ...conflict, private: "PRIVATE" }, { status: 409 }),
      ],
      ["format", Response.json(conflict, { status: 403 })],
      ["status", Response.json(conflict, { status: 500 })],
      ...["operation_id", "workspace_id", "runtime_id"].map((key) =>
        ["mismatch", Response.json({ ...success, [key]: "PRIVATE" })] as const
      ),
      ...[
        { binding_removed: false },
        { runtime_registration_removed: null },
        { completed_at: null },
        { created_at: "invalid" },
        { created_at: "2026-01-31T24:00:00Z" },
        { created_at: "2026-01-31T10:00:00+24:00" },
        {
          updated_at: "2026-02-31T00:00:01+00:00",
          completed_at: "2026-02-31T00:00:01+00:00",
        },
        { state: "cleanup_pending" },
        { failure_category: "PRIVATE" },
        { expected_binding_id: "PRIVATE" },
      ].map((change) =>
        ["format", Response.json({ ...success, ...change })] as const
      ),
    ] as const
  ) {
    let calls = 0;
    try {
      await removeRemoteRuntime("workspace-a", "runtime-a", {
        operation_id: "original",
        expected_binding_id: "binding-4",
      }, (_input, init) => {
        calls++;
        assert(init?.redirect === "error", "redirect replay");
        return response
          ? Promise.resolve(response)
          : Promise.reject(new Error("PRIVATE"));
      });
      throw new Error("accepted " + expected);
    } catch (error) {
      assert(
        error instanceof RuntimeRemovalError && error.issue === expected &&
          error.status === response?.status,
        `expected ${expected}, got ${String(error)}`,
      );
      assert(
        !removalNotice(error).includes("PRIVATE") && calls === 1,
        "leaked details or retried",
      );
    }
  }
});

Deno.test("Runtime removal uses the Workspace-scoped operation route", async () => {
  let requestedUrl = "";
  let requestedMethod = "";
  let requestedBody: unknown = null;
  const fetchImpl = ((input: string | URL | Request, init?: RequestInit) => {
    requestedUrl = String(input);
    requestedMethod = init?.method ?? "GET";
    requestedBody = JSON.parse(String(init?.body));
    return Promise.resolve(Response.json({
      operation_id: "remove-runtime-a",
      workspace_id: "workspace a",
      runtime_id: "runtime/a",
      state: "succeeded",
      binding_removed: true,
      runtime_registration_removed: true,
      created_at: "2026-01-01T00:00:00Z",
      updated_at: "2026-01-01T00:00:01Z",
      completed_at: "2026-01-01T00:00:01Z",
    }));
  }) as typeof fetch;

  const operation = await removeRemoteRuntime(
    "workspace a",
    "runtime/a",
    { operation_id: "remove-runtime-a", expected_binding_id: "binding-7" },
    fetchImpl,
  );

  assert(
    requestedUrl === "/api/w/workspace%20a/runtimes/runtime%2Fa",
    `unexpected removal URL: ${requestedUrl}`,
  );
  assert(requestedMethod === "DELETE", "Runtime removal must use DELETE");
  assert(
    JSON.stringify(requestedBody) === JSON.stringify({
      operation_id: "remove-runtime-a",
      expected_binding_id: "binding-7",
    }),
    "Runtime removal request body drifted",
  );
  assert(operation.state === "succeeded", "Runtime removal did not complete");

  assertThrows(
    () =>
      parseRuntimeRemovalOperationResponse({
        ...operation,
        unknown: "rejected",
      }),
    "not part of the wire contract",
  );
});

Deno.test("Runtime route fence rejects a delayed reveal from the prior Runtime", async () => {
  const fence = new RuntimeTrustRouteFence();
  fence.enter("runtime-a");
  const operation = fence.capture("runtime-a");
  let renderedKey: string | null = null;
  let resolveReveal!: (key: string) => void;
  const delayedReveal = new Promise<string>((resolve) => {
    resolveReveal = resolve;
  }).then((key) => {
    if (fence.isCurrent(operation, "runtime-b")) renderedKey = key;
  });

  fence.enter("runtime-b");
  resolveReveal("runtime-a-public-key");
  await delayedReveal;
  assert(
    renderedKey === null,
    "Runtime A key rendered after navigating to Runtime B",
  );
});

Deno.test("Runtime public key preview matches the Server fingerprint contract", async () => {
  const fingerprint = await previewRuntimePublicKeyFingerprint(
    "yoi-ed25519-pub:v1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
  );
  assert(
    fingerprint ===
      "sha256:66687aadf862bd776c8fc18b8e9f8e20089714856ee233b3902a591d0d5f2925",
    "fingerprint preview drifted from the Server SHA-256 contract",
  );
});

Deno.test("Runtime registration sends only Runtime connection data without Workspace identity copies", async () => {
  const request = {
    public_bundle: { identity_id: "arcadia", public_key: "test-key" },
    endpoint: "https://runtime.example",
  };
  let body: unknown;
  await createRemoteRuntime(
    "workspace-a",
    request,
    ((_input: string | URL | Request, init?: RequestInit) => {
      body = JSON.parse(String(init?.body));
      return Promise.resolve(Response.json(runtime()));
    }) as typeof fetch,
  );
  assert(
    JSON.stringify(body) === JSON.stringify(request),
    "registration copied Workspace identity or approval fields",
  );
});

Deno.test("Runtime trust replacement recognizes RepositoryApiError conflicts without retrying", async () => {
  for (const errorKind of ["stale_binding", "fingerprint_in_use"] as const) {
    for (
      const diagnostics of [undefined, [], [{
        code: errorKind,
        severity: "error" as const,
        message: "Reload Workspace trust before retrying.",
      }]]
    ) {
      const request = {
        public_bundle: {
          identity_id: "runtime-a",
          public_key: "yoi-ed25519-pub:v1:test",
        },
        display_name: null,
        endpoint: "https://runtime.example",
        expected_binding_id: "observed-binding-id",
      };
      const conflict: RepositoryApiError = {
        error: errorKind,
        message: "Reload the authoritative Runtime trust.",
        ...(diagnostics === undefined ? {} : { diagnostics }),
      };
      let calls = 0;
      const fetchImpl = ((input: RequestInfo | URL, init?: RequestInit) => {
        calls++;
        assert(
          String(input) === "/api/w/workspace-a/runtimes",
          "wrong trust route",
        );
        assert(
          init?.body === JSON.stringify(request),
          "observed binding ID changed",
        );
        return Promise.resolve(Response.json(conflict, { status: 409 }));
      }) as typeof fetch;
      try {
        await createRemoteRuntime("workspace-a", request, fetchImpl);
        throw new Error("expected trust replacement to reject");
      } catch (error) {
        assert(
          error instanceof RuntimeTrustConflictError,
          `binding conflict was hidden: ${String(error)}`,
        );
        assert(
          !error.message.includes(conflict.message) &&
            error.message.includes(
              errorKind === "stale_binding"
                ? "binding changed"
                : "fingerprint is already in use",
            ) &&
            JSON.stringify(error.conflict) === JSON.stringify(conflict),
          "RepositoryApiError conflict was changed",
        );
      }
      assert(calls === 1, "trust replacement was retried");
    }
  }
});

Deno.test("Runtime revoke preserves typed conflict binding identities and diagnostics", async () => {
  const conflict: RuntimeManagementApiError = {
    error: "stale_binding",
    message: "Reload the authoritative Runtime trust.",
    current_binding_id: "current-binding-id",
    current_fingerprint: "sha256:current-key",
    diagnostics: [],
  };
  try {
    await revokeRuntimeTrustKey(
      "workspace-a",
      "runtime-a",
      { expected_binding_id: "observed-binding-id" },
      "sha256:observed-key",
      "sha256:observed-key",
      () => Promise.resolve(Response.json(conflict, { status: 409 })),
    );
    throw new Error("expected revoke to reject");
  } catch (error) {
    assert(
      error instanceof RuntimeTrustConflictError,
      "revoke conflict was hidden",
    );
    assert(
      JSON.stringify(error.conflict) === JSON.stringify(conflict),
      "typed revoke conflict identity was changed",
    );
  }
});

Deno.test("Runtime create surfaces other RepositoryApiError 409 messages as request errors", async () => {
  for (
    const diagnostics of [undefined, [], [{
      code: "runtime_binding_replacement_blocked",
      severity: "error" as const,
      message: "An active Worker occupies this Runtime.",
    }]]
  ) {
    const payload: RepositoryApiError = {
      error: "conflict",
      message: "Runtime binding replacement is blocked by an active Worker.",
      ...(diagnostics === undefined ? {} : { diagnostics }),
    };
    let calls = 0;
    try {
      await createRemoteRuntime("workspace-a", {
        public_bundle: { identity_id: "runtime-a", public_key: "test-key" },
        endpoint: "https://runtime.example",
      }, () => {
        calls++;
        return Promise.resolve(Response.json(payload, { status: 409 }));
      });
      throw new Error("expected occupancy conflict to reject");
    } catch (error) {
      assert(
        error instanceof RuntimeTrustRequestError,
        "occupancy error was misclassified",
      );
      assert(error.message === payload.message, "occupancy message was hidden");
    }
    assert(calls === 1, "occupancy conflict was retried");
  }
});

Deno.test("Runtime create bounds legitimate RepositoryApiError 409 messages", async () => {
  const message = "Runtime is occupied. ".repeat(30);
  try {
    await createRemoteRuntime("workspace-a", {
      public_bundle: { identity_id: "runtime-a", public_key: "test-key" },
      endpoint: "https://runtime.example",
    }, () =>
      Promise.resolve(Response.json(
        {
          error: "conflict",
          message,
        } satisfies RepositoryApiError,
        { status: 409 },
      )));
    throw new Error("expected occupancy conflict to reject");
  } catch (error) {
    assert(
      error instanceof RuntimeTrustRequestError,
      "occupancy error was misclassified",
    );
    assert(
      error.message === message.slice(0, 256),
      "bounded backend message was lost",
    );
  }
});

Deno.test("Runtime create rejects malformed RepositoryApiError conflicts without exposing their message", async () => {
  const validDiagnostic = {
    code: "conflict",
    severity: "error",
    message: "detail",
  };
  for (const errorKind of ["stale_binding", "fingerprint_in_use", "conflict"]) {
    const valid = {
      error: errorKind,
      message: "Do not expose malformed payload text",
    };
    for (
      const payload of [
        { ...valid, unexpected_field: true },
        { ...valid, current_binding_id: "not-in-creation-contract" },
        { ...valid, current_fingerprint: "not-in-creation-contract" },
        { ...valid, error: 409 },
        { ...valid, error: "" },
        { ...valid, error: "x".repeat(257) },
        { error: errorKind },
        { ...valid, message: null },
        { ...valid, message: "" },
        { ...valid, message: "é".repeat(513) },
        { ...valid, diagnostics: null },
        { ...valid, diagnostics: {} },
        { ...valid, diagnostics: Array(65).fill(validDiagnostic) },
        {
          ...valid,
          diagnostics: [{ ...validDiagnostic, severity: "unknown" }],
        },
        { ...valid, diagnostics: [{ ...validDiagnostic, code: 1 }] },
        { ...valid, diagnostics: [{ ...validDiagnostic, extra: true }] },
        {
          ...valid,
          diagnostics: [{ ...validDiagnostic, message: "x".repeat(2049) }],
        },
      ]
    ) {
      try {
        await createRemoteRuntime("workspace-a", {
          public_bundle: { identity_id: "runtime-a", public_key: "test-key" },
          endpoint: "https://runtime.example",
          expected_binding_id: "observed-binding-id",
        }, () => Promise.resolve(Response.json(payload, { status: 409 })));
        throw new Error("expected malformed conflict to reject");
      } catch (error) {
        assert(
          error instanceof RuntimeTrustRequestError &&
            error.message === "Runtime trust conflict response was invalid",
          `malformed conflict did not fail closed: ${JSON.stringify(payload)}`,
        );
      }
    }
  }
});

Deno.test("Runtime create surfaces bounded Settings error details", async () => {
  const fetchImpl = (() =>
    Promise.resolve(
      new Response(
        JSON.stringify({
          error: "remote_runtime_endpoint_not_allowed",
          details: "Runtime endpoint must use public https egress",
        }),
        { status: 400, headers: { "content-type": "application/json" } },
      ),
    )) as typeof fetch;

  try {
    await createRemoteRuntime(
      "workspace-a",
      {
        public_bundle: {
          identity_id: "runtime-a",
          public_key: "yoi-ed25519-pub:v1:test",
        },
        display_name: null,
        endpoint: "https://runtime.example",
        expected_binding_id: null,
      },
      fetchImpl,
    );
    throw new Error("expected create to reject");
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    assert(
      message === "Runtime endpoint must use public https egress",
      `unexpected create error: ${message}`,
    );
  }
});

Deno.test("Runtime management GET and mutation share primary typed HTTP failures instead of legacy conflict decoding", async () => {
  const explanation = "The operation was rejected by its Runtime owner.";
  const fetchFn = (() =>
    Promise.resolve(
      controlProblemResponse(
        controlProblem("execution_rejected", explanation),
      ),
    )) as typeof fetch;
  const loaded = await loadRuntimeJson(
    fetchFn,
    "/api/w/workspace-a/runtimes",
    undefined,
    parseWorkspaceRuntimeList,
  );
  assert(
    loaded.data === null && loaded.status === 409 &&
      loaded.error === explanation,
    "GET lost public primary cause",
  );
  for (
    const mutate of [
      () =>
        createRemoteRuntime("workspace-a", {
          public_bundle: {
            identity_id: "arcadia",
            public_key: "synthetic-key",
          },
          endpoint: "https://example.test",
        }, fetchFn),
      () =>
        updateRemoteRuntime("workspace-a", "arcadia", {
          endpoint: "https://example.test",
        }, fetchFn),
      () =>
        removeRemoteRuntime("workspace-a", "arcadia", {
          expected_binding_id: "binding-3",
          operation_id: "same-operation",
        }, fetchFn),
      () =>
        revokeRuntimeTrustKey(
          "workspace-a",
          "arcadia",
          { expected_binding_id: "binding-3" },
          "fingerprint",
          "fingerprint",
          fetchFn,
        ),
    ]
  ) {
    try {
      await mutate();
      throw new Error("must reject");
    } catch (error) {
      assert(
        error instanceof RuntimeControlHttpError,
        "typed error fell into legacy trust conflict",
      );
      assert(
        error.message === explanation && error.receipt.kind === "problem",
        "primary cause lost",
      );
    }
  }
});

Deno.test("Runtime management generic diagnostics cannot carry a primary control cause", () => {
  const payload = detail();
  Object.assign(payload.runtime, {
    diagnostics: [{
      code: "not-a-cause",
      severity: "info",
      message: "Supplement only",
      control: "authorization_failed",
    }],
  });
  assertThrows(
    () => parseWorkspaceRuntimeDetail(payload),
    "is not part of the wire contract",
  );
});

Deno.test("Runtime revoke recognizes only its typed confirmed outcome without reading or resending", async () => {
  for (
    const [status, body, confirmed] of [
      [500, {
        error: "runtime_revocation_confirmed_observation_unavailable",
        message: "PRIVATE",
      }, true],
      [403, {
        error: "runtime_revocation_confirmed_observation_unavailable",
        message: "Forbidden",
      }, false],
      [500, {
        error: "Internal Server Error",
        message: "Workspace trust was revoked",
      }, false],
      [
        500,
        { error: "runtime_revocation_confirmed_observation_unavailable" },
        false,
      ],
    ] as const
  ) {
    const methods: string[] = [];
    const fingerprint = "SHA256:current";
    let caught: unknown;
    try {
      await revokeRuntimeTrustKey(
        "workspace-fixture",
        "runtime-fixture",
        { expected_binding_id: "binding-fixture" },
        fingerprint,
        fingerprint,
        (_input, init) => {
          methods.push(init?.method ?? "GET");
          return Promise.resolve(Response.json(body, { status }));
        },
      );
    } catch (cause) {
      caught = cause;
    }
    assert(
      caught instanceof Error,
      "an unobservable detail must not be fabricated",
    );
    assert(
      (caught instanceof RuntimeRevocationObservationUnavailable) === confirmed,
      "closed confirmed-revocation outcome",
    );
    if (confirmed) {
      assert(
        !caught.message.includes("PRIVATE"),
        "use a bounded local explanation",
      );
    }
    assert(methods.join() === "DELETE", "one revoke and no extra reads");
  }
});

Deno.test("Runtime create separates saved follow-up failures from an unknown result without resending", async () => {
  const fixtures = [
    [
      500,
      "runtime_registration_saved_local_registration_failed",
      "local_registration_failed",
    ],
    [
      500,
      "runtime_registration_saved_observation_unavailable",
      "observation_unavailable",
    ],
    [502, "runtime_registration_saved_observation_unavailable", "unknown"],
    [500, "internal", "unknown"],
    [200, "malformed-success-body", "unknown"],
    [0, "response lost", "unknown"],
  ] as const;
  for (const [status, code, outcome] of fixtures) {
    const methods: string[] = [];
    try {
      await createRemoteRuntime("fixture", {
        public_bundle: { identity_id: "synthetic", public_key: "synthetic" },
        endpoint: "https://runtime.example.test",
      }, (_input, init) => {
        methods.push(init?.method ?? "GET");
        if (!status) return Promise.reject(new TypeError("private fixture"));
        return Promise.resolve(
          Response.json({ error: code, message: "private fixture" }, {
            status,
          }),
        );
      });
      throw new Error("No successful current observation should be returned");
    } catch (cause) {
      assert(
        cause instanceof RuntimeRegistrationUnresolved &&
          cause.outcome === outcome,
        "closed registration result",
      );
      assert(
        !cause.message.includes("private fixture"),
        "use local bounded copy",
      );
    }
    assert(methods.join() === "POST", "one POST, no extra reads");
  }
});

Deno.test("Runtime create retains validated 5xx control causes but not malformed 5xx evidence", async () => {
  const explanation = "Public Runtime failure explanation.";
  for (
    const [cause, status, category] of [["execution_failed", 500, "internal"], [
      "connection_failed",
      502,
      "dependency",
    ]] as const
  ) {
    const request = {
      public_bundle: { identity_id: "arcadia", public_key: "synthetic" },
      endpoint: "https://example.test",
    };
    const problem = controlProblem(cause, explanation, status);
    problem.yoi_failure.category = category;
    for (const valid of [true, false]) {
      let calls = 0;
      let outcome: unknown;
      try {
        await createRemoteRuntime("workspace-a", request, (_input, init) => {
          calls++;
          assert(
            init?.method === "POST",
            "registration should not initiate a follow-up read",
          );
          return Promise.resolve(
            valid ? controlProblemResponse(problem) : new Response("{", {
              status,
              headers: { "content-type": "application/problem+json" },
            }),
          );
        });
      } catch (error) {
        outcome = error;
      }
      if (valid) {
        assert(
          outcome instanceof RuntimeControlHttpError &&
            outcome.status === status &&
            outcome.message === explanation &&
            outcome.receipt.kind === "problem",
          `formal ${status} cause was lost`,
        );
      } else {
        assert(
          outcome instanceof RuntimeRegistrationUnresolved &&
            outcome.outcome === "unknown",
          `malformed ${status} response must not establish a result`,
        );
      }
      assert(calls === 1, "registration was retried");
    }
  }
});

Deno.test("Runtime create requires a current active binding for the requested Runtime", async () => {
  const request = {
    public_bundle: { identity_id: "arcadia", public_key: "synthetic" },
    endpoint: "https://example.test",
  };
  const item = runtime();
  const { binding: _binding, ...unbound } = item.management;
  for (
    const reply of [
      { ...item, management: unbound },
      {
        ...item,
        management: {
          ...item.management,
          binding: {
            binding_id: "binding-3",
            revoked_at: "2026-09-01T14:00:00Z",
          },
        },
      },
      { ...item, runtime_id: "another-runtime" },
    ]
  ) {
    let error: unknown;
    try {
      await createRemoteRuntime(
        "workspace-a",
        request,
        () => Promise.resolve(Response.json(reply)),
      );
    } catch (cause) {
      error = cause;
    }
    assert(
      error instanceof RuntimeRegistrationUnresolved &&
        error.outcome === "unknown",
      "contradictory projection was accepted as the result of registration",
    );
  }
});

Deno.test("Runtime revoke separates matching revoked observation from contradictory details and transport loss", async () => {
  const previous = detail();
  const revokedAt = "2026-09-01T14:00:00Z";
  const binding = { binding_id: "binding-revoked", revoked_at: revokedAt };
  const key = {
    ...previous.trust_key,
    ...binding,
    status: "revoked",
    updated_at: revokedAt,
  };
  const project = (summary: typeof binding) => ({
    ...previous.runtime,
    management: { ...previous.runtime.management, binding: summary },
  });
  const revoked = { ...previous, trust_key: key, runtime: project(binding) };
  for (
    const [reply, ok] of [
      [revoked, true],
      [previous, false],
      [{ ...revoked, trust_key: { ...key, fingerprint: "other-key" } }, false],
      [{ ...revoked, trust_key: { ...key, binding_id: "previous" } }, false],
      [{ ...revoked, workspace_id: "other-workspace" }, false],
      [{
        ...revoked,
        trust_key: { ...key, binding_id: "binding-3" },
        runtime: project({ ...binding, binding_id: "binding-3" }),
      }, false],
      [{
        ...previous,
        trust_key: { ...previous.trust_key, binding_id: "successor" },
        runtime: {
          ...previous.runtime,
          management: {
            ...previous.runtime.management,
            binding: { binding_id: "successor", revoked_at: null },
          },
        },
      }, false],
      [null, false],
    ] as const
  ) {
    let calls = 0;
    try {
      const received = await revokeRuntimeTrustKey(
        "workspace-a",
        "arcadia",
        { expected_binding_id: "binding-3" },
        key.fingerprint,
        key.fingerprint,
        (_input, init) => {
          calls++;
          assert(
            init?.method === "DELETE" &&
              init?.body ===
                JSON.stringify({ expected_binding_id: "binding-3" }),
            "revoke request changed",
          );
          return reply === null
            ? Promise.reject(new TypeError("response lost"))
            : Promise.resolve(Response.json(reply));
        },
      );
      assert(
        ok && received.trust_key.binding_id === binding.binding_id,
        "non-matching detail reported success",
      );
    } catch (error) {
      assert(
        !ok && error instanceof RuntimeRevocationUnresolved,
        "outcome was not classified correctly",
      );
    }
    assert(calls === 1, "revoke was retried or followed by a read");
  }
});

Deno.test("Runtime settings POST and DELETE fence access based on status before reading the response body", async () => {
  const workspace = "workspace-a";
  const identity = "arcadia";
  const request = {
    public_bundle: { identity_id: identity, public_key: "synthetic" },
    endpoint: "https://example.test",
  };
  for (const status of [401, 403] as const) {
    let reads = 0;
    const stream = () =>
      new ReadableStream<Uint8Array>({
        pull() {
          reads += 1;
        },
      }, { highWaterMark: 0 });
    for (
      const perform of [
        (fetcher: typeof fetch) =>
          createRemoteRuntime(workspace, request, fetcher),
        (fetcher: typeof fetch) =>
          updateRemoteRuntime(workspace, identity, {
            display_name: "Synthetic",
            endpoint: "https://example.test",
          }, fetcher),
        (fetcher: typeof fetch) =>
          revokeRuntimeTrustKey(
            workspace,
            identity,
            { expected_binding_id: "binding-3" },
            "key",
            "key",
            fetcher,
          ),
      ]
    ) {
      let outcome: unknown;
      try {
        await perform(() =>
          Promise.resolve(new Response(stream(), { status }))
        );
      } catch (error) {
        outcome = error;
      }
      assert(
        outcome instanceof RuntimeManagementAccessDenied &&
          outcome.status === status,
        "management denial was not classified from its status",
      );
    }
    assert(reads === 0, "a denial body was read");
  }
});

Deno.test("Runtime create never submits a non-canonical public identity", async () => {
  for (
    const identity_id of [
      "",
      " arcadia",
      "arcadia ",
      "arcadia\n",
      "\u00a0arcadia\u00a0",
      "\u0085arcadia",
      "arca\u0085dia",
      "arcadia\u0085",
      "arcadia/other",
      "arcadia-é",
      "a".repeat(97),
    ]
  ) {
    let sends = 0;
    let outcome: unknown;
    try {
      await createRemoteRuntime("workspace-a", {
        public_bundle: { identity_id, public_key: "synthetic" },
        endpoint: "https://example.test",
      }, () => {
        sends += 1;
        return Promise.resolve(Response.json(runtime()));
      });
    } catch (error) {
      outcome = error;
    }
    assert(
      outcome instanceof RuntimeManagementValidationError,
      "a non-canonical identity was not rejected locally",
    );
    assert(sends === 0, "a non-canonical identity was submitted");
  }
});

Deno.test("Runtime create preserves canonical identities on the wire and on return", async () => {
  for (const identity_id of ["arcadia", "A0._-".padEnd(96, "a")]) {
    let sends = 0;
    const saved = await createRemoteRuntime("workspace-a", {
      public_bundle: { identity_id, public_key: "synthetic" },
      endpoint: "https://example.test",
    }, (_url, init) => {
      sends += 1;
      const input = JSON.parse(String(init?.body));
      assert(input.public_bundle.identity_id === identity_id, "ID was changed");
      return Promise.resolve(Response.json({
        ...runtime(),
        runtime_id: identity_id,
      }, { status: 201 }));
    });
    assert(sends === 1, "expected exactly one registration request");
    assert(saved.runtime_id === identity_id, "canonical receipt was not kept");
  }
});

Deno.test("Runtime revoke keeps a trusted 502 cause separate from the unknown durable change", async () => {
  const publicCause = "The Runtime endpoint could not be reached.";
  const problem = controlProblem("connection_failed", publicCause, 502);
  problem.yoi_failure.category = "dependency";
  for (const valid of [true, false]) {
    let outcome: unknown;
    try {
      await revokeRuntimeTrustKey(
        "workspace-a",
        "arcadia",
        { expected_binding_id: "binding-3" },
        "key",
        "key",
        () =>
          Promise.resolve(
            valid ? controlProblemResponse(problem) : new Response("{", {
              status: 502,
              headers: { "content-type": "application/problem+json" },
            }),
          ),
      );
    } catch (error) {
      outcome = error;
    }
    assert(
      outcome instanceof RuntimeRevocationUnresolved &&
        outcome.message.includes("outcome is unknown") &&
        outcome.message.includes(publicCause) === valid,
      "trusted cause and durable result were conflated",
    );
  }
});
