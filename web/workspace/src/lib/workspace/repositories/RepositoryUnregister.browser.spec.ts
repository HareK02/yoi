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
const goto = vi.hoisted(() => vi.fn(async () => {}));
vi.mock("$app/navigation", () => ({ goto }));
vi.mock("$app/state", () => ({ navigating: { to: null } }));
const props = () => ({
  workspaceId: detail.workspace_id,
  authentication: "session-a",
  canManage: () => true,
  registration: detail.registration_id,
  repositoryKey: item.repository_key,
});
const receipt = (
  request: { expected_registration_id: string; operation_key: string },
  outcome = "unregistered",
  blockers: string[] = [],
) => ({
  workspace_id: detail.workspace_id,
  repository_key: "unused",
  registration_id: request.expected_registration_id,
  operation_key: request.operation_key,
  outcome,
  blockers,
});

let storageKey: string;
let fixture = 0;
beforeEach(() => {
  sessionStorage.clear();
  detail.workspace_id = "workspace-" + (++fixture);
  storageKey = "yoi.repository-unregister.v1:" + detail.workspace_id;
  goto.mockClear();
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});
const trigger = { name: "Unregister Repository…" };
const submit = { name: "Unregister Repository" };
async function open(p = props()) {
  const ui = render(RepositoryUnregister, p);
  await fireEvent.click(await ui.findByRole("button", trigger));
  return ui;
}
async function confirm(p = props()) {
  const ui = await open(p);
  await fireEvent.click(await ui.findByRole("button", submit));
  return ui;
}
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
  test(`${name}: keep only the matching generation guarded across reentry, no retry`, async () => {
    let original: string | null = null;
    const fetcher = vi.fn(async (_path, init) => {
      if (!init?.method) return Response.json(detail);
      original = sessionStorage.getItem(storageKey);
      return reply(JSON.parse(init.body));
    });
    vi.stubGlobal("fetch", fetcher);
    const ui = await confirm();
    await ui.findByText("Unregister result unknown");
    const request = JSON.parse(fetcher.mock.calls[1][1].body);
    expect(JSON.parse(original!)).toEqual({
      workspaceId: detail.workspace_id,
      repositoryKey: item.repository_key,
      request,
    });
    cleanup();
    const revisit = render(RepositoryUnregister, props());
    await revisit.findByRole("alert");
    expect(revisit.container.textContent).not.toMatch(
      /fixture-private|registration-old|\/srv\//,
    );
    expect(revisit.queryByRole("button")).toBeNull();
    expect(sessionStorage.getItem(storageKey)).toBe(original);
    expect(fetcher).toHaveBeenCalledTimes(2);
    expect(goto).not.toHaveBeenCalled();
  });
}
const fail = () => {
  throw new Error("fixture-private");
};
for (
  const [reply, expected] of [
    [success, null],
    [denied, /Permission denied/],
    [rejection, /request was rejected/],
    [
      (r: Parameters<typeof receipt>[0]) =>
        Response.json(receipt(r, "blocked", ["workdir"])),
      /Workdirs reference/,
    ],
    [
      (r: Parameters<typeof receipt>[0]) =>
        Response.json(receipt(r, "conflict")),
      /operation key conflicts/,
    ],
  ] as const
) {
  test(`cleanup failure does not alter ${expected ?? "success"} or require another procedure`, async () => {
    const storage = sessionStorage;
    const setItem = vi.fn(storage.setItem.bind(storage));
    const removeItem = vi.fn(fail);
    vi.stubGlobal("sessionStorage", {
      getItem: storage.getItem.bind(storage),
      setItem,
      removeItem,
    });
    const fetcher = vi.fn(async (_path, init) =>
      init?.method ? reply(JSON.parse(init.body)) : Response.json(detail)
    );
    vi.stubGlobal("fetch", fetcher);
    const ui = await confirm();
    if (expected) {
      expect((await ui.findByRole("alert")).textContent).toMatch(expected);
      expect(goto).not.toHaveBeenCalled();
      if (reply === denied) expect(ui.queryByRole("button")).toBeNull();
    } else {
      await waitFor(() => expect(goto).toHaveBeenCalledOnce());
      expect(ui.queryByRole("alert")).toBeNull();
    }
    expect(ui.container.textContent).not.toMatch(
      /fixture-private|Check current|Refresh registration|Retry/,
    );
    expect(setItem).toHaveBeenCalledOnce();
    expect(removeItem).toHaveBeenCalledOnce();
    expect(fetcher).toHaveBeenCalledTimes(2);
    cleanup();
    const another = render(RepositoryUnregister, {
      ...props(),
      repositoryKey: "other",
    });
    await another.findByRole("button", trigger);
    expect(another.queryByRole("alert")).toBeNull();
  });
}

