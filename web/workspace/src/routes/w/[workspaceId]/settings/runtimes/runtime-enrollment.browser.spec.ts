// @vitest-environment happy-dom
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import type { ComponentProps } from "svelte";
import type { WorkspaceRuntimeResource } from "#lib/generated/runtime-api.ts";
import {
  RUNTIME_MANAGEMENT_SCOPE,
  RuntimeManagementVisit,
  runtimeManagementSession,
  type RuntimeManagementScope,
} from "#lib/workspace/settings/runtime-management-visit.svelte.ts";
import {
  RUNTIME_SIGNING_SCOPE,
  type RuntimeSigningScope,
} from "#lib/workspace/settings/runtime-signing.svelte.ts";
import RuntimeSettings from "./PageContent.svelte";
import RuntimeDetail from "./[runtimeId]/PageContent.svelte";

const api = vi.hoisted(() => ({ create: vi.fn(), fingerprint: vi.fn(), refresh: vi.fn() }));
const auth = vi.hoisted(() => ({
  generation: 1,
  authentication: "fixture-session",
  actor: { account_id: "fixture-account", user_id: "fixture-owner" },
}));
vi.mock("#lib/workspace/auth/session-state.ts", () => ({
  browserSession: {
    verifiedGeneration: auth.generation,
    snapshot: {
      kind: "ready",
      value: { actor: auth.actor, authentication_reference: auth.authentication },
    },
    subscribe: (listener: () => void) => {
      listener();
      return () => {};
    },
  },
}));
vi.mock("#lib/workspace/navigation/refresh.ts", () => ({ refreshPageData: api.refresh }));
vi.mock("#lib/workspace/api/runtime-management.ts", async (importOriginal) => ({
  ...await importOriginal<
    typeof import("#lib/workspace/api/runtime-management.ts")
  >(),
  createRemoteRuntime: api.create,
  previewRuntimePublicKeyFingerprint: api.fingerprint,
}));

function ownerVisit(runtimeId?: string) {
  // 親layoutによる権限照合済みの訪問を、実際のreceipt所有者とともに渡す。
  const session = runtimeManagementSession();
  if (!session) throw new Error("Expected a verified fixture session");
  const visit = new RuntimeManagementVisit(session, "workspace-a", runtimeId);
  const management: RuntimeManagementScope = { visit, get ready() { return !visit.denied; } };
  const signing: RuntimeSigningScope = { allowed: true, attempt: null };
  const context = new Map<symbol, RuntimeManagementScope | RuntimeSigningScope>([
    [RUNTIME_MANAGEMENT_SCOPE, management],
    [RUNTIME_SIGNING_SCOPE, signing],
  ]);
  return { context, visit };
}

function runtime(binding_id: string, revoked_at?: string): WorkspaceRuntimeResource {
  return {
    runtime_id: "runtime-a",
    label: "Runtime A",
    kind: "remote",
    status: "started",
    os: "linux",
    arch: "x86_64",
    source: {
      kind: "remote_http",
      status: "active",
      identity_authority: "server_runtime_configuration",
      note: "Fixture registration",
    },
    worker_creation_available: false,
    management: {
      built_in: false,
      config_managed: true,
      removable: true,
      endpoint_configured: true,
      token_ref_configured: false,
      binding: { binding_id, revoked_at },
    },
  };
}

function deferredRefresh() {
  let resolve!: () => void;
  const promise = new Promise<void>((done) => { resolve = done; });
  api.refresh.mockReturnValue(promise);
  return resolve;
}

afterEach(() => {
  cleanup();
  vi.resetAllMocks();
  vi.unstubAllGlobals();
});

async function fillRegistration() {
  await fireEvent.click(screen.getByRole("button", { name: "Add Runtime" }));
  await fireEvent.input(
    screen.getByLabelText("Runtime public bundle", { selector: "textarea" }),
    {
      target: {
        value: JSON.stringify({
          identity_id: "runtime-a",
          public_key: "runtime-public-key",
        }),
      },
    },
  );
  await fireEvent.input(screen.getByLabelText("Endpoint"), {
    target: { value: "https://runtime.example" },
  });
  await fireEvent.click(screen.getByRole("button", { name: "Preview fingerprint" }));
  await screen.findByText("sha256:runtime-public-key");
  return screen.getByRole("button", { name: "Register Runtime" });
}

