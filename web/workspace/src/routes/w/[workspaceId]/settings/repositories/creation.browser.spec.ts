// @vitest-environment happy-dom
import { cleanup, fireEvent, render, screen } from "@testing-library/svelte";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import type { ComponentProps } from "svelte";
import PageContent from "./PageContent.svelte";

import { tick } from "svelte";
import { load } from "./+page.ts";
import { browserSession } from "#lib/workspace/auth/session-state.ts";
import { requirePageSession } from "#lib/workspace/auth/page-session.ts";
import {
  authUser,
  whoamiPayload,
} from "#lib/workspace/auth/api.test-fixtures.ts";

// 認証gate・共有session・POSTのclient/decoderは本番。HTTPとRouterの再取得を置き換える。
const refresh = vi.hoisted(() => vi.fn(async () => {}));
vi.mock(
  "#lib/workspace/navigation/refresh.ts",
  () => ({ refreshPageData: refresh }),
);
const url = new URL("https://example.test/w/team/settings/repositories");
async function verify(reference = "login") {
  vi.stubGlobal("fetch", async () =>
    Response.json({
      ...whoamiPayload({ ...authUser, auth_method: "browser_session" }),
      authentication_reference: reference,
    }));
  await requirePageSession(url);
  vi.stubGlobal("fetch", post);
}
beforeEach(async () => {
  await verify();
});
const post = vi.fn<typeof fetch>();
afterEach(() => {
  cleanup();
  browserSession.invalidate();
  vi.unstubAllGlobals();
  vi.resetAllMocks();
});
function data(workspaceId: string, manage = true) {
  return {
    generation: browserSession.verifiedGeneration,
    authentication: "login",
    workspaceId,
    workspace: {
      workspace_id: workspaceId,
      permissions: { manage_repositories: manage },
    },
    repositories: { workspace_id: workspaceId, items: [] },
  } as unknown as ComponentProps<typeof PageContent>["data"];
}
async function draft(workspace: string) {
  const view = render(PageContent, { data: await loaded(workspace) });
  await fireEvent.click(screen.getByRole("button", { name: "Add Repository" }));
  await fireEvent.input(screen.getByLabelText(/Repository key/), {
    target: { value: "tools" },
  });
  await fireEvent.input(screen.getByLabelText(/^Source/), {
    target: { value: "/private/source" },
  });
  return view;
}
async function submit(workspace: string) {
  const view = await draft(workspace);
  await fireEvent.submit(view.container.querySelector("form")!);
  return view;
}
function success(
  workspace_id: string,
  replayed = false,
  repository_key = "tools",
) {
  return Response.json({ workspace_id, repository_key, replayed }, {
    status: replayed ? 200 : 201,
  });
}

test("confirmed creation survives a thrown refresh and read-only retry", async () => {
  post.mockResolvedValue(success("team"));
  let reject!: (error: Error) => void;
  refresh.mockImplementationOnce(() =>
    new Promise<void>((_, fail) => {
      reject = fail;
    })
  );
  await submit("team");
  await screen.findByText(/Refreshing repository/);
  expect(screen.queryByText(/Repository created/)).toBeNull();
  expect(screen.queryByText("Adding…")).toBeNull();
  reject(new Error("/private/token"));
  expect((await screen.findByRole("alert")).textContent).toMatch(
    /tools.*Repository created.*could not be refreshed/,
  );
  await fireEvent.click(
    await screen.findByRole("button", { name: "Retry list" }),
  );
  await screen.findByRole("button", { name: "Refresh list" });
  expect(screen.getByText(/Repository created/).textContent).toContain("tools");
  expect(document.body.textContent).not.toContain("/private");
  expect(refresh).toHaveBeenCalledTimes(2);
  expect(post).toHaveBeenCalledTimes(1);
});

test("late receipt is available on return, not to other scopes or as navigation refresh", async () => {
  let resolve!: (value: Response) => void;
  post.mockImplementation(() =>
    new Promise<Response>((done) => {
      resolve = done;
    })
  );
  const view = await submit("original");
  view.unmount();
  resolve(success("original", true));
  const next = render(PageContent, { data: data("other") });
  await next.rerender({ data: data("original", false) });
  expect(screen.queryByText(/matching registration/)).toBeNull();
  expect(screen.queryByRole("button", { name: "Add Repository" })).toBeNull();
  await next.rerender({ data: data("original") });
  await screen.findByText(/matching registration/);
  expect(refresh).not.toHaveBeenCalled();
  await next.rerender({ data: data("other") });
  expect(screen.queryByText(/matching registration/)).toBeNull();
  await next.rerender({
    data: { ...data("original"), authentication: "different" },
  });
  expect(screen.queryByText(/matching registration/)).toBeNull();
});

