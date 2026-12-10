// @vitest-environment happy-dom
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/svelte";
import { type ComponentProps, tick } from "svelte";
import { afterEach, expect, test, vi } from "vitest";
import type {
  TicketBrowseQueryItem,
  TicketBrowseQueryResponse,
} from "#lib/generated/ticket-api.ts";
import { loadJson, workspaceApiPath } from "#lib/workspace/api/http.ts";
import { loadWorkspaceRepositoryList } from "#lib/workspace/api/repositories.ts";
import { parseBrowserWorkspaceOrchestratorResponse } from "#lib/workspace/api/workers.ts";
import { compileTicketSearch } from "#lib/workspace/tickets/ticket-search.ts";
import TicketsPage from "./PageContent.svelte";
import { load } from "./+page.ts";
import { goto, invalidateAll } from "$app/navigation";

vi.mock("$app/navigation", () => ({ goto: vi.fn(async () => {}), invalidateAll: vi.fn(async () => {}) }));
type Data = ComponentProps<typeof TicketsPage>["data"];

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((yes, no) => {
    resolve = yes;
    reject = no;
  });
  return { promise, resolve, reject };
}
function ticket(id = "1", title = "First ticket"): TicketBrowseQueryItem {
  return {
    id,
    resource_key: `T-${id}`,
    title,
    state: "open",
    updated_at: null,
    tags: [],
    current_closure: null,
    assignment_tracking: [],
  };
}
function browse(
  items = [ticket()],
  number = 1,
  total = items.length,
): TicketBrowseQueryResponse {
  return {
    items,
    record_authority: "sqlite",
    state_totals: { open: total, closed: 1000 },
    pagination: { page_number: number, page_size: 30, total_items: total, total_pages: Math.max(1, Math.ceil(total / 30)) },
    page: {
      has_more: number < Math.ceil(total / 30),
      next_cursor: null,
      limit: 30,
      returned: items.length,
      sort: "updated_desc",
      source_limit: null,
      source_truncated: false,
    },
  };
}
function data(
  workspaceId = "workspace-a",
  result = browse(),
  search = "state:open",
): Data {
  return {
    workspaceId,
    search,
    queryString: new URLSearchParams({ q: search }).toString(),
    queryRequest: compileTicketSearch(search, []),
    tickets: { data: result, error: null },
  } as Data;
}
function status(workspaceId = "workspace-a", online = true) {
  return {
    workspace_id: workspaceId,
    online,
    disposition: "observed",
    worker: null,
    diagnostics: [],
  };
}
function repositories(workspaceId = "workspace-a") {
  return {
    workspace_id: workspaceId,
    items: [],
    source: "sqlite",
    diagnostics: [],
  };
}
function requests(routes: Record<string, () => Promise<Response>>) {
  const request = vi.fn(
    (input: RequestInfo | URL, _init?: RequestInit): Promise<Response> => {
      const route = routes[String(input)];
      if (!route) throw new Error(`Unexpected request: ${input}`);
      return route();
    },
  );
  vi.stubGlobal("fetch", request);
  return request;
}
async function loadPage(
  fetchFn: typeof fetch,
  workspaceId = "workspace-a",
  search = "state:open",
  pageNumber = 1,
) {
  const result = await load(
    {
      parent: async () => ({}),
      fetch: fetchFn,
      params: { workspaceId },
      url: new URL(
        `https://example.test/w/${workspaceId}/tickets?q=${
          encodeURIComponent(search)
        }${pageNumber > 1 ? "&page=" + pageNumber : ""}`,
      ),
    } as Parameters<typeof load>[0],
  ).deferredPage;
  if (!result.ok) throw new Error(result.failure.message);
  return result.data as Data;
}
// Let response body decoding and Svelte effects finish before negative stale-result assertions.
async function flushResponses() {
  await new Promise((resolve) => setTimeout(resolve, 0));
  await tick();
}
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.clearAllMocks();
});

