declare const Deno: {
  test(name: string, fn: () => Promise<void> | void): void;
};

function assertEquals(actual: unknown, expected: unknown): void {
  const actualJson = JSON.stringify(actual);
  const expectedJson = JSON.stringify(expected);
  if (actualJson !== expectedJson) {
    throw new Error(`Expected ${expectedJson}, received ${actualJson}`);
  }
}

function assertThrows(
  operation: () => unknown,
  errorClass: typeof Error,
  message: string,
): void {
  try {
    operation();
  } catch (error) {
    if (!(error instanceof errorClass) || !error.message.includes(message)) {
      throw error;
    }
    return;
  }
  throw new Error(`Expected operation to throw ${errorClass.name}: ${message}`);
}

import {
  parseBrowserCreateWorkerResponse,
  parseBrowserWorkspaceOrchestratorResponse,
  parseCreateWorkspaceWorkerRequest,
  parseWorkerLaunchOptionsResponse,
  parseWorkerLaunchWorkerSummary,
  parseWorkerSummary,
} from "./workers.ts";
import { loadJson } from "./http.ts";

const worker = {
  runtime_id: "runtime-a",
  worker_id: "worker-a",
  host_id: "host-a",
  display_name: "Worker A",
  label: "worker-a",
  profile: "builtin:coder",
  singleton_key: null,
  tags: [],
  workspace: {
    visibility: "workspace",
    identity: "workspace-a",
    workspace_id: "workspace-a",
  },
  state: "idle",
  last_seen_at: null,
  pinned: false,
  retention_state: "active",
  implementation: {
    kind: "runtime",
    display_hint: "Runtime Worker",
  },
  diagnostics: [],
};

Deno.test("Worker summaries omit the removed management capabilities field", () => {
  const summary = { ...worker, resource_key: "W-1", availability: "observed" };
  assertEquals("capabilities" in parseWorkerSummary(summary), false);
  assertThrows(
    () => parseWorkerSummary({ ...summary, capabilities: {} }),
    Error,
    "unknown field capabilities",
  );
  const created = parseBrowserCreateWorkerResponse({
    workspace_id: "workspace-a",
    runtime_id: "runtime-a",
    worker_id: "worker-a",
    console_href: "/w/workspace-a/workers/W-1/console",
    worker,
    diagnostics: [],
  });
  assertEquals("capabilities" in created.worker, false);
});

Deno.test("Worker API parsers preserve lifecycle independently of catalog status", () => {
  for (
    const lifecycle of [
      "not_started",
      "awaiting_restore",
      "active",
      "stopped",
      "creating",
      "restoring",
      "stopping",
      "recovery_required",
    ]
  ) {
    const summary = parseWorkerSummary({
      ...worker,
      resource_key: "W-1",
      availability: "observed",
      state: "running",
      lifecycle,
    });
    assertEquals(summary.lifecycle, lifecycle);
    assertEquals(summary.state, "running");
    assertEquals(parseWorkerLaunchWorkerSummary({ ...worker, lifecycle }).lifecycle, lifecycle);
  }
  for (const availability of ["observed", "unavailable"]) {
    for (const state of ["running", "stopped"]) {
      for (const lifecycle of [undefined, null]) {
        const parsed = parseWorkerSummary({
          ...worker,
          resource_key: "W-1",
          availability,
          state,
          ...(lifecycle === undefined ? {} : { lifecycle }),
        });
        assertEquals(parsed.lifecycle, lifecycle);
        assertEquals(parsed.state, state);
        assertEquals(
          parseWorkerLaunchWorkerSummary({
            ...worker,
            state,
            ...(lifecycle === undefined ? {} : { lifecycle }),
          }).lifecycle,
          lifecycle,
        );
      }
    }
  }
  for (const lifecycle of ["running", "unknown", 0, {}]) {
    assertThrows(
      () =>
        parseWorkerSummary({
          ...worker,
          resource_key: "W-1",
          availability: "observed",
          lifecycle,
        }),
      Error,
      "lifecycle is invalid",
    );
    assertThrows(
      () => parseWorkerLaunchWorkerSummary({ ...worker, lifecycle }),
      Error,
      "lifecycle is invalid",
    );
  }
});

