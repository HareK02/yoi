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
function assertThrows(operation: () => unknown): void {
  try {
    operation();
  } catch {
    return;
  }
  throw new Error("Expected rejection");
}
async function assertRejects(
  operation: () => Promise<unknown>,
): Promise<unknown> {
  try {
    await operation();
  } catch (cause) {
    return cause;
  }
  throw new Error("Expected rejection");
}
import {
  decideRuntimeEnrollment,
  listRuntimeEnrollments,
  parseRuntimeEnrollment,
  parseRuntimeEnrollmentList,
  RuntimeEnrollmentAccessDenied,
  RuntimeEnrollmentDecisionConflict,
} from "../src/lib/workspace/api/runtime-enrollments.ts";
import { RuntimeControlHttpError } from "../src/lib/workspace/failure/runtime-control.ts";
import { controlProblem } from "../src/lib/workspace/failure/runtime-control.test-fixtures.ts";

const workspaceId = "workspace/encoded ?#";
function enrollment() {
  return {
    enrollment_id: "immutable/id ?#",
    intent: {
      requested_at: "2026-09-01T12:00:00Z",
      workspace_id: workspaceId,
      workspace_key_id: "workspace-key",
      public_bundle: {
        identity_id: "runtime-one",
        public_key: `yoi-ed25519-pub:v1:${"A".repeat(43)}`,
      },
      endpoint: "https://runtime.example.test",
      display_name: "Build Runtime",
    },
    state: "pending",
    binding_id: null,
    binding_current: false,
    connection_test: null,
  };
}
Deno.test("pending enrollment list rejects mixed scope, duplicate IDs, settled state and oversized responses", () => {
  const pending = enrollment();
  assertEquals(
    parseRuntimeEnrollmentList({ items: [pending] }, workspaceId).items.length,
    1,
  );
  for (
    const response of [
      {
        items: [{
          ...pending,
          intent: { ...pending.intent, workspace_id: "elsewhere" },
        }],
      },
      { items: [pending, pending] },
      { items: [{ ...pending, state: "rejected" }] },
      { items: [{ ...pending, state: ["pending"] }] },
      { items: Array.from({ length: 101 }, () => pending) },
      {
        items: [{
          ...pending,
          intent: { ...pending.intent, endpoint: "x".repeat(4097) },
        }],
      },
      {
        items: [{
          ...pending,
          intent: {
            ...pending.intent,
            public_bundle: {
              ...pending.intent.public_bundle,
              private_key: "not-allowed",
            },
          },
        }],
      },
    ]
  ) assertThrows(() => parseRuntimeEnrollmentList(response, workspaceId));
});

Deno.test("enrollment decision sends only the decision to the exact encoded immutable ID and verifies the reviewed intent", async () => {
  const observed = parseRuntimeEnrollment(enrollment(), workspaceId);
  const calls: unknown[] = [];
  const result = await decideRuntimeEnrollment(
    workspaceId,
    observed,
    "approve",
    ((url, init) => {
      calls.push({
        url,
        method: init?.method,
        body: JSON.parse(init?.body as string),
      });
      return Promise.resolve(
        Response.json({
          ...enrollment(),
          state: "approved",
          binding_id: "binding-one",
          binding_current: true,
        }),
      );
    }) as typeof fetch,
  );
  assertEquals(result.kind, "requested_state");
  assertEquals(result.enrollment.state, "approved");
  assertEquals(result.enrollment.connection_test, null);
  assertEquals(calls, [{
    url: `/api/w/${encodeURIComponent(workspaceId)}/runtime-enrollments/${
      encodeURIComponent(observed.enrollment_id)
    }/decision`,
    method: "POST",
    body: { decision: "approve" },
  }]);
  for (
    const response of [
      { ...enrollment(), enrollment_id: "another", state: "expired" },
      {
        ...enrollment(),
        intent: {
          ...enrollment().intent,
          endpoint: "https://changed.example.test",
        },
        state: "expired",
      },
      {
        ...enrollment(),
        intent: {
          ...enrollment().intent,
          public_bundle: {
            ...enrollment().intent.public_bundle,
            public_key: "another-key",
          },
        },
        state: "rejected",
      },
      enrollment(),
    ]
  ) {
    await assertRejects(() =>
      decideRuntimeEnrollment(
        workspaceId,
        observed,
        "reject",
        (() => Promise.resolve(Response.json(response))) as typeof fetch,
      )
    );
  }
});