test("Runtime registration uses public bundle without requiring copied Workspace enrollment identity", async () => {
  api.fingerprint.mockResolvedValue("sha256:runtime-public-key");
  // Register と並行する一覧の読取りも fixture 内で完結させる。
  vi.stubGlobal("fetch", vi.fn(async (url: RequestInfo | URL) => {
    if (url === "/api/w/workspace-a/runtime-enrollments") return Response.json({ items: [] });
    throw new Error("Unexpected Runtime fixture fetch: " + String(url));
  }));
  const registered = runtime("registered-binding");
  api.create.mockResolvedValue(registered);
  const finishRefresh = deferredRefresh();
  const { context, visit } = ownerVisit();
  const data = {
    workspaceId: "workspace-a",
    workspace: { permissions: { manage_runtimes: true } },
    listReadStarted: performance.now(),
    runtimes: { workspace_id: "workspace-a", items: [], diagnostics: [] },
    signingIdentity: null,
    signingIdentityError: "Workspace public identity could not be loaded",
    signingAccessLost: false,
  } as unknown as ComponentProps<typeof RuntimeSettings>["data"];
  const view = render(RuntimeSettings, { props: { data }, context });
  const submit = await fillRegistration();
  expect(screen.queryByLabelText("Workspace trust ID")).toBeNull();
  expect(submit).toHaveProperty("disabled", false);
  await fireEvent.submit(submit.closest("form")!);
  await waitFor(() => expect(api.create).toHaveBeenCalledExactlyOnceWith("workspace-a", {
    public_bundle: { identity_id: "runtime-a", public_key: "runtime-public-key" },
    display_name: null,
    endpoint: "https://runtime.example",
    expected_binding_id: null,
  }));
  await waitFor(() => expect(api.refresh).toHaveBeenCalledOnce());
  expect(screen.getByText(/Runtime registered for this Workspace/).textContent)
    .toContain("The registered binding could not be verified in the current list.");
  await fireEvent.click(screen.getByRole("button", { name: "Add Runtime" }));
  expect(screen.getByRole("button", { name: "Preview fingerprint" })).toHaveProperty("disabled", true);
  finishRefresh();
  await waitFor(() => expect(screen.getByRole("button", { name: "Preview fingerprint" })).toHaveProperty("disabled", false));

  // 読取りの完了後も、同じ訪問の確定済み操作は再送しない。
  await fireEvent.click(screen.getByRole("button", { name: "Close" }));
  const repeat = await fillRegistration();
  await fireEvent.submit(repeat.closest("form")!);
  await screen.findByText("Check the previous registration result for this Runtime before registering it again.");
  expect(api.create).toHaveBeenCalledOnce();

  await view.rerender({ data: {
    ...data,
    listReadStarted: performance.now(),
    runtimes: { ...data.runtimes!, items: [registered] },
  } });
  expect(screen.getByText(/Runtime registered for this Workspace/).textContent)
    .toContain("The registered binding is current.");
  visit.deny();
  await waitFor(() => {
    expect(screen.queryByText(/Runtime registered for this Workspace/)).toBeNull();
    expect(screen.queryByRole("button", { name: /^(Add Runtime|Close)$/ })).toBeNull();
  });
});

test("Runtime reactivation uses the observed binding without copied Workspace identity", async () => {
  const fingerprint = "sha256:replacement-key";
  const reactivated = runtime("reactivated-binding");
  api.fingerprint.mockResolvedValue(fingerprint);
  api.create.mockResolvedValue(reactivated);
  const finishRefresh = deferredRefresh();
  const { context } = ownerVisit("runtime-a");
  const revokedAt = "2026-10-10T00:00:00Z";
  const data = {
    workspaceId: "workspace-a",
    runtimeId: "runtime-a",
    workspace: { permissions: { manage_runtimes: true } },
    readStarted: performance.now(),
    generation: auth.generation,
    authentication: auth.authentication,
    actor: auth.actor,
    runtimeDetail: {
      workspace_id: "workspace-a",
      endpoint: "https://runtime.example",
      runtime: runtime("observed-binding", revokedAt),
      trust_key: {
        status: "revoked",
        fingerprint: "sha256:old-key",
        binding_id: "observed-binding",
        revoked_at: revokedAt,
      },
      recent_audit: [],
    },
  } as unknown as ComponentProps<typeof RuntimeDetail>["data"];
  const view = render(RuntimeDetail, { props: { data }, context });
  expect(screen.queryByLabelText("Workspace trust ID")).toBeNull();
  await fireEvent.input(screen.getByLabelText("Runtime public key"), {
    target: { value: "yoi-ed25519-pub:v1:new-key" },
  });
  await screen.findByText(fingerprint);
  const form = screen.getByRole("button", { name: "Reactivate with this key" }).closest("form")!;
  await fireEvent.submit(form);
  await waitFor(() => expect(api.create).toHaveBeenCalledExactlyOnceWith("workspace-a", {
    public_bundle: { identity_id: "runtime-a", public_key: "yoi-ed25519-pub:v1:new-key" },
    display_name: "Runtime A",
    endpoint: "https://runtime.example",
    expected_binding_id: "observed-binding",
  }));
  await waitFor(() => expect(api.refresh).toHaveBeenCalledOnce());
  expect(screen.getByText("Workspace trust was reactivated.")).toBeTruthy();
  expect(screen.getByText("Checking current Runtime details…")).toBeTruthy();
  expect(screen.getByRole("button", { name: "Check current Runtime details" })).toHaveProperty("disabled", true);
  expect(screen.queryByRole("button", { name: "Edit Runtime" })).toBeNull();
  finishRefresh();
  await screen.findByText("Current Runtime details could not be verified.");
  expect(screen.queryByRole("button", { name: "Reactivate with this key" })).toBeNull();

  // 新しい読取りでも旧bindingでは操作を再開しない。現行bindingを読めば再開できる。
  await view.rerender({ data: { ...data, readStarted: performance.now() } });
  expect(screen.queryByRole("button", { name: "Reactivate with this key" })).toBeNull();
  await view.rerender({ data: {
    ...data,
    readStarted: performance.now(),
    runtimeDetail: {
      ...data.runtimeDetail!,
      runtime: reactivated,
      trust_key: { status: "active", binding_id: "reactivated-binding", fingerprint },
    },
  } });
  expect(screen.getByText("Workspace trust was reactivated.")).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Reactivate with this key" })).toBeNull();
  expect(screen.getByRole("button", { name: "Edit Runtime" })).toHaveProperty("disabled", false);
  expect(api.create).toHaveBeenCalledOnce();
});