Deno.test("Worker summary parser enforces observation freshness", () => {
  const unavailable = {
    ...worker,
    resource_key: "W-1",
    availability: "unavailable",
    state: "unavailable",
  };
  const parsed = parseWorkerSummary(unavailable);
  assertEquals(parsed.availability, "unavailable");
  assertEquals(parsed.worker_state, undefined);

  assertThrows(
    () =>
      parseWorkerSummary({
        ...unavailable,
        worker_state: {
          state_sequence: 0, last_command_id: 0,
          state: { kind: "idle" },
        },
      }),
    Error,
    "worker_state must be absent",
  );

  const observedStopped = parseWorkerSummary({
    ...unavailable,
    availability: "observed",
    state: "stopped",
  });
  assertEquals(observedStopped.availability, "observed");
  assertEquals(observedStopped.state, "stopped");
});

const workerStates = [
  { kind: "idle" },
  { kind: "busy", state: { kind: "run", state: "running" } },
  { kind: "busy", state: { kind: "run", state: "pausing" } },
  { kind: "busy", state: { kind: "run", state: "paused" } },
  { kind: "busy", state: { kind: "run", state: "cancelling" } },
  { kind: "busy", state: { kind: "maintenance", state: "compacting" } },
] as const;

Deno.test("Worker summary parser preserves the optional submission completion fence in every state", () => {
  for (const state of workerStates) {
    for (
      const completion of [
        {},
        { last_finished_submission_request_id: null },
        { last_finished_submission_request_id: "completed-submit" },
      ]
    ) {
      const snapshot = {
        state_sequence: 0, last_command_id: 7, ...completion,
        flow: { kind: "none" }, state,
      };
      const parsed = parseWorkerSummary({
        ...worker,
        resource_key: "W-1",
        availability: "observed",
        worker_state: snapshot,
      });
      assertEquals(parsed.worker_state, snapshot);
    }
  }
});

Deno.test("Worker summary parser validates submission completion fences without accepting unknown fields", () => {
  for (const state of workerStates) {
    for (const invalid of [0, false, {}, [], "x".repeat(65_537)]) {
      assertThrows(
        () =>
          parseWorkerSummary({
            ...worker,
            resource_key: "W-1",
            availability: "observed",
            worker_state: {
              state_sequence: 0, last_command_id: 7,
              last_finished_submission_request_id: invalid,
              state,
            },
          }),
        Error,
        "worker_state.last_finished_submission_request_id",
      );
    }
    assertThrows(
      () =>
        parseWorkerSummary({
          ...worker,
          resource_key: "W-1",
          availability: "observed",
          worker_state: {
            state_sequence: 0, last_command_id: 7,
            last_finished_submission_request_id: "completed-submit",
            state,
            unexpected: true,
          },
        }),
      Error,
      "unknown field unexpected",
    );
  }
});

const activeNonterminalFlow = {
  instance_id: "flow-instance-a",
  definition_id: "flow-definition-a",
  definition_digest: "a".repeat(64),
  definition_name: "builtin:coder-review",
  current_state: "complete",
  current_state_terminal: false,
  status: "active",
};

Deno.test("Worker summary parser distinguishes missing Flow observation from no Flow and preserves status independently", () => {
  const parseFlow = (observation: Record<string, unknown>) => parseWorkerSummary({
    ...worker,
    resource_key: "W-1",
    availability: "observed",
    worker_state: {
      state_sequence: 0, last_command_id: 0,
      state: { kind: "idle" },
      ...observation,
    },
  }).worker_state?.flow;
  assertEquals(parseFlow({}), { kind: "unavailable" });
  for (const flow of [
    { kind: "unavailable" },
    { kind: "none" },
    { kind: "observed", flow: activeNonterminalFlow },
    { kind: "observed", flow: { ...activeNonterminalFlow, current_state: "done", current_state_terminal: true, status: "completed" } },
    { kind: "observed", flow: { ...activeNonterminalFlow, status: "cancelled" } },
  ]) {
    assertEquals(parseFlow({ flow }), flow);
  }
});

