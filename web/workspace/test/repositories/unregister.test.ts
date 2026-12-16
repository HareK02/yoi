import { assertEquals, assertThrows } from "jsr:@std/assert@1.0.19";
import {
  loadWorkspaceRepositoryDetail,
  parseUnregisterWorkspaceRepositoryResponse,
  unregisterWorkspaceRepository,
} from "../../src/lib/workspace/api/repositories.ts";
import {
  clearPendingUnregister,
  loadPendingUnregister,
  type PendingUnregister,
  recordUnregisterOutcome,
  savePendingUnregister,
  unregisterBlockerAction,
  unregisterResponseMatches,
  type UnregisterStorage,
} from "../../src/lib/workspace/repositories/unregister.ts";

const operation: PendingUnregister = {
  workspaceId: "workspace-a",
  repositoryKey: "unused",
  request: {
    expected_registration_id: "registration-old",
    operation_key: "same-request",
  },
};
const response = (outcome = "unregistered", blockers: string[] = []) => ({
  workspace_id: "workspace-a",
  repository_key: "unused",
  registration_id: "registration-old",
  operation_key: "same-request",
  outcome,
  blockers,
});
const memory = (): UnregisterStorage => {
  const items = new Map<string, string>();
  return {
    getItem: (key) => items.get(key) ?? null,
    setItem: (key, value) => {
      items.set(key, value);
    },
    removeItem: (key) => {
      items.delete(key);
    },
  };
};

Deno.test("unregister persists the full scoped incarnation and request across revisit; malformed storage cannot silently create a new request", () => {
  const storage = memory();
  assertEquals(loadPendingUnregister(storage, "workspace-a"), null);
  savePendingUnregister(storage, operation);
  assertEquals(loadPendingUnregister(storage, "workspace-a"), operation);
  assertEquals(loadPendingUnregister(storage, "workspace-b"), null);
  storage.setItem(
    "yoi.repository-unregister.v1:workspace-a",
    '{"workspaceId":"workspace-a"}',
  );
  assertThrows(() => loadPendingUnregister(storage, "workspace-a"));
  assertThrows(() => savePendingUnregister(storage, operation));
  storage.removeItem("yoi.repository-unregister.v1:workspace-a");
  savePendingUnregister(storage, operation);
  recordUnregisterOutcome(storage, operation, "blocked");
  assertThrows(() =>
    clearPendingUnregister(storage, operation, "unregistered")
  );
  clearPendingUnregister(storage, operation, "blocked");
  assertEquals(loadPendingUnregister(storage, "workspace-a"), null);
});

Deno.test("unregister requires strict outcome/blockers and matches all four replay identities", () => {
  const parsed = parseUnregisterWorkspaceRepositoryResponse(response());
  assertEquals(unregisterResponseMatches(operation, parsed), true);
  for (
    const patch of [{ workspace_id: "other" }, { repository_key: "other" }, {
      registration_id: "registration-new",
    }, { operation_key: "new-key" }]
  ) {
    assertEquals(
      unregisterResponseMatches(operation, { ...parsed, ...patch }),
      false,
    );
  }
  for (
    const bad of [
      response("future"),
      response("blocked"),
      response("blocked", ["future"]),
      response("unregistered", ["workdir"]),
      { ...response(), extra: true },
      { ...response(), operation_key: null },
    ]
  ) {
    assertThrows(() => parseUnregisterWorkspaceRepositoryResponse(bad));
  }
  for (
    const blocker of [
      "ticket_target",
      "merge_request",
      "artifact",
      "workdir",
      "configuration_binding",
      "in_progress_operation",
    ] as const
  ) {
    const blocked = parseUnregisterWorkspaceRepositoryResponse(
      response("blocked", [blocker]),
    );
    assertEquals(blocked.outcome, "blocked");
    assertEquals(unregisterBlockerAction(blocker).length > 10, true);
  }
});