for (
  const [workspace, reply] of [
    ["ambiguous", () =>
      Promise.resolve(
        new Response(
          '{"workspace_id":"ambiguous","repository_key":"different","repository_key":"tools","replayed":false}',
          { status: 201, headers: { "content-type": "application/json" } },
        ),
      )],
    [
      "mismatch",
      () =>
        Promise.resolve(
          Response.json({
            workspace_id: "mismatch",
            repository_key: "tools",
            replayed: false,
          }, { status: 202 }),
        ),
    ],
    [
      "unexpected-error",
      () =>
        Promise.resolve(
          Response.json({
            error: "invalid",
            message: "/private/token",
            diagnostics: [],
          }, { status: 400 }),
        ),
    ],
    ["lost", () => Promise.reject(new Error("/private/token"))],
    [
      "wrong-key",
      () => Promise.resolve(success("wrong-key", false, "unrelated")),
    ],
    ["wrong-workspace", () => Promise.resolve(success("elsewhere"))],
    ["broken", () =>
      Promise.resolve(
        Response.json({ message: "/private/token" }, { status: 400 }),
      )],
  ] as const
) {
  test(`${workspace}: unknown is not rejection or success, retry reads only`, async () => {
    post.mockImplementation(reply);
    const view = await submit(workspace);
    await fireEvent.click(
      await screen.findByRole("button", { name: "Refresh list" }),
    );
    expect(screen.getByRole("alert").textContent).toContain("outcome unknown");
    expect(document.body.textContent).not.toContain("/private");
    expect(post).toHaveBeenCalledTimes(1);
    expect(refresh).toHaveBeenCalledTimes(1);
    await fireEvent.click(
      screen.getByRole("button", { name: "Add Repository" }),
    );
    await fireEvent.input(screen.getByLabelText(/Repository key/), {
      target: { value: "tools" },
    });
    await fireEvent.submit(view.container.querySelector("form")!);
    expect(post).toHaveBeenCalledTimes(1);
  });
}

test("validated rejection keeps the editable draft without publishing the error body", async () => {
  post.mockResolvedValue(
    Response.json({
      error: "Bad Request",
      message: "/private/token",
      diagnostics: [],
    }, {
      status: 400,
    }),
  );
  await submit("invalid");
  expect((await screen.findByRole("alert")).textContent).toContain("rejected");
  expect(document.body.textContent).not.toContain("/private");
  expect((screen.getByLabelText(/^Source/) as HTMLInputElement).value).toBe(
    "/private/source",
  );
  expect(screen.queryByText("Refresh list")).toBeNull();
  await fireEvent.input(screen.getByLabelText(/^Source/), {
    target: { value: "corrected" },
  });
  expect(screen.queryByRole("alert")).toBeNull();
  expect(refresh).not.toHaveBeenCalled();
});

test("resolved list error keeps the receipt through GET recovery and respects permission loss", async () => {
  post.mockResolvedValue(success("recover"));
  const view = await submit("recover");
  await screen.findByText(/Repository created/);
  await view.rerender({
    data: { ...data("recover"), repositories: null, repositoriesStatus: 503 },
  });
  expect(screen.getByRole("alert").textContent).toContain("503");
  expect(screen.getByText(/Repository created/)).toBeTruthy();
  await fireEvent.click(screen.getByRole("button", { name: "Retry list" }));
  await view.rerender({ data: data("recover", false) });
  expect(screen.queryByRole("button", { name: "Add Repository" })).toBeNull();
  expect(screen.queryByText(/Repository created/)).toBeNull();
  await view.rerender({ data: data("recover") });
  expect(screen.getByText(/Repository created/)).toBeTruthy();
  expect(refresh).toHaveBeenCalledTimes(2);
  expect(post).toHaveBeenCalledTimes(1);
});

async function loaded(workspaceId: string, manage = true) {
  const result = await load(
    {
      url,
      params: { workspaceId },
      parent: async () => ({}),
      fetch: async () =>
        Response.json({
          workspace_id: workspaceId,
          items: [],
          diagnostics: [],
          source: "fixture",
        }),
    } as unknown as Parameters<typeof load>[0],
  ).deferredPage;
  if (!result.ok) throw Error("Load failed");
  return { ...data(workspaceId, manage), ...result.data };
}
function switchSession(notify = true) {
  const key = "yoi.browser-auth-generation";
  const newValue = JSON.stringify({
    id: crypto.randomUUID(),
    reason: "authentication",
  });
  localStorage.setItem(key, newValue);
  if (notify) {
    window.dispatchEvent(new StorageEvent("storage", { key, newValue }));
  }
  expect(browserSession.snapshot.kind).toBe("ready");
}
for (const notify of [true, false]) {
  test(`a changed authentication stamp blocks submission (notification: ${notify})`, async () => {
    const view = await draft("before");
    const form = view.container.querySelector("form")!;
    switchSession(notify);
    await fireEvent.submit(form);
    expect(post).not.toHaveBeenCalled();
    expect(screen.queryByLabelText(/^Source/)).toBeNull();
    expect(screen.getByRole("button", { name: "Refresh access" })).toBeTruthy();
  });
}