Deno.test("Worker summary Flow parser rejects malformed observations and private extra fields", () => {
  for (const [flow, reason] of [
    [null, "flow must be an object"],
    [{ kind: "future" }, "flow.kind is invalid"],
    [{ kind: "none", flow: activeNonterminalFlow }, "unknown field flow"],
    [{ kind: "observed" }, "flow.flow must be an object"],
    [{ kind: "observed", flow: { ...activeNonterminalFlow, definition_digest: 42 } }, "definition_digest must be a string"],
    [{ kind: "observed", flow: { ...activeNonterminalFlow, current_state_terminal: "false" } }, "current_state_terminal must be a boolean"],
    [{ kind: "observed", flow: { ...activeNonterminalFlow, status: "terminal" } }, "status is invalid"],
    [{ kind: "observed", flow: { ...activeNonterminalFlow, instructions: "private" } }, "unknown field instructions"],
  ] as const) {
    assertThrows(() => parseWorkerSummary({
      ...worker,
      resource_key: "W-1",
      availability: "observed",
      worker_state: {
        state_sequence: 0, last_command_id: 0,
        state: { kind: "idle" }, flow,
      },
    }), Error, reason);
  }
});

Deno.test("Console Worker API loading preserves a completed submission and an independent active Flow", async () => {
  const snapshot = {
    state_sequence: 0, last_command_id: 0,
    last_finished_submission_request_id: "completed-submit",
    flow: { kind: "observed", flow: activeNonterminalFlow },
    state: { kind: "idle" },
  };
  const result = await loadJson(
    () =>
      Promise.resolve(Response.json({
        ...worker,
        resource_key: "W-1",
        availability: "observed",
        worker_state: snapshot,
      })),
    "/api/w/workspace-a/workers/W-1",
    undefined,
    parseWorkerSummary,
    { diagnosticLabel: "Worker API", maxResponseBytes: 8 * 1024 * 1024 },
  );
  assertEquals(result.error, null);
  assertEquals(result.data?.worker_state, snapshot);
});

Deno.test("Worker summary parser preserves attachment-effective External permissions", () => {
  const attachment = {
    alias: "sessions",
    effective_permissions: { read: false, write: false, command: true },
    working_directory: {
      working_directory_id: "external-1",
      display_name: "Sessions",
      source: {
        kind: "external_grant",
        grant_id: "grant-1",
        grant_permissions: { read: true, write: true, command: true },
      },
      materializer_kind: "client_hosted_external",
      status: "active",
    },
  };
  const parsed = parseWorkerSummary({
    ...worker,
    resource_key: "W-1",
    availability: "observed",
    workdir_attachments: [attachment],
  });
  assertEquals(
    parsed.workdir_attachments?.[0]?.effective_permissions,
    attachment.effective_permissions,
  );
  assertThrows(
    () =>
      parseWorkerSummary({
        ...worker,
        resource_key: "W-1",
        availability: "observed",
        workdir_attachments: [{
          alias: attachment.alias,
          working_directory: attachment.working_directory,
        }],
      }),
    Error,
    "effective_permissions",
  );
});

Deno.test("Worker launch options parser accepts the generated wire shape", () => {
  const parsed = parseWorkerLaunchOptionsResponse({
    workspace_id: "workspace-a",
    runtimes: [{
      runtime_id: "runtime-a",
      display_name: "Runtime A",
      built_in: false,
      worker_creation_available: true,
      supports_workdir_attachments: true,
      status: "connected",
      diagnostics: [],
    }],
    default_profile: null,
    profiles: [{
      id: "builtin:coder",
      label: "Coder",
      description: "Code",
      feature_connections: { subjektiv: true },
    }],
    repositories: [{ repository_key: "main" }],
    working_directories: [],
    diagnostics: [],
  });

  assertEquals(parsed.runtimes[0].runtime_id, "runtime-a");
  assertEquals(parsed.repositories[0].default_selector, undefined);
});