Deno.test("exact decision receipts distinguish a matching state from prior approval, rejection, or expiry", async () => {
  const observed = parseRuntimeEnrollment(enrollment(), workspaceId);
  for (
    const [decision, state, kind] of [
      ["reject", "rejected", "requested_state"],
      ["reject", "approved", "already_terminal"],
      ["approve", "rejected", "already_terminal"],
      ["approve", "expired", "already_terminal"],
      ["reject", "expired", "already_terminal"],
    ] as const
  ) {
    const terminal = {
      ...observed,
      state,
      ...(state === "approved" ? { binding_id: "old-binding" } : {}),
    };
    let calls = 0;
    const result = await decideRuntimeEnrollment(
      workspaceId,
      observed,
      decision,
      () => {
        calls += 1;
        return Promise.resolve(Response.json(terminal));
      },
    );
    assertEquals(calls, 1);
    assertEquals(result.kind, kind);
    assertEquals(result.enrollment, terminal);
  }
});

Deno.test("an ambiguous decision receipt cannot confirm the same enrollment or terminal state", async () => {
  const observed = parseRuntimeEnrollment(enrollment(), workspaceId);
  const encoded = JSON.stringify({ ...observed, state: "expired" });
  for (
    const body of [
      encoded.replace(
        '"enrollment_id":',
        '"enrollment_id":"another","enrollment_id":',
      ),
      encoded.replace('"state":', '"state":"pending","state":'),
    ]
  ) {
    await assertRejects(() =>
      decideRuntimeEnrollment(
        workspaceId,
        observed,
        "approve",
        () =>
          Promise.resolve(
            new Response(body, {
              headers: { "content-type": "application/json" },
            }),
          ),
      )
    );
  }
});

Deno.test("enrollment connection observations must match the approved Runtime and current binding", () => {
  const result = {
    ...enrollment(),
    state: "approved",
    binding_id: "binding-one",
    binding_current: true,
    connection_test: {
      workspace_id: workspaceId,
      runtime_id: "runtime-one",
      binding_id: "binding-one",
      checked_at: "2026-12-01T00:00:00Z",
      status: "failed",
      failure_kind: "network_unreachable",
      expected_protocol_version: 1,
      actual_protocol_version: null,
      diagnostics: [],
    },
  };
  assertEquals(
    parseRuntimeEnrollment(result, workspaceId).connection_test?.status,
    "failed",
  );
  for (
    const response of [
      { ...result, binding_current: false },
      { ...result, state: "pending" },
      {
        ...result,
        connection_test: {
          ...result.connection_test,
          binding_id: "old-binding",
        },
      },
      {
        ...result,
        connection_test: {
          ...result.connection_test,
          runtime_id: "another-runtime",
        },
      },
    ]
  ) assertThrows(() => parseRuntimeEnrollment(response, workspaceId));
});

Deno.test("enrollment transport and server failures never become successful list or decision results", async () => {
  const observed = parseRuntimeEnrollment(enrollment(), workspaceId);
  for (
    const fetcher of [
      (() => Promise.reject(new TypeError("network failed"))) as typeof fetch,
      (() =>
        Promise.resolve(
          Response.json({ message: "Owner permission required" }, {
            status: 403,
          }),
        )) as typeof fetch,
      (() =>
        Promise.resolve(
          Response.json({ message: "Conflict" }, { status: 409 }),
        )) as typeof fetch,
      (() =>
        Promise.resolve(
          Response.json({ items: [], extra: "x".repeat(512 * 1024) }),
        )) as typeof fetch,
    ]
  ) {
    await assertRejects(() => listRuntimeEnrollments(workspaceId, fetcher));
    await assertRejects(() =>
      decideRuntimeEnrollment(workspaceId, observed, "approve", fetcher)
    );
  }
});