test("actual loader posts browse only; no singleton status request or startup UI and repositories stay lazy", async () => {
  const rows = deferred<Response>();
  const orchestrator = deferred<Response>();
  const repos = deferred<Response>();
  const request = requests({
    "/api/w/workspace-a/tickets/browse": () => rows.promise,
    "/api/w/workspace-a/orchestrator": () => orchestrator.promise,
    "/api/w/workspace-a/repositories": () => repos.promise,
  });
  const pending = loadPage(request);
  await waitFor(() => expect(request).toHaveBeenCalledTimes(1));
  expect(request.mock.calls[0][0]).toBe("/api/w/workspace-a/tickets/browse");
  expect(request.mock.calls[0][1]?.method).toBe("POST");
  expect(JSON.parse(String(request.mock.calls[0][1]?.body))).toEqual(
    { ...compileTicketSearch("state:open", []), page_number: 1 },
  );
  rows.resolve(Response.json(browse()));
  const view = render(TicketsPage, { data: await pending });
  expect(await screen.findByText("First ticket")).toBeTruthy();
  expect(view.container.querySelector(".orchestrator-status")).toBeNull();
  expect(screen.queryByRole("button", { name: "Start Orchestrator" })).toBeNull();
  expect(request.mock.calls.map(([path]) => path)).toEqual(["/api/w/workspace-a/tickets/browse"]);
  await fireEvent.click(screen.getByRole("button", { name: "Add Ticket" }));
  expect(
    request.mock.calls.filter(([path]) =>
      String(path).endsWith("/repositories")
    ),
  ).toHaveLength(1);
  expect(screen.getByText("Loading repositories…")).toBeTruthy();
  expect(screen.getByText("First ticket")).toBeTruthy();
  repos.resolve(Response.json(repositories()));
  orchestrator.resolve(Response.json(status()));
  expect(screen.queryByText("Online")).toBeNull();
});

test("lazy repository HTTP failure is visible and retry enables targetless creation without reloading tickets", async () => {
  const first = deferred<Response>();
  const retry = deferred<Response>();
  const repoRequest = vi.fn().mockReturnValueOnce(first.promise)
    .mockReturnValueOnce(retry.promise);
  const request = requests({
    "/api/w/workspace-a/orchestrator": async () => Response.json(status()),
    "/api/w/workspace-a/repositories": repoRequest,
  });
  render(TicketsPage, { data: data() });
  expect(repoRequest).not.toHaveBeenCalled();
  await fireEvent.click(screen.getByRole("button", { name: "Add Ticket" }));
  await fireEvent.input(screen.getByLabelText("Title"), {
    target: { value: "New title" },
  });
  expect(
    (screen.getByRole("button", { name: "Create Ticket" }) as HTMLButtonElement)
      .disabled,
  ).toBe(true);
  first.resolve(new Response("private failure body", { status: 503 }));
  expect(await screen.findByRole("alert")).toHaveProperty(
    "textContent",
    "Repositories: Repository API request failed with HTTP 503",
  );
  expect(screen.queryByText(/private failure body/)).toBeNull();
  await fireEvent.click(
    screen.getByRole("button", { name: "Retry repositories" }),
  );
  expect(repoRequest).toHaveBeenCalledTimes(2);
  expect(screen.getByText("Loading repositories…")).toBeTruthy();
  retry.resolve(Response.json(repositories()));
  await waitFor(() =>
    expect(
      (screen.getByRole("button", {
        name: "Create Ticket",
      }) as HTMLButtonElement).disabled,
    ).toBe(false)
  );
  expect(screen.queryByRole("alert")).toBeNull();
  expect(screen.getByText("First ticket")).toBeTruthy();
  await fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
  await fireEvent.click(screen.getByRole("button", { name: "Add Ticket" }));
  expect(repoRequest).toHaveBeenCalledTimes(2);
  expect(request.mock.calls.some(([path]) => String(path).includes("/tickets")))
    .toBe(false);
});

test("no singleton status is read even if the compatibility endpoint would fail", async () => {
  const request = requests({ "/api/w/workspace-a/orchestrator": async () => { throw new Error("No singleton"); } });
  render(TicketsPage, { data: data() });
  await flushResponses();
  expect(request).not.toHaveBeenCalled();
  expect(screen.getByText("First ticket")).toBeTruthy();
  expect(screen.queryByText("Checking…")).toBeNull();
});