Deno.test("Worker launch response parsers reject missing and unknown fields", () => {
  assertThrows(
    () =>
      parseWorkerLaunchOptionsResponse({
        workspace_id: "workspace-a",
        runtimes: [],
        profiles: [],
        repositories: [],
        working_directories: [],
        diagnostics: [],
      }),
    Error,
    "default_profile",
  );

  assertThrows(
    () =>
      parseBrowserCreateWorkerResponse({
        workspace_id: "workspace-a",
        runtime_id: "runtime-a",
        worker_id: "worker-a",
        console_href: "/workers/worker-a",
        worker,
        diagnostics: [],
        unexpected: true,
      }),
    Error,
    "unknown field unexpected",
  );

  assertThrows(
    () =>
      parseBrowserWorkspaceOrchestratorResponse({
        workspace_id: "workspace-a",
        online: false,
        disposition: "missing",
        diagnostics: [],
        extra: false,
      }),
    Error,
    "unknown field extra",
  );
});

Deno.test("Worker create request parser defaults authorization and preserves explicit selections", () => {
  const request = {
    runtime_id: "runtime-a",
    display_name: "Worker A",
    profile: "builtin:coder",
    initial_submit: [
      { kind: "text", content: "Implement T-565." },
      { kind: "flow", selector: "builtin:coder-review" },
    ],
    workdir_attachments: [{
      alias: "source",
      working_directory_id: "workdir-a",
      relative_cwd: null,
    }],
    feature_connections: [],
    authorization: { kind: "assignment", assignment: null },
    control_operation_id: "create-op",
  };

  assertEquals(parseCreateWorkspaceWorkerRequest(request), request);
  const { authorization: _authorization, ...omittedAuthorization } = request;
  assertEquals(
    parseCreateWorkspaceWorkerRequest(omittedAuthorization).authorization,
    { kind: "assignment", assignment: null },
  );
  assertEquals(
    parseCreateWorkspaceWorkerRequest({ ...request, authorization: undefined }).authorization,
    { kind: "assignment", assignment: null },
  );
  for (
    const assignment of [
      { grants: [], exclusions: [], revoked: false },
      { grants: [{ kind: "set", value: "conversation" }], exclusions: [], revoked: true },
    ]
  ) {
    const authorization = { kind: "assignment", assignment };
    assertEquals(
      parseCreateWorkspaceWorkerRequest({ ...request, authorization }).authorization,
      authorization,
    );
  }
  for (
    const policy_authorization_key of [
      "auth-key",
      "1",
      " key ",
      "x".repeat(512),
      "é".repeat(256),
      "🔑".repeat(128),
    ]
  ) {
    const authorization = { kind: "policy", policy_id: "coder", policy_authorization_key };
    assertEquals(
      parseCreateWorkspaceWorkerRequest({ ...request, authorization }).authorization,
      authorization,
    );
  }
  for (
    const policy_authorization_key of [
      undefined,
      null,
      1,
      false,
      {},
      [],
      "",
      "x".repeat(513),
      "é".repeat(257),
      "🔑".repeat(129),
      "bad\nkey",
      "bad\u0000key",
      "bad\u007fkey",
      "bad\u0085key",
    ]
  ) {
    assertThrows(
      () =>
        parseCreateWorkspaceWorkerRequest({
          ...request,
          authorization: { kind: "policy", policy_id: "coder", policy_authorization_key },
        }),
      Error,
      "policy_authorization_key",
    );
  }
  for (
    const authorization of [
      { kind: "policy", policy_id: "coder", policy_revision: 1 },
      { kind: "policy", policy_id: "coder", policy_revision: "auth-key" },
      {
        kind: "policy",
        policy_id: "coder",
        policy_authorization_key: "auth-key",
        policy_revision: 1,
      },
    ]
  ) {
    assertThrows(
      () => parseCreateWorkspaceWorkerRequest({ ...request, authorization }),
      Error,
      "unknown field policy_revision",
    );
  }
  for (
    const authorization of [null, { kind: "human", assignment: null }, { kind: "default" }, {
      kind: "policy",
      policy_id: "coder",
      policy_authorization_key: "auth-key",
      assignment: {},
    }, { kind: "policy", policy_id: "bad.id", policy_authorization_key: "auth-key" }]
  ) {
    assertThrows(
      () => parseCreateWorkspaceWorkerRequest({ ...request, authorization }),
      Error,
      authorization && "policy_id" in authorization && authorization.policy_id === "bad.id"
        ? "policy_id"
        : "authorization",
    );
  }
  assertThrows(
    () => parseCreateWorkspaceWorkerRequest({ ...request, execution_grant: {} }),
    Error,
    "unknown field execution_grant",
  );
  assertEquals(
    parseCreateWorkspaceWorkerRequest({
      ...request,
      feature_connections: [{ feature_id: "builtin:subjektiv", version: 1, payload: { subject_id: "subject-42" } }],
    }).feature_connections,
    [{ feature_id: "builtin:subjektiv", version: 1, payload: { subject_id: "subject-42" } }],
  );
  for (const feature_connections of [
    {},
    { subjektiv: { subject_id: "subject-42" } },
    [{ feature_id: "test:connection", version: 0, payload: {} }],
    [{ feature_id: "test:connection", version: 1, payload: [] }],
    [{ feature_id: "test:connection", version: 1, payload: {}, resolved: true }],
    [
      { feature_id: "test:connection", version: 1, payload: {} },
      { feature_id: "test:connection", version: 1, payload: {} },
    ],
    [{ feature_id: "test:connection", version: 1, payload: { text: "x".repeat(16 * 1024) } }],
  ]) {
    assertThrows(() => parseCreateWorkspaceWorkerRequest({ ...request, feature_connections }), Error, "");
  }
  assertThrows(
    () => parseCreateWorkspaceWorkerRequest({ ...request, resolved_feature_initialization: [] }),
    Error,
    "unknown field resolved_feature_initialization",
  );
  assertThrows(
    () =>
      parseCreateWorkspaceWorkerRequest({
        ...request,
        resolved_subjektiv_attached: true,
      }),
    Error,
    "unknown field resolved_subjektiv_attached",
  );
  assertThrows(
    () =>
      parseCreateWorkspaceWorkerRequest({
        ...request,
        operation_id: "legacy-literal",
      }),
    Error,
    "unknown field operation_id",
  );
  const { initial_submit: _initialSubmit, ...missingInitialSubmit } = request;
  assertThrows(
    () => parseCreateWorkspaceWorkerRequest(missingInitialSubmit),
    Error,
    "initial_submit",
  );
  assertThrows(
    () =>
      parseCreateWorkspaceWorkerRequest({
        ...request,
        initial_submit: [{ kind: "flow" }],
      }),
    Error,
    "selector",
  );
  assertThrows(
    () =>
      parseCreateWorkspaceWorkerRequest({
        ...request,
        initial_submit: [{ kind: "newer_client_segment" }],
      }),
    Error,
    "kind is invalid",
  );
});