for (
  const mode of [
    "normal",
    "read fails",
    "write fails",
    "malformed",
    "replaced during POST",
  ]
) {
  test(`${mode}: explicit inspection and one POST, no success notice or extra requests`, async () => {
    const storage = sessionStorage;
    if (mode === "read fails") {
      vi.stubGlobal("sessionStorage", { getItem: fail });
    }
    if (mode === "write fails") {
      vi.stubGlobal("sessionStorage", { getItem: () => null, setItem: fail });
    }
    if (mode === "malformed") storage.setItem(storageKey, "fixture-private");
    const fetcher = vi.fn(async (_path, init) => {
      if (!init?.method) return Response.json(detail);
      if (mode === "replaced during POST") {
        storage.setItem(storageKey, "fixture-private");
      }
      return success(JSON.parse(init.body));
    });
    vi.stubGlobal("fetch", fetcher);
    const ui = await confirm();
    await waitFor(() =>
      expect(goto).toHaveBeenCalledExactlyOnceWith(
        `/w/${detail.workspace_id}/settings/repositories`,
        { invalidateAll: true },
      )
    );
    expect(ui.queryByRole("alert")).toBeNull();
    expect(ui.container.textContent).not.toContain("fixture-private");
    expect(fetcher.mock.calls.map(([, init]) => init.method ?? "GET")).toEqual([
      "GET",
      "POST",
    ]);
    expect(JSON.parse(fetcher.mock.calls[1][1].body).expected_registration_id)
      .toBe(detail.registration_id);
    expect(storage.getItem(storageKey)).toBe(
      ["malformed", "replaced during POST"].includes(mode)
        ? "fixture-private"
        : null,
    );
  });
}

test("saved A never authorizes a POST or prevents B or a freshly confirmed new A generation", async () => {
  const existing = JSON.stringify({
    workspaceId: detail.workspace_id,
    repositoryKey: "unused",
    request: {
      operation_key: "fixture-private",
      expected_registration_id: detail.registration_id,
    },
  });
  sessionStorage.setItem(storageKey, existing);
  const fetcher = vi.fn(async (path, init) => {
    const key = path.includes("/other") ? "other" : "unused";
    return init.method
      ? Response.json({
        ...receipt(JSON.parse(init.body)),
        repository_key: key,
      })
      : Response.json({
        ...detail,
        registration_id: key === "other" ? detail.registration_id : "new",
        item: { ...item, repository_key: key },
      });
  });
  vi.stubGlobal("fetch", fetcher);
  const first = render(RepositoryUnregister, props());
  await first.findByText("Unregister result unknown");
  expect(first.queryByRole("button")).toBeNull();
  expect(fetcher).not.toHaveBeenCalled();
  cleanup();
  await confirm({ ...props(), repositoryKey: "other" });
  await waitFor(() => expect(goto).toHaveBeenCalledOnce());
  cleanup();
  await confirm({ ...props(), registration: "new" });
  await waitFor(() => expect(goto).toHaveBeenCalledTimes(2));
  expect(fetcher).toHaveBeenCalledTimes(4);
  expect(JSON.parse(fetcher.mock.calls[3][1].body).expected_registration_id)
    .toBe("new");
  expect(sessionStorage.getItem(storageKey)).toBe(existing);
});

