declare const Deno: {
  test(name: string, fn: () => void | Promise<void>): void;
};

function assertEquals(actual: unknown, expected: unknown): void {
  if (JSON.stringify(actual) !== JSON.stringify(expected)) {
    throw new Error(
      `expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`,
    );
  }
}

function assertThrows<T extends Error>(
  fn: () => unknown,
  errorType: abstract new (...args: never[]) => T,
): void {
  try {
    fn();
  } catch (error) {
    if (error instanceof errorType) return;
    throw error;
  }
  throw new Error(`expected ${errorType.name} to be thrown`);
}

import {
  fetchProfileSettings,
  fetchWorkspaceMetadata,
  fetchWorkspaceSigningIdentity,
  parseProfileSettingsResponse,
  parseWorkspaceMetadataSettingsResponse,
  parseWorkspaceSigningIdentityResponse,
  ProfileApiError,
  provisionWorkspaceSigningIdentity,
  updateWorkspaceMetadata,
} from "../src/lib/workspace/settings/profile-api.ts";

const diagnostic = {
  code: "ok",
  severity: "info",
  message: "ready",
};

function profileSettingsFixture(): Record<string, unknown> {
  return {
    workspace_id: "workspace 1",
    tree_digest: "tree",
    projection_digest: "projection",
    default_profile: "workspace:coder",
    profiles: [{
      profile_id: "workspace:coder",
      selector: "workspace:coder",
      label: "Coder",
      source_kind: "project",
      profile_source_id: "profile-source-1",
      description: null,
      editable: true,
      is_default: true,
      diagnostics: [],
    }],
    sources: [{
      profile_source_id: "profile-source-1",
      display_path: "profiles/coder.dcdl",
      kind: "profile",
      content_type: "text/x-decodal",
      content_digest: "sha256:source",
      provenance: "project_profile_source_tree",
      editable: false,
      size_bytes: 128,
      diagnostics: [],
    }],
    diagnostics: [diagnostic],
  };
}