Deno.test("Worker create request validates Feature initialization bounds before canonicalizing", () => {
  const request = {
    runtime_id: "runtime-a",
    display_name: "Worker A",
    profile: null,
    initial_submit: [],
    workdir_attachments: [],
    control_operation_id: "create-op",
  };
  const connections = Array.from({ length: 32 }, (_, index) => ({
    feature_id: `test:${String(31 - index).padStart(3, "0")}`.padEnd(128, "x"),
    version: 0xffff_ffff,
    payload: {},
  }));
  assertEquals(
    parseCreateWorkspaceWorkerRequest({ ...request, feature_connections: connections }).feature_connections,
    [...connections].reverse(),
  );
  for (const feature_connections of [
    [...connections, { feature_id: "test:extra", version: 1, payload: {} }],
    [{ feature_id: "test:".padEnd(129, "x"), version: 1, payload: {} }],
    [{ feature_id: "unqualified", version: 1, payload: {} }],
    ...[0x1_0000_0000, -1, 1.5, NaN, Infinity, "1"].map((version) => [
      { feature_id: "test:connection", version, payload: {} },
    ]),
    Array.from({ length: 9 }, (_, index) => ({
      feature_id: `test:connection-${index}`,
      version: 1,
      payload: { text: "x".repeat(15_000) },
    })),
  ]) {
    assertThrows(
      () => parseCreateWorkspaceWorkerRequest({ ...request, feature_connections }),
      Error,
      "feature_connections",
    );
  }
});