Deno.test("enrollment authorization denial is typed before either route reads the response body", async () => {
  const observed = parseRuntimeEnrollment(enrollment(), workspaceId);
  for (const status of [401, 403] as const) {
    let canceled = 0;
    const deny: typeof fetch = (_input, init) => {
      if (!init?.method) assertEquals(init?.cache, "no-store");
      return Promise.resolve(
        new Response(
          new ReadableStream({
            // An unavailable body (including cancel) must not delay denial handling.
            cancel() {
              canceled += 1;
              return new Promise<void>(() => {});
            },
          }),
          {
            status,
            headers: {
              "content-type": status === 401
                ? "text/html"
                : "application/problem+json",
            },
          },
        ),
      );
    };
    for (
      const request of [
        () => listRuntimeEnrollments(workspaceId, deny),
        () => decideRuntimeEnrollment(workspaceId, observed, "approve", deny),
      ]
    ) {
      const error = await assertRejects(request);
      if (!(error instanceof RuntimeEnrollmentAccessDenied)) {
        throw new Error("Expected typed enrollment access denial");
      }
      assertEquals(error.status, status);
      assertEquals(
        error.message,
        "Runtime enrollment access denied. Managing enrollments requires Workspace owner permission.",
      );
    }
    assertEquals(canceled, 2);
  }
});

Deno.test("list and decision retain a validated public Problem as a typed HTTP error, not a result", async () => {
  const observed = parseRuntimeEnrollment(enrollment(), workspaceId);
  const explanation = "The Runtime could not complete the request.";
  const problem = controlProblem("execution_failed", explanation, 500);
  problem.yoi_failure.category = "internal";
  let calls = 0;
  const fail: typeof fetch = () => {
    calls += 1;
    return Promise.resolve(Response.json(problem, {
      status: 500,
      headers: { "content-type": "application/problem+json; charset=utf-8" },
    }));
  };
  for (
    const request of [
      () => listRuntimeEnrollments(workspaceId, fail),
      () => decideRuntimeEnrollment(workspaceId, observed, "approve", fail),
    ]
  ) {
    const error = await assertRejects(request);
    if (
      !(error instanceof RuntimeControlHttpError) ||
      error.receipt.kind !== "problem"
    ) {
      throw new Error("Expected a validated Runtime Problem");
    }
    assertEquals(error.status, 500);
    assertEquals(error.receipt.problem.yoi_failure.reason, "execution_failed");
    assertEquals(error.receipt.problem.yoi_failure.details, "execution_failed");
    assertEquals(error.message, explanation);
  }
  assertEquals(calls, 2);
});

Deno.test("list and decision never surface unvalidated Problem explanations", async () => {
  const observed = parseRuntimeEnrollment(enrollment(), workspaceId);
  const untrusted = "Unvalidated response text";
  const problem = controlProblem("execution_failed", untrusted, 500);
  problem.yoi_failure.category = "internal";
  for (
    const [body, media, kind] of [
      [
        JSON.stringify({ ...problem, status: 502 }),
        "application/problem+json",
        "invalid",
      ],
      [
        JSON.stringify({ ...problem, detail: "Mismatched detail" }),
        "application/problem+json",
        "invalid",
      ],
      [
        JSON.stringify({
          ...problem,
          yoi_failure: { ...problem.yoi_failure, details: "worker_missing" },
        }),
        "application/problem+json",
        "invalid",
      ],
      [
        JSON.stringify(problem).replace(
          '"status":500',
          '"status":502,"status":500',
        ),
        "application/problem+json",
        "invalid",
      ],
      [JSON.stringify(problem), "application/json", null],
    ] as const
  ) {
    const fail: typeof fetch = () =>
      Promise.resolve(
        new Response(body, {
          status: 500,
          headers: { "content-type": media },
        }),
      );
    for (
      const request of [
        () => listRuntimeEnrollments(workspaceId, fail),
        () => decideRuntimeEnrollment(workspaceId, observed, "reject", fail),
      ]
    ) {
      const error = await assertRejects(request);
      assertEquals(
        error instanceof RuntimeControlHttpError ? error.receipt.kind : null,
        kind,
      );
      assertEquals(
        error instanceof Error && error.message.includes(untrusted),
        false,
      );
    }
  }
});