test("late prior-Workspace status and repository responses cannot replace current state or finish its pending load", async () => {
  const oldStatus = deferred<Response>();
  const oldRepos = deferred<Response>();
  const newStatus = deferred<Response>();
  const newRepos = deferred<Response>();
  requests({
    "/api/w/workspace-a/orchestrator": () => oldStatus.promise,
    "/api/w/workspace-a/repositories": () => oldRepos.promise,
    "/api/w/workspace-b/orchestrator": () => newStatus.promise,
    "/api/w/workspace-b/repositories": () => newRepos.promise,
  });
  const view = render(TicketsPage, { data: data() });
  await fireEvent.click(screen.getByRole("button", { name: "Add Ticket" }));
  await view.rerender({
    data: data(
      "workspace-b",
      browse([ticket("2", "Current Workspace ticket")]),
    ),
  });
  expect(screen.queryByText("New Ticket")).toBeNull();
  expect(screen.queryByText("First ticket")).toBeNull();
  await fireEvent.click(screen.getByRole("button", { name: "Add Ticket" }));
  await fireEvent.input(screen.getByLabelText("Title"), {
    target: { value: "Current draft" },
  });
  oldStatus.resolve(Response.json(status("workspace-a", false)));
  oldRepos.resolve(Response.json(repositories("workspace-a")));
  await flushResponses();
  expect(screen.queryByText("Checking…")).toBeNull();
  expect(screen.queryByText("Offline")).toBeNull();
  expect(screen.getByText("Loading repositories…")).toBeTruthy();
  expect(
    (screen.getByRole("button", { name: "Create Ticket" }) as HTMLButtonElement)
      .disabled,
  ).toBe(true);
  expect(screen.getByText("Current Workspace ticket")).toBeTruthy();
  newStatus.resolve(Response.json(status("workspace-b")));
  newRepos.resolve(Response.json(repositories("workspace-b")));
  expect(screen.queryByText("Online")).toBeNull();
  await waitFor(() =>
    expect(
      (screen.getByRole("button", {
        name: "Create Ticket",
      }) as HTMLButtonElement).disabled,
    ).toBe(false)
  );
  expect((screen.getByLabelText("Title") as HTMLInputElement).value).toBe(
    "Current draft",
  );
});

test("state counts and page links preserve query parameters; new search resets page", async () => {
  const initial = { ...data("workspace-a", browse([ticket()], 3, 300), "state:open parent:none HTTP"), queryString: "q=state%3Aopen+parent%3Anone+HTTP&page=3&sort=updated_desc&extra=keep" };
  const view = render(TicketsPage, { data: initial });
  expect(screen.getByRole("link", { name: "Open: 300" }).getAttribute("aria-current")).toBe("page");
  const closed = new URL(screen.getByRole("link", { name: "Closed: 1,000" }).getAttribute("href")!, "https://example.test");
  expect(closed.searchParams.get("q")).toBe("parent:none HTTP state:closed");
  expect(closed.searchParams.has("page")).toBe(false);
  expect(closed.searchParams.get("extra")).toBe("keep");
  const next = new URL(screen.getByRole("link", { name: "Next page" }).getAttribute("href")!, "https://example.test");
  expect(next.searchParams.get("page")).toBe("4");
  expect(next.searchParams.get("q")).toBe(initial.search);
  expect(screen.getByRole("link", { name: "Page 3" }).getAttribute("aria-current")).toBe("page");
  expect(view.container.querySelector(".ticket-page-ellipsis")).toBeTruthy();
  await fireEvent.input(screen.getByRole("searchbox", { name: "Search tickets" }), { target: { value: "state:closed" } });
  await fireEvent.submit(screen.getByRole("form", { name: "Search tickets" }));
  const [href] = vi.mocked(goto).mock.calls.at(-1)!;
  expect(new URL(String(href), "https://example.test").searchParams.get("page")).toBe(null);
  expect(new URL(String(href), "https://example.test").searchParams.get("extra")).toBe("keep");
});

test("page replacement retains server order without appended rows; single/empty page disables both directions", async () => {
  const view = render(TicketsPage, { data: data("workspace-a", browse([ticket()], 1, 40)) });
  expect(screen.queryByRole("link", { name: "Previous page" })).toBeNull();
  await view.rerender({ data: data("workspace-a", browse([ticket("3", "Last"), ticket("2", "Before")], 2, 40)) });
  expect(screen.queryByText("First ticket")).toBeNull();
  expect([...view.container.querySelectorAll(".ticket-list-title")].map((node) => node.textContent)).toEqual(["Last", "Before"]);
  expect(screen.queryByRole("link", { name: "Next page" })).toBeNull();
  await view.rerender({ data: data("workspace-a", browse([], 1, 0)) });
  expect(screen.getByText("No tickets match this query.")).toBeTruthy();
  expect(screen.getByRole("link", { name: "Open: 0" })).toBeTruthy();
  expect(screen.queryByRole("link", { name: "Previous page" })).toBeNull();
  expect(screen.queryByRole("link", { name: "Next page" })).toBeNull();
});