Deno.test("Worker launch request preserves typed Feature invocations and rejects unsafe values", () => {
  const invocation = {
    invocation_id: "invoke-1",
    identity: "test/run",
    name: "run",
    arguments: [
      { name: "path", value: { kind: "string", value: "資料/a b" } },
      { name: "count", value: { kind: "integer", value: 1 } },
      { name: "enabled", value: { kind: "boolean", value: true } },
    ],
  };
  const request = {
    runtime_id: "runtime-a",
    display_name: "Worker A",
    profile: "builtin:coder",
    initial_submit: [{ kind: "feature_invoke", invocation }],
    workdir_attachments: [],
    feature_connections: [],
    authorization: { kind: "assignment", assignment: null },
    control_operation_id: "create-op",
  };
  assertEquals(parseCreateWorkspaceWorkerRequest(request).initial_submit, request.initial_submit);
  assertThrows(
    () =>
      parseCreateWorkspaceWorkerRequest({
        ...request,
        initial_submit: [{
          kind: "feature_invoke",
          invocation: {
            ...invocation,
            arguments: [{ name: "count", value: { kind: "integer", value: 9007199254740992 } }],
          },
        }],
      }),
    Error,
    "safe integer",
  );
  assertThrows(
    () =>
      parseCreateWorkspaceWorkerRequest({
        ...request,
        initial_submit: [{
          kind: "feature_invoke",
          invocation: {
            ...invocation,
            extra: true,
          },
        }],
      }),
    Error,
    "unknown field extra",
  );
});

Deno.test("Worker catalog preserves typed saved removal observations across reloads", () => {
  const summary = { ...worker, state: "stopped", resource_key: "W-1", availability: "observed" };
  for (
    const [state, cause] of [
      ["held", "recording_disabled"],
      ["waiting", "job_pending"],
      ["held", "source_unavailable"],
      ["held", "ownership_unknown"],
      ["held", "job_failed"],
      ["held", "execution_unconfirmed"],
      ["held", "storage_unavailable"],
    ]
  ) {
    const removal = { operation_id: "original-operation", state, phase: "input_handoff", cause };
    assertEquals(
      parseWorkerSummary(JSON.parse(JSON.stringify({ ...summary, removal }))).removal,
      removal,
    );
  }
  for (
    const phase of [
      "awaiting_quiescence",
      "input_handoff",
      "awaiting_effects_end",
      "released",
      "completed",
    ]
  ) {
    const removal = { operation_id: "original-operation", state: "waiting", phase };
    assertEquals(parseWorkerSummary({ ...summary, removal }).removal, removal);
  }
  assertEquals(parseWorkerSummary(summary).removal, undefined);
  for (
    const invalid of [{ state: "removed" }, { phase: "discarded" }, { cause: "retry" }, {
      operation_id: "",
    }, { body: "must not leak" }]
  ) {
    assertThrows(
      () =>
        parseWorkerSummary({
          ...summary,
          removal: {
            state: "held",
            phase: "input_handoff",
            operation_id: "original-operation",
            ...invalid,
          },
        }),
      Error,
      "removal",
    );
  }
});