test("late success is hidden until the same authentication and current Workspace authority are read again", async () => {
  let finish!: (r: Response) => void;
  post.mockImplementation(() =>
    new Promise((resolve) => {
      finish = resolve;
    })
  );
  const view = await submit("late");
  switchSession();
  await tick();
  expect(screen.queryByText(/Registering/)).toBeNull();
  const response = success("late");
  finish(response);
  await response.clone().text();
  await tick();
  expect(screen.queryByText(/Repository created/)).toBeNull();
  expect(refresh).not.toHaveBeenCalled();
  await fireEvent.click(screen.getByRole("button", { name: "Refresh access" }));
  expect(refresh).toHaveBeenCalledTimes(1);
  await verify("other");
  await view.rerender({ data: await loaded("late") });
  expect(screen.queryByText(/Repository created/)).toBeNull();
  await verify();
  expect(screen.queryByText(/Repository created/)).toBeNull();
  await view.rerender({ data: await loaded("late", false) });
  expect(screen.queryByText(/Repository created/)).toBeNull();
  await view.rerender({ data: await loaded("late") });
  await screen.findByText(/Repository created/);
  expect(post).toHaveBeenCalledTimes(1);
});

test("a remounted page fences late success even before the storage notification", async () => {
  let finish!: (response: Response) => void;
  post.mockImplementationOnce(() =>
    new Promise((resolve) => {
      finish = resolve;
    })
  );
  const original = await submit("return");
  original.unmount();
  await verify();
  const view = render(PageContent, { data: await loaded("return") });
  expect(screen.getByText(/Registering/)).toBeTruthy();
  switchSession(false);
  finish(success("return"));
  const retry = await screen.findByRole("button", { name: "Refresh access" });
  expect(screen.queryByText(/Repository created/)).toBeNull();
  expect(refresh).not.toHaveBeenCalled();
  await fireEvent.click(retry);
  await verify();
  await view.rerender({ data: await loaded("return", false) });
  expect(screen.queryByText(/Repository created/)).toBeNull();
  await view.rerender({ data: await loaded("return") });
  expect(screen.getByText(/Repository created/)).toBeTruthy();
  expect(post).toHaveBeenCalledTimes(1);
  expect(refresh).toHaveBeenCalledTimes(1);
});

for (
  const [status, error] of [[401, "Unauthorized"], [403, "Forbidden"]] as const
) {
  test(`${status}: hide stale access without automatically reloading`, async () => {
    const workspace = `denied-${status}`;
    post.mockResolvedValue(
      Response.json({ error, message: "/private/token", diagnostics: [] }, {
        status,
      }),
    );
    const view = await submit(workspace);
    expect((await screen.findByRole("alert")).textContent).toContain(
      "Registration denied",
    );
    expect(document.body.textContent).not.toMatch(
      /tools|private|No Repositories/,
    );
    expect(screen.queryByRole("button", { name: "Add Repository" })).toBeNull();
    expect(refresh).not.toHaveBeenCalled();
    await fireEvent.click(
      screen.getByRole("button", { name: "Refresh access" }),
    );
    // Routerは遷移に追い越されると新しいpropsを適用しないままresolveする。
    await screen.findByText("Access could not be verified.");
    expect(screen.queryByRole("button", { name: "Add Repository" })).toBeNull();
    expect(document.body.textContent).not.toContain("No Repositories");
    const manage = status === 403;
    refresh.mockImplementationOnce(async () => {
      await view.rerender({ data: data(workspace, manage) });
    });
    await fireEvent.click(
      screen.getByRole("button", { name: "Refresh access" }),
    );
    await screen.findByText("No Repositories are registered.");
    expect(screen.queryByRole("alert")).toBeNull();
    expect(Boolean(screen.queryByRole("button", { name: "Add Repository" })))
      .toBe(manage);
    expect(refresh).toHaveBeenCalledTimes(2);
    expect(post).toHaveBeenCalledTimes(1);
  });
}

for (const replayed of [true, false]) {
  test(`listed registration replaces feedback, including after recovery (existing: ${replayed})`, async () => {
    const workspace = `listed-${replayed}`;
    post.mockResolvedValue(success(workspace, replayed));
    const view = await submit(workspace);
    await vi.waitFor(() => expect(refresh).toHaveBeenCalledTimes(1));
    const failed = {
      ...data(workspace),
      repositories: null,
      repositoriesStatus: 503,
    };
    if (replayed) {
      await view.rerender({ data: failed });
      expect(screen.getByRole("alert").textContent).toMatch(
        /matching registration.*unavailable/,
      );
      await fireEvent.click(screen.getByRole("button", { name: "Retry list" }));
    }
    const listed = data(workspace);
    listed.repositories!.items.push(
      {
        kind: "git",
        provider: "git",
        record_authority: "fixture",
        source_fingerprint: "example",
        observed_status: "unverified",
        repository_key: "tools",
        source: { kind: "ssh", uri: "ssh://git@example.test/tools.git" },
      },
    );
    await view.rerender({ data: listed });
    expect(screen.getByRole("link", { name: "tools" })).toBeTruthy();
    expect(
      screen.queryByText(
        /Repository created|matching registration|Refresh list|Retry list/,
      ),
    ).toBeNull();
    await view.rerender({ data: failed });
    expect(screen.getByRole("alert").textContent).not.toContain("tools");
    expect(post).toHaveBeenCalledTimes(1);
    expect(refresh).toHaveBeenCalledTimes(replayed ? 2 : 1);
  });
}
