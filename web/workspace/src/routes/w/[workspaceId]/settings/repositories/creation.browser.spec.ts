// @vitest-environment happy-dom
import { cleanup, fireEvent, render, screen } from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import type { ComponentProps } from "svelte";
import PageContent from "./PageContent.svelte";

// POSTは実client/decoderを通す。Routerの再取得と認証済みsessionだけを置き換える。
const refresh = vi.hoisted(() => vi.fn(async () => {}));
vi.mock(
  "#lib/workspace/navigation/refresh.ts",
  () => ({ refreshPageData: refresh }),
);
vi.mock("#lib/workspace/auth/session-state.ts", () => ({
  browserSession: {
    subscribe(fn: (s: unknown) => void) {
      fn({ kind: "ready", value: { authentication_reference: "login" } });
      return () => {};
    },
  },
}));
const post = vi.fn<typeof fetch>();
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.resetAllMocks();
});
function data(workspaceId: string, manage = true) {
  return {
    authentication: "login",
    workspaceId,
    workspace: {
      workspace_id: workspaceId,
      permissions: { manage_repositories: manage },
    },
    repositories: { workspace_id: workspaceId, items: [] },
  } as unknown as ComponentProps<typeof PageContent>["data"];
}
async function submit(workspace: string) {
  vi.stubGlobal("fetch", post);
  const view = render(PageContent, { data: data(workspace) });
  await fireEvent.click(screen.getByRole("button", { name: "Add Repository" }));
  await fireEvent.input(screen.getByLabelText(/Repository key/), {
    target: { value: "tools" },
  });
  await fireEvent.input(screen.getByLabelText(/^Source/), {
    target: { value: "/private/source" },
  });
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
  await screen.findByText(/Repository created/);
  expect(screen.getByText(/Refreshing repository/)).toBeTruthy();
  expect(screen.queryByText("Adding…")).toBeNull();
  reject(new Error("/private/token"));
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
