// @vitest-environment happy-dom
import { cleanup, fireEvent, render, waitFor } from "@testing-library/svelte";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import RepositoryUnregister from "./RepositoryUnregister.svelte";

const item = {
  repository_key: "unused",
  kind: "git",
  provider: "git",
  source: { kind: "local_path", uri: "/srv/fixture" },
  source_fingerprint: "fixture",
  observed_status: "unverified",
  record_authority: "fixture",
};
const detail = {
  workspace_id: "workspace-a",
  registration_id: "registration-old",
  item,
  source: "fixture",
};
const props = () => ({
  workspaceId: "workspace-a",
  canManage: true,
  displayedRegistration: detail.registration_id,
  displayedKey: item.repository_key,
  selectedKey: "unused",
  locked: false,
  onUnregistered: vi.fn(async () => {}),
  onClose: vi.fn(),
});
const receipt = (
  request: { expected_registration_id: string; operation_key: string },
  outcome = "unregistered",
  blockers: string[] = [],
) => ({
  workspace_id: "workspace-a",
  repository_key: "unused",
  registration_id: request.expected_registration_id,
  operation_key: request.operation_key,
  outcome,
  blockers,
});

beforeEach(() => {
  sessionStorage.clear();
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

for (const outcome of ["blocked", "conflict"] as const) {
  test(`${outcome} preserves registration, gives recovery, and needs explicit refresh before another confirmation`, async () => {
    const p = props();
    vi.stubGlobal(
      "fetch",
      vi.fn(async (_path, init) =>
        !init?.method ? Response.json(detail) : Response.json(
          receipt(
            JSON.parse(String(init.body)),
            outcome,
            outcome === "blocked" ? ["workdir", "ticket_target"] : [],
          ),
        )
      ),
    );
    const ui = render(RepositoryUnregister, p);
    await fireEvent.click(
      await ui.findByRole("button", {
        name: "Unregister Repository",
      }),
    );
    await ui.findByRole("button", { name: "Refresh registration" });
    expect(p.onUnregistered).not.toHaveBeenCalled();
    expect(ui.queryByRole("button", { name: "Retry same request" })).toBeNull();
    expect(
      ui.queryByRole("button", { name: "Unregister Repository" }),
    ).toBeNull();
    expect(sessionStorage.length).toBe(0);
    if (outcome === "blocked") {
      expect(ui.getByText(/Workdirs reference/).textContent).toContain(
        "no Workdir is deleted here",
      );
    }
    await fireEvent.click(
      ui.getByRole("button", { name: "Refresh registration" }),
    );
    await ui.findByRole("button", {
      name: "Unregister Repository",
    });
  });
}

test("denied is not unknown/success and permission projection hides mutation, without hiding explanation", async () => {
  const p = props();
  const fetcher = vi.fn(async (_path: string, init?: RequestInit) =>
    !init?.method ? Response.json(detail) : Response.json({
      error: "Forbidden",
      diagnostics: [],
      message: "Permission denied",
    }, {
      status: 403,
    })
  );
  vi.stubGlobal("fetch", fetcher);
  const ui = render(RepositoryUnregister, p);
  await fireEvent.click(
    await ui.findByRole("button", {
      name: "Unregister Repository",
    }),
  );
  await ui.findByText(/Permission denied\. The original request/);
  expect(p.onUnregistered).not.toHaveBeenCalled();
  expect(ui.queryByRole("button", { name: "Retry same request" })).toBeNull();
  await ui.rerender({ ...p, canManage: false });
  expect(
    ui.queryByRole("button", { name: "Unregister Repository" }),
  ).toBeNull();
});

const storageKey = "yoi.repository-unregister.v1:workspace-a";
function ambiguous(prefix: string, payload: object, status: number) {
  return new Response("{" + prefix + "," + JSON.stringify(payload).slice(1), {
    status,
    headers: { "content-type": "application/json" },
  });
}
const conflict = {
  error: "Conflict",
  message: "fixture-private",
  diagnostics: [],
};
const badResponses = {
  duplicateOperation: (request: Parameters<typeof receipt>[0]) =>
    ambiguous('"operation_\\u006bey":"other"', receipt(request), 200),
  duplicateOutcome: (request: Parameters<typeof receipt>[0]) =>
    ambiguous('"outcome":"conflict"', receipt(request), 200),
  duplicateDiagnostics: () => ambiguous('"diagnostics":null', conflict, 409),
  emptyField: () => Response.json({ "": true, ...conflict }, { status: 409 }),
  emptyThenUnknown: () =>
    Response.json({ "": true, operation_key: "other", ...conflict }, {
      status: 409,
    }),
  mismatch: (request: Parameters<typeof receipt>[0]) =>
    Response.json({ ...receipt(request), operation_key: "other" }),
  html: () =>
    new Response("fixture-private", {
      status: 409,
      headers: { "content-type": "text/html" },
    }),
  oversized: () =>
    Response.json({
      error: "Conflict",
      message: "x".repeat(2097152),
      diagnostics: [],
    }, { status: 409 }),
  invalid: () =>
    Response.json({
      error: "Conflict",
      message: "fixture-private",
      diagnostics: null,
    }, { status: 409 }),
  malformed: () =>
    new Response("{", {
      status: 409,
      headers: { "content-type": "application/json" },
    }),
  unauthorized: () => new Response("fixture-private", { status: 401 }),
  forbidden: () =>
    Response.json({
      error: "Bad Request",
      message: "fixture-private",
      diagnostics: [],
    }, { status: 403 }),
  lost: () => {
    throw new Error("fixture-private");
  },
};
const denied = () =>
  Response.json({
    error: "Forbidden",
    message: "fixture-private",
    diagnostics: [],
  }, { status: 403 });
const rejection = () =>
  Response.json({
    error: "Conflict",
    message: "fixture-private",
    diagnostics: [],
  }, { status: 409 });
const success = (request: Parameters<typeof receipt>[0]) =>
  Response.json(receipt(request));

for (const [name, reply] of Object.entries(badResponses)) {
  test(`${name} keeps the exact original request; reentry and inspection cannot POST`, async () => {
    let sent = 0;
    let exact = false;
    let saved: string | null = null;
    let current = () => Response.json(detail);
    vi.stubGlobal(
      "fetch",
      vi.fn(async (_path, init) => {
        if (!init?.method) return current();
        sent++;
        saved = sessionStorage.getItem(storageKey);
        const request = JSON.parse(init.body);
        exact = JSON.stringify({
          workspaceId: detail.workspace_id,
          repositoryKey: item.repository_key,
          request,
        }) === saved;
        return reply(request);
      }),
    );
    const p = props();
    let ui = render(RepositoryUnregister, p);
    await fireEvent.click(
      await ui.findByRole("button", { name: "Unregister Repository" }),
    );
    await ui.findByText(/result is unknown/);
    expect(exact).toBe(true);
    expect(sessionStorage.getItem(storageKey) === saved).toBe(true);
    cleanup();
    ui = render(RepositoryUnregister, { ...p, selectedKey: null });
    for (
      const [get, expected] of [
        [
          () => Response.json({ ...detail, registration_id: "replacement" }),
          /different registration/,
        ],
        [denied, /Check your access/],
        [rejection, /could not be verified/],
        [() => success(JSON.parse(saved!).request), /could not be verified/],
        [() => Response.json(detail), /matches the original/],
      ] as const
    ) {
      current = get;
      await fireEvent.click(
        await ui.findByRole("button", { name: "Check current registration" }),
      );
      await ui.findByText(expected);
      expect(ui.getByText(/result is unknown/)).toBeTruthy();
      expect(ui.queryByRole("button", { name: /Unregister|Retry|Cancel/i }))
        .toBeNull();
      expect(ui.container.textContent).not.toMatch(
        /fixture-private|registration-old|\/srv\//,
      );
    }
    expect(sessionStorage.getItem(storageKey) === saved).toBe(true);
    expect(sent).toBe(1);
    expect(p.onUnregistered).not.toHaveBeenCalled();
  });
}

for (
  const [reply, expected] of [
    [success, /was unregistered/],
    [denied, /Permission denied/],
    [rejection, /request was rejected/],
    [
      (r: Parameters<typeof receipt>[0]) =>
        Response.json(receipt(r, "blocked", ["workdir"])),
      /References blocked/,
    ],
    [
      (r: Parameters<typeof receipt>[0]) =>
        Response.json(receipt(r, "conflict")),
      /operation key conflicts/,
    ],
  ] as const
) {
  test(`cleanup failure cannot undo ${expected} even after access loss or replacement`, async () => {
    let sent = 0;
    vi.stubGlobal(
      "fetch",
      vi.fn(async (_path, init) => {
        if (!init?.method) {
          return Response.json(
            sent ? { ...detail, registration_id: "replacement" } : detail,
          );
        }
        sent++;
        return reply(JSON.parse(init.body));
      }),
    );
    const p = props();
    const ui = render(RepositoryUnregister, p);
    const storage = sessionStorage;
    vi.stubGlobal("sessionStorage", {
      getItem: storage.getItem.bind(storage),
      setItem: storage.setItem.bind(storage),
      removeItem() {
        throw new Error("fixture-private");
      },
    });
    await fireEvent.click(
      await ui.findByRole("button", { name: "Unregister Repository" }),
    );
    await ui.findByText(expected);
    await ui.findByText(/Local cleanup/);
    expect(ui.container.textContent).not.toContain("fixture-private");
    cleanup();
    const second = render(RepositoryUnregister, {
      ...p,
      selectedKey: null,
      canManage: false,
    });
    await second.findByText(/recorded in this tab only/);
    await fireEvent.click(
      await second.findByRole("button", { name: "Check current registration" }),
    );
    await second.findByText(/different registration/);
    expect(second.queryByText(/result is unknown/)).toBeNull();
    expect(second.getByText(expected)).toBeTruthy();
    expect(second.queryByRole("button", { name: /Unregister|Retry|Cancel/ }))
      .toBeNull();
    expect(p.onUnregistered).not.toHaveBeenCalled();
    expect(sent).toBe(1);
  });
}

test("revisit while the original POST is in flight consumes only its matching response", async () => {
  const pending = Promise.withResolvers<Response>();
  vi.stubGlobal(
    "fetch",
    vi.fn(async (_path, init) =>
      init?.method ? pending.promise : Response.json(detail)
    ),
  );
  const p = props();
  const first = render(RepositoryUnregister, p);
  await fireEvent.click(
    await first.findByRole("button", { name: "Unregister Repository" }),
  );
  await first.findByText(/Unregistering/);
  cleanup();
  const second = render(RepositoryUnregister, {
    ...p,
    selectedKey: null,
    canManage: false,
  });
  pending.resolve(
    success(JSON.parse(sessionStorage.getItem(storageKey)!).request),
  );
  await second.findByText(/was unregistered/);
  expect(p.onUnregistered).not.toHaveBeenCalled();
  expect(sessionStorage.length).toBe(0);
});

test("normal success clears the request and hands off once", async () => {
  vi.stubGlobal(
    "fetch",
    vi.fn(async (_path, init) =>
      init?.method ? success(JSON.parse(init.body)) : Response.json(detail)
    ),
  );
  const p = props();
  const ui = render(RepositoryUnregister, p);
  await fireEvent.click(
    await ui.findByRole("button", { name: "Unregister Repository" }),
  );
  await waitFor(() =>
    expect(p.onUnregistered).toHaveBeenCalledExactlyOnceWith("unused")
  );
  expect(sessionStorage.length).toBe(0);
});

test("stale completion cannot clear a different stored operation", async () => {
  const other = JSON.stringify({ fixture: "fixture-private" });
  vi.stubGlobal(
    "fetch",
    vi.fn(async (_path, init) => {
      if (!init?.method) return Response.json(detail);
      sessionStorage.setItem(storageKey, other);
      return success(JSON.parse(init.body));
    }),
  );
  const p = props();
  const ui = render(RepositoryUnregister, p);
  await fireEvent.click(
    await ui.findByRole("button", { name: "Unregister Repository" }),
  );
  await ui.findByText(/was unregistered/);
  await ui.findByText(/Local cleanup/);
  expect(sessionStorage.getItem(storageKey) === other).toBe(true);
  cleanup();
  sessionStorage.setItem(storageKey, "fixture-private");
  const second = render(RepositoryUnregister, { ...p, selectedKey: null });
  await second.findByText(/could not be read/);
  expect(second.container.textContent).not.toContain("fixture-private");
  expect(second.queryByRole("button")).toBeNull();
});

test("the detail page cannot silently confirm a replacement", async () => {
  vi.stubGlobal(
    "fetch",
    vi.fn(async () => Response.json({ ...detail, registration_id: "new" })),
  );
  const ui = render(RepositoryUnregister, props());
  await ui.findByText(/differs from the page/);
  expect(ui.queryByRole("button", { name: /Unregister/ })).toBeNull();
});

test("pre-send storage failure prevents any POST", async () => {
  const fetcher = vi.fn(async () => Response.json(detail));
  vi.stubGlobal("fetch", fetcher);
  const ui = render(RepositoryUnregister, props());
  const confirm = await ui.findByRole("button", {
    name: "Unregister Repository",
  });
  vi.stubGlobal("sessionStorage", {
    getItem: () => null,
    setItem() {
      throw new Error("fixture-private");
    },
  });
  await fireEvent.click(confirm);
  await ui.findByText(/Nothing was sent/);
  expect(fetcher).toHaveBeenCalledTimes(1);
  expect(ui.container.textContent).not.toContain("fixture-private");
});