Deno.test("profile settings requests use scoped API and strictly validate responses", async () => {
  const originalFetch = globalThis.fetch;
  const requests: Array<{ url: string; init?: RequestInit }> = [];
  globalThis.fetch = (input: string | URL | Request, init?: RequestInit) => {
    requests.push({ url: String(input), init });
    return Promise.resolve(Response.json(profileSettingsFixture()));
  };

  try {
    const response = await fetchProfileSettings("workspace 1");
    assertEquals(response.tree_digest, "tree");
    assertEquals(response.sources[0].provenance, "project_profile_source_tree");
    assertEquals(requests.length, 1);
    assertEquals(requests[0].url, "/api/w/workspace%201/settings/profiles");
    assertEquals(requests[0].init, undefined);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

Deno.test("profile source byte counts accept nonnegative safe integers and reject missing or malformed values", () => {
  for (const sizeBytes of [0, 128, Number.MAX_SAFE_INTEGER]) {
    const value = profileSettingsFixture();
    (value.sources as Record<string, unknown>[])[0].size_bytes = sizeBytes;
    assertEquals(parseProfileSettingsResponse(value).sources[0].size_bytes, sizeBytes);
  }
  for (const sizeBytes of [undefined, null, -1, 1.5, Number.MAX_SAFE_INTEGER + 1, "128"]) {
    const value = profileSettingsFixture();
    (value.sources as Record<string, unknown>[])[0].size_bytes = sizeBytes;
    assertThrows(() => parseProfileSettingsResponse(value), ProfileApiError);
  }
});

Deno.test("workspace metadata requests use generated DTO shapes", async () => {
  const originalFetch = globalThis.fetch;
  const requests: Array<{ url: string; init?: RequestInit }> = [];
  const workspace = {
    workspace_id: "workspace 1",
    display_name: "Workspace",
    created_at: "2026-01-01T00:00:00Z",
    updated_at: "2026-01-02T00:00:00Z",
    source: "workspace-config",
    diagnostics: [diagnostic],
  };
  globalThis.fetch = (input: string | URL | Request, init?: RequestInit) => {
    requests.push({ url: String(input), init });
    return Promise.resolve(
      Response.json(
        init?.method === "PUT" ? { workspace, diagnostics: [] } : workspace,
      ),
    );
  };

  try {
    assertEquals(
      (await fetchWorkspaceMetadata("workspace 1")).updated_at,
      "2026-01-02T00:00:00Z",
    );
    assertEquals(
      (await updateWorkspaceMetadata("workspace 1", {
        display_name: "Renamed",
        expected_updated_at: "2026-01-02T00:00:00Z",
      })).workspace.workspace_id,
      "workspace 1",
    );
    assertEquals(requests.map((request) => request.url), [
      "/api/w/workspace%201/settings",
      "/api/w/workspace%201/settings",
    ]);
    assertEquals(requests[1].init?.method, "PUT");
    assertEquals(
      requests[1].init?.body,
      JSON.stringify({
        display_name: "Renamed",
        expected_updated_at: "2026-01-02T00:00:00Z",
      }),
    );
  } finally {
    globalThis.fetch = originalFetch;
  }
});

Deno.test("Workspace signing identity requests use flat settings routes", async () => {
  const originalFetch = globalThis.fetch;
  const requests: Array<{ url: string; init?: RequestInit }> = [];
  globalThis.fetch = (input: string | URL | Request, init?: RequestInit) => {
    requests.push({ url: String(input), init });
    return Promise.resolve(Response.json({
      identity: {
        workspace_id: "workspace 1",
        key_id: "workspace-signing-key",
        algorithm: "ed25519",
        state: "pending_provisioning",
        created_at: "2026-01-01T00:00:00Z",
      },
    }));
  };

  try {
    await fetchWorkspaceSigningIdentity("workspace 1");
    assertEquals(await provisionWorkspaceSigningIdentity("workspace 1"), {
      kind: "unknown",
    });
    assertEquals(requests.map((request) => request.url), [
      "/api/w/workspace%201/settings/signing-identity",
      "/api/w/workspace%201/settings/signing-identity/provision",
    ]);
    assertEquals(requests[0].init, { redirect: "error", cache: "no-store" });
    assertEquals(requests[1].init, { method: "POST", redirect: "error" });
  } finally {
    globalThis.fetch = originalFetch;
  }
});

Deno.test("profile settings parser rejects missing, mistyped, stale, and invalid provenance fields", () => {
  const missing = profileSettingsFixture();
  delete missing.profiles;
  assertThrows(
    () => parseProfileSettingsResponse(missing),
    ProfileApiError,
  );

  const mistyped = profileSettingsFixture();
  mistyped.tree_digest = 7;
  assertThrows(
    () => parseProfileSettingsResponse(mistyped),
    ProfileApiError,
  );

  const stale = profileSettingsFixture();
  stale.legacy_profile_directory = ".yoi/profiles";
  assertThrows(
    () => parseProfileSettingsResponse(stale),
    ProfileApiError,
  );

  const invalidProvenance = profileSettingsFixture();
  const sources = invalidProvenance.sources as Array<Record<string, unknown>>;
  sources[0].provenance = "filesystem";
  assertThrows(
    () => parseProfileSettingsResponse(invalidProvenance),
    ProfileApiError,
  );
});

Deno.test("Workspace signing identity parser validates active and pending public contracts", () => {
  const active = {
    identity: {
      workspace_id: "workspace-1",
      key_id: "WK-1",
      algorithm: "ed25519",
      public_key: "public-key",
      public_key_fingerprint: "sha256:fingerprint",
      state: "active",
      created_at: "2026-01-01T00:00:00Z",
      provisioned_at: "2026-01-01T00:00:00Z",
    },
    public_bundle: {
      workspace_id: "workspace-1",
      backend_url: "https://backend.example.test",
      key_id: "WK-1",
      algorithm: "ed25519",
      public_key: "public-key",
      public_key_fingerprint: "sha256:fingerprint",
    },
  };
  assertEquals(
    parseWorkspaceSigningIdentityResponse(active).public_bundle?.key_id,
    "WK-1",
  );
  assertEquals(
    parseWorkspaceSigningIdentityResponse({
      identity: {
        workspace_id: "workspace-1",
        key_id: "WK-1",
        algorithm: "ed25519",
        state: "pending_provisioning",
        created_at: "2026-01-01T00:00:00Z",
      },
    }).public_bundle,
    undefined,
  );

  for (
    const mutate of [
      (value: Record<string, unknown>) => {
        value.private_material_ref = "must-not-be-accepted";
      },
      (value: Record<string, unknown>) => {
        (value.identity as Record<string, unknown>).unexpected_field = true;
      },
      (value: Record<string, unknown>) => {
        (value.identity as Record<string, unknown>).public_key = "x".repeat(
          17_000,
        );
      },
      (value: Record<string, unknown>) => {
        (value.public_bundle as Record<string, unknown>).key_id = "WK-other";
      },
      (value: Record<string, unknown>) => {
        delete value.public_bundle;
      },
    ]
  ) {
    const value = structuredClone(active);
    mutate(value);
    assertThrows(
      () => parseWorkspaceSigningIdentityResponse(value),
      ProfileApiError,
    );
  }
});

Deno.test("workspace metadata parser rejects incomplete or stale response fields", () => {
  assertThrows(
    () =>
      parseWorkspaceMetadataSettingsResponse({
        workspace_id: "workspace-test",
        display_name: "Workspace",
      }),
    ProfileApiError,
  );
  assertThrows(
    () =>
      parseWorkspaceMetadataSettingsResponse({
        workspace_id: "workspace-test",
        display_name: "Workspace",
        created_at: "2026-01-01T00:00:00Z",
        updated_at: "2026-01-02T00:00:00Z",
        source: "workspace-config",
        diagnostics: [],
        workspace_path: "/legacy/path",
      }),
    ProfileApiError,
  );
});