Deno.test("the two decision wire conflicts become typed rejections with fixed explanations", async () => {
  const observed = parseRuntimeEnrollment(enrollment(), workspaceId);
  for (
    const [code, message] of [
      [
        "fingerprint_in_use",
        "Enrollment decision rejected: this Runtime key fingerprint is already in use.",
      ],
      [
        "stale_binding",
        "Enrollment decision rejected: the Runtime binding has changed.",
      ],
    ] as const
  ) {
    let calls = 0;
    const error = await assertRejects(() =>
      decideRuntimeEnrollment(workspaceId, observed, "approve", () => {
        calls += 1;
        return Promise.resolve(Response.json({
          error: code,
          message: "private binding, Runtime ID or key material",
          diagnostics: [],
        }, { status: 409 }));
      })
    );
    assertEquals(calls, 1);
    if (!(error instanceof RuntimeEnrollmentDecisionConflict)) {
      throw new Error("Expected typed enrollment decision conflict");
    }
    assertEquals([error.status, error.code, error.message], [
      409,
      code,
      message,
    ]);
  }
});

Deno.test("a decision conflict requires the exact status, media type and closed, unambiguous wire body", async () => {
  const observed = parseRuntimeEnrollment(enrollment(), workspaceId);
  const body = { error: "stale_binding", message: "private", diagnostics: [] };
  for (
    const response of [
      Response.json(body, { status: 200 }),
      Response.json(body, { status: 500 }),
      Response.json(body, {
        status: 409,
        headers: { "content-type": "application/problem+json" },
      }),
      Response.json({ ...body, error: "Conflict" }, { status: 409 }),
      Response.json({ ...body, error: [body.error] }, { status: 409 }),
      Response.json({ error: body.error, message: body.message }, {
        status: 409,
      }),
      Response.json({ ...body, message: 1 }, { status: 409 }),
      Response.json({ ...body, message: "  " }, { status: 409 }),
      Response.json({ ...body, message: "x".repeat(4096) }, { status: 409 }),
      Response.json({ ...body, diagnostics: [{ code: "private" }] }, {
        status: 409,
      }),
      Response.json({ ...body, current_binding_id: "private" }, {
        status: 409,
      }),
      new Response(`{"error":"unrelated",${JSON.stringify(body).slice(1)}`, {
        status: 409,
        headers: { "content-type": "application/json" },
      }),
    ]
  ) {
    const error = await assertRejects(() =>
      decideRuntimeEnrollment(
        workspaceId,
        observed,
        "approve",
        () => Promise.resolve(response),
      )
    );
    assertEquals(error instanceof RuntimeEnrollmentDecisionConflict, false);
    assertEquals(error instanceof RuntimeEnrollmentAccessDenied, false);
  }
  const listError = await assertRejects(() =>
    listRuntimeEnrollments(
      workspaceId,
      () => Promise.resolve(Response.json(body, { status: 409 })),
    )
  );
  assertEquals(listError instanceof RuntimeEnrollmentDecisionConflict, false);
});

Deno.test("known approval keeps follow-up failure distinct from an unconfirmed decision", async () => {
  const submitted = parseRuntimeEnrollment(enrollment(), workspaceId);
  const partial = {
    ...submitted,
    state: "approved",
    binding_id: "binding-one",
    binding_current: true,
    follow_up: "local_registration_failed",
  };
  const decision = await decideRuntimeEnrollment(
    workspaceId,
    submitted,
    "approve",
    () => Promise.resolve(Response.json(partial)),
  );
  assertEquals(decision.kind, "requested_state");
  assertEquals(decision.enrollment.state, "approved");
  assertEquals(decision.enrollment.follow_up, "local_registration_failed");
  assertEquals(decision.enrollment.connection_test, null);
  assertThrows(() =>
    parseRuntimeEnrollment({ ...partial, follow_up: "unexpected" }, workspaceId)
  );
  assertThrows(() =>
    parseRuntimeEnrollment(
      { ...submitted, follow_up: partial.follow_up },
      workspaceId,
    )
  );
});