Deno.test("production unregister API sends only the supplied scoped POST and does not retry on transport loss", async () => {
  const bodies: string[] = [];
  let calls = 0;
  const fetcher: typeof fetch = async (input, init) => {
    assertEquals(
      String(input),
      "/api/w/workspace-a/repositories/unused/unregister",
    );
    assertEquals(init?.method, "POST");
    bodies.push(String(init?.body));
    if (calls++ === 0) throw new Error("connection dropped after commit");
    return Response.json(response());
  };
  const unknown = await unregisterWorkspaceRepository(
    fetcher,
    operation.workspaceId,
    operation.repositoryKey,
    operation.request,
  );
  assertEquals(unknown.kind, "unknown");
  assertEquals(calls, 1);
  const replay = await unregisterWorkspaceRepository(
    fetcher,
    operation.workspaceId,
    operation.repositoryKey,
    operation.request,
  );
  assertEquals(replay.kind, "result");
  assertEquals(bodies[0], bodies[1]);
  assertEquals(JSON.parse(bodies[0]), operation.request);
});

Deno.test("permission, input rejection, reference blocks, conflicts, transport and malformed success are not success", async () => {
  for (
    const [status, error, expected] of [
      [403, "Forbidden", "denied"],
      [401, "Unauthorized", "denied"],
      [400, "Bad Request", "rejected"],
      [404, "Not Found", "rejected"],
      [409, "Conflict", "rejected"],
      [409, "Forbidden", "unknown"],
      [500, "Internal Server Error", "unknown"],
    ] as const
  ) {
    const result = await unregisterWorkspaceRepository(
      async () =>
        Response.json(
          { error, diagnostics: [], message: "fixture rejection" },
          {
            status,
          },
        ),
      operation.workspaceId,
      operation.repositoryKey,
      operation.request,
    );
    assertEquals(result.kind, expected);
  }
  for (const body of [response("blocked", ["workdir"]), response("conflict")]) {
    const result = await unregisterWorkspaceRepository(
      async () => Response.json(body),
      operation.workspaceId,
      operation.repositoryKey,
      operation.request,
    );
    assertEquals(result.kind, "result");
    if (result.kind === "result") {
      assertEquals(result.data.outcome, body.outcome);
    }
  }
  for (const bad of ["not-json", JSON.stringify(response("future"))]) {
    const result = await unregisterWorkspaceRepository(
      async () => new Response(bad),
      operation.workspaceId,
      operation.repositoryKey,
      operation.request,
    );
    assertEquals(result.kind, "unknown");
  }
});

Deno.test("detail loader requires backend registration identity, never substitutes the repository key or fingerprint", async () => {
  const item = {
    repository_key: "unused",
    kind: "git",
    provider: "git",
    source: { kind: "local_path", uri: "/srv/fixture" },
    source_fingerprint: "fingerprint",
    observed_status: "unverified",
    record_authority: "fixture",
  };
  for (const registration_id of [undefined, "registration-old"]) {
    const result = await loadWorkspaceRepositoryDetail(
      async () =>
        Response.json({
          workspace_id: "workspace-a",
          item,
          source: "fixture",
          ...(registration_id ? { registration_id } : {}),
        }),
      "workspace-a",
      "unused",
    );
    assertEquals(result.data?.registration_id ?? null, registration_id ?? null);
  }
});

Deno.test("unregister ignores status-only, unexpected media, invalid diagnostics and unrelated errors", async () => {
  const conflict = {
    error: "Conflict",
    message: "fixture-private",
    diagnostics: [],
  };
  for (
    const reply of [
      Response.json(response(), { status: 201 }),
      Response.json(response(), { headers: { "content-type": "text/html" } }),
      Response.json(conflict, {
        status: 409,
        headers: { "content-type": "application/problem+json" },
      }),
      Response.json({ ...conflict, diagnostics: undefined }, { status: 409 }),
      Response.json({ ...conflict, extra: 1 }, { status: 409 }),
      Response.json({ ...conflict, error: "registration_intent_conflict" }, {
        status: 409,
      }),
      Response.json({ ...conflict, message: "" }, { status: 409 }),
      Response.json(response("blocked", ["ticket_target", "ticket_target"])),
    ]
  ) {
    const result = await unregisterWorkspaceRepository(
      async () => reply,
      operation.workspaceId,
      operation.repositoryKey,
      operation.request,
    );
    assertEquals(result, { kind: "unknown" });
  }
});