test("failed totals are unavailable, never loaded-count or zero, and retry retains the URL", async () => {
  const failed = { ...data(), tickets: { data: null, error: "HTTP 503" } };
  render(TicketsPage, { data: failed });
  expect(screen.getByRole("link", { name: "Open: —" })).toBeTruthy();
  expect(screen.queryByRole("link", { name: "Open: 0" })).toBeNull();
  expect(screen.queryByRole("navigation", { name: "Ticket pages" })).toBeNull();
  await fireEvent.click(screen.getByRole("button", { name: "Retry" }));
  expect(invalidateAll).toHaveBeenCalledTimes(1);
  expect(goto).not.toHaveBeenCalled();
});

test("controlled loader-to-component timing isolates the former blocking Promise.all dependency gate", async () => {
  // A local dependency-gating comparison, NOT a production latency benchmark.
  // Both arms use the actual current browse loader/parser and real Svelte component.
  // The baseline restores only the old Promise.all wait for status + repositories;
  // it deliberately does not emulate the old enriched query's backend work.
  const delays = { tickets: 20, secondary: 100 };
  const measurements: Record<string, number> = {};
  for (const blocking of [true, false]) {
    const outstanding: Promise<Response>[] = [];
    const delayed = (payload: unknown, ms: number) => {
      const promise = new Promise<Response>((resolve) =>
        setTimeout(() => resolve(Response.json(payload)), ms)
      );
      outstanding.push(promise);
      return promise;
    };
    const request = requests({
      "/api/w/workspace-a/tickets/browse": () =>
        delayed(browse(), delays.tickets),
      "/api/w/workspace-a/orchestrator": () =>
        delayed(status(), delays.secondary),
      "/api/w/workspace-a/repositories": () =>
        delayed(repositories(), delays.secondary),
    });
    const start = performance.now();
    const page = blocking
      ? (await Promise.all([
        loadPage(request),
        loadJson(
          request,
          workspaceApiPath("workspace-a", "/orchestrator"),
          undefined,
          parseBrowserWorkspaceOrchestratorResponse,
        ),
        loadWorkspaceRepositoryList(request, "workspace-a"),
      ]))[0]
      : await loadPage(request);
    render(TicketsPage, { data: page });
    expect(await screen.findByText("First ticket")).toBeTruthy();
    measurements[blocking ? "blockingBaselineMs" : "actualLoaderMs"] = Number(
      (performance.now() - start).toFixed(2),
    );
    if (!blocking) {
      expect(
        request.mock.calls.some(([path]) =>
          String(path).endsWith("/repositories")
        ),
      ).toBe(false);
    }
    cleanup();
    await Promise.all(outstanding);
    await flushResponses();
  }
  // No speed threshold: scheduler noise must not turn this into a flaky performance gate.
  console.info(
    "Controlled mocked loader-to-component timing (not production):",
    JSON.stringify({ delaysMs: delays, ...measurements }),
  );
});

test("actual loader requests an arbitrary numbered page with unchanged bounded filters instead of walking cursors", async () => {
  const request = requests({ "/api/w/workspace-a/tickets/browse": async () => Response.json(browse([ticket("99")], 4, 300)) });
  const result = await loadPage(request, "workspace-a", "state:closed parent:none words", 4);
  expect(request).toHaveBeenCalledTimes(1);
  const body = JSON.parse(String(request.mock.calls[0][1]?.body));
  expect(body.page_number).toBe(4);
  expect(body.cursor).toBeNull();
  expect(body.limit).toBe(30);
  expect(body.states).toEqual(["closed"]);
  expect(body.parent).toEqual({ kind: "none" });
  expect(body.query).toBe("words");
  expect(result.tickets.data?.items.map((row) => row.id)).toEqual(["99"]);
});