test("in-flight and lost A stay isolated without storage; B rejection cannot resolve A", async () => {
  const pending = Promise.withResolvers<Response>();
  vi.stubGlobal("sessionStorage", { getItem: fail });
  const fetcher = vi.fn(async (path, init) => {
    const other = path.includes("/other");
    if (init.method) return other ? rejection() : pending.promise;
    return Response.json(
      other
        ? { ...detail, item: { ...item, repository_key: "other" } }
        : detail,
    );
  });
  vi.stubGlobal("fetch", fetcher);
  const ui = await open();
  const button = await ui.findByRole("button", submit);
  button.click();
  button.click();
  await ui.findByText("Unregistering…");
  cleanup();
  const second = render(RepositoryUnregister, props());
  await second.findByText("Unregistering…");
  expect(second.queryByRole("button")).toBeNull();
  cleanup();
  const b = await confirm({ ...props(), repositoryKey: "other" });
  await b.findByText(/request was rejected/);
  pending.reject(new Error("fixture-private"));
  await pending.promise.catch(() => {});
  expect(b.queryByText(/result unknown/)).toBeNull();
  cleanup();
  const again = render(RepositoryUnregister, props());
  await again.findByText("Unregister result unknown");
  expect(again.queryByRole("button")).toBeNull();
  expect(goto).not.toHaveBeenCalled();
  expect(fetcher).toHaveBeenCalledTimes(4);
});

for (
  const change of [{ registration_id: "new" }, { workspace_id: "other" }, {
    item: { ...item, repository_key: "other" },
  }]
) {
  test(`inspection mismatch ${Object.keys(change)} cannot enable confirmation`, async () => {
    const fetcher = vi.fn(async () => Response.json({ ...detail, ...change }));
    vi.stubGlobal("fetch", fetcher);
    const ui = await open();
    await ui.findByRole("alert");
    expect(ui.queryByRole("button", submit)).toBeNull();
    expect(fetcher).toHaveBeenCalledOnce();
  });
}
test("loss of authority at confirmation or before receipt prevents submission or navigation", async () => {
  let allowed = true;
  const pending = Promise.withResolvers<Response>();
  const fetcher = vi.fn(async (_path, init) =>
    init.method ? pending.promise : Response.json(detail)
  );
  vi.stubGlobal("fetch", fetcher);
  const ui = await open({ ...props(), canManage: () => allowed });
  const button = await ui.findByRole("button", submit);
  allowed = false;
  await fireEvent.click(button);
  expect(fetcher).toHaveBeenCalledOnce();
  cleanup();
  allowed = true;
  const second = await confirm({ ...props(), canManage: () => allowed });
  allowed = false;
  await second.rerender({ ...props(), canManage: () => false });
  pending.resolve(success(JSON.parse(fetcher.mock.calls[2][1].body)));
  await waitFor(() => expect(sessionStorage.length).toBe(0));
  expect(second.queryByRole("button")).toBeNull();
  expect(goto).not.toHaveBeenCalled();
});

for (const authentication of ["session-a", "session-b"]) {
  test(`only a live same-session revisit may consume a delayed rejection: ${authentication}`, async () => {
    const pending = Promise.withResolvers<Response>();
    const fetcher = vi.fn(async (_path, init) =>
      init.method ? pending.promise : Response.json(detail)
    );
    vi.stubGlobal("fetch", fetcher);
    await confirm();
    cleanup();
    const ui = render(RepositoryUnregister, { ...props(), authentication });
    await ui.findByText("Unregistering…");
    pending.resolve(denied());
    if (authentication === "session-a") {
      await ui.findByText(/Permission denied/);
      expect(ui.queryByRole("button")).toBeNull();
    } else {
      await ui.findByRole("button", trigger);
      expect(ui.queryByRole("alert")).toBeNull();
    }
    expect(fetcher).toHaveBeenCalledTimes(2);
    expect(goto).not.toHaveBeenCalled();
  });
}

test("navigation failure never changes confirmed unregister into an unknown result", async () => {
  goto.mockRejectedValueOnce(new Error("fixture-private"));
  vi.stubGlobal(
    "fetch",
    vi.fn(async (_path, init) =>
      init.method ? success(JSON.parse(init.body)) : Response.json(detail)
    ),
  );
  const ui = await confirm();
  await ui.findByText(/Repository was unregistered/);
  expect(ui.container.textContent).not.toMatch(/fixture-private|unknown/);
  expect(ui.queryByRole("button")).toBeNull();
});
