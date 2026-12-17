// @vitest-environment happy-dom
import { cleanup, fireEvent, render, waitFor } from "@testing-library/svelte";
import type { ComponentProps } from "svelte";
import { afterEach, expect, test, vi } from "vitest";
import type {
  TicketBrowseQueryItem,
  TicketChildrenPage,
  TicketDetail,
  TicketLinkSummary,
} from "#lib/generated/ticket-api.ts";
import { fixtureDetail } from "#lib/workspace/home/dashboard.test-fixtures.ts";
import TicketHierarchy from "./TicketHierarchy.svelte";

const session = vi.hoisted(() => ({
  snapshot: {kind:"ready",value:{actor:{account_id:"alice"},authentication_reference:"auth-a"}},
  verifiedGeneration: 1,
  subscribe(listener: () => void) { listener(); return () => {}; },
}));
vi.mock("#lib/workspace/auth/session-state.ts", () => ({browserSession:session}));

// 本番のcomponent/controller/clientを接続し、HTTP境界だけを置換する。
// DOM操作の検証であり、実Backendの認可や実描画の確認ではない。
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  sessionStorage.clear();
});
const parent = {
  id: "parent-id",
  resource_key: "T-8",
  title: "Parent work",
  state: "closed",
  closure_reason: "not_planned",
} as const;
const candidate: TicketLinkSummary = {
  id: "candidate-id",
  resource_key: "T-9",
  title: "Existing work",
  state: "open",
  closure_reason: null,
};
const child: TicketLinkSummary = {
  id: "child-id",
  resource_key: "T-10",
  title: "Child work",
  state: "open",
  closure_reason: null,
};
function detail(canSetParent = false): TicketDetail {
  const ticket = fixtureDetail("T-1");
  return {
    ...ticket,
    action_eligibility: {
      ...ticket.action_eligibility,
      can_set_parent: canSetParent,
    },
    parent_link: {
      ticket_id: ticket.id,
      observation: {
        parent_ticket_id: parent.id,
        last_operation_key: "parent-1",
      },
      parent,
    },
  };
}
function children(
  ticket: TicketDetail,
  items: TicketLinkSummary[] = [],
  cursor: string | null = null,
): TicketChildrenPage {
  return {
    parent_ticket_id: ticket.id,
    items,
    next_cursor: cursor,
    has_more: cursor !== null,
  };
}
function reads(ticket: TicketDetail, path: string): Response {
  if (path.endsWith("/parent")) return Response.json(ticket.parent_link);
  if (path.includes("/children?")) return Response.json(children(ticket));
  if (path.endsWith("/tickets/browse")) {
    return Response.json({
      record_authority: "sqlite",
      state_totals: { open: 1, closed: 0 },
      pagination: null,
      items: [{
        id: candidate.id,
        resource_key: candidate.resource_key,
        title: candidate.title,
        state: candidate.state,
        updated_at: ticket.updated_at,
        tags: [],
        current_closure: null,
      } satisfies TicketBrowseQueryItem],
      page: {
        has_more: false,
        next_cursor: null,
        returned: 1,
        limit: 20,
        sort: "updated_desc",
        source_truncated: false,
      },
    });
  }
  throw new Error(`Unexpected request ${path}`);
}
function mount(props: ComponentProps<typeof TicketHierarchy>) {
  return render(TicketHierarchy, props);
}
async function chooseCandidate(view: ReturnType<typeof mount>) {
  await fireEvent.input(view.getByLabelText("Search existing Tickets"), {
    target: { value: "Existing" },
  });
  await fireEvent.click(view.getByRole("button", { name: "Search Tickets" }));
  await waitFor(() =>
    expect(view.getByRole("radio", { name: /T-9 Existing work/ })).toBeTruthy()
  );
  await fireEvent.click(view.getByRole("radio", { name: /T-9 Existing work/ }));
}
function expectNoReload(view: ReturnType<typeof mount>) {
  expect(view.queryByRole("button", { name: "Reread parent" })).toBeNull();
  expect(view.queryByRole("button", { name: "Refresh children" })).toBeNull();
  expect(view.queryByRole("button", { name: /Retry loading/ })).toBeNull();
  expect(view.queryByRole("link", { name: "View children in Ticket search" }))
    .toBeNull();
}

test("read-only hierarchy preserves canonical links and non-success closure reasons without mutation or reload actions", async () => {
  const ticket = detail();
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL) => reads(ticket, String(input))),
  );
  const view = render(TicketHierarchy, {
    workspaceId: "ws",
    routeTicketId: ticket.id,
    ticket,
  });
  await waitFor(() => expect(view.getByText("No children.")).toBeTruthy());
  expect(view.getByRole("link", {
    name: /T-8 Parent work closed · not_planned/,
  }).getAttribute("href")).toBe("/w/ws/tickets/T-8-parent-work");
  expect(view.queryByRole("button")).toBeNull();
  expect(view.queryByRole("group", { name: "Edit parent" })).toBeNull();
  expectNoReload(view);
});

test("empty hierarchy waits for children before showing an empty state and offers only parent editing", async () => {
  const ticket = detail(true);
  ticket.parent_link = {
    ticket_id: ticket.id,
    observation: { parent_ticket_id: null, last_operation_key: null },
    parent: null,
  };
  let resolve!: (response: Response) => void;
  const pending = new Promise<Response>((done) => { resolve = done; });
  vi.stubGlobal("fetch", vi.fn((input: RequestInfo | URL) => {
    const path = String(input);
    return path.includes("/children?") ? pending : Promise.resolve(reads(ticket, path));
  }));
  const view = render(TicketHierarchy, {
    workspaceId: "ws",
    routeTicketId: ticket.id,
    ticket,
  });
  await waitFor(() => expect(view.getByText("Loading children…")).toBeTruthy());
  expect(view.queryByText("No children.")).toBeNull();
  resolve(Response.json(children(ticket)));
  await waitFor(() => {
    expect(view.getByText("No children.")).toBeTruthy();
    expect(view.getByText("No parent.")).toBeTruthy();
    expect(view.getByRole("button", { name: "Set parent" }).hasAttribute("disabled"))
      .toBe(false);
  });
  expect(view.getAllByRole("button")).toHaveLength(1);
  expect(view.queryByRole("heading", { name: "Children" })).toBeNull();
  expectNoReload(view);
});

test("parent editing has an explicit cancel that clears only the draft and restores focus", async () => {
  const ticket = detail(true);
  const fetcher = vi.fn(async (input: RequestInfo | URL, _init?: RequestInit) => reads(ticket, String(input)));
  vi.stubGlobal("fetch", fetcher);
  const view = render(TicketHierarchy, {
    workspaceId: "ws",
    routeTicketId: ticket.id,
    ticket,
  });
  await waitFor(() => expect(view.getByText("No children.")).toBeTruthy());
  expect(view.queryByLabelText("Search existing Tickets")).toBeNull();
  await fireEvent.click(view.getByRole("button", { name: "Edit parent" }));
  await waitFor(() =>
    expect(document.activeElement).toBe(view.getByLabelText("Search existing Tickets"))
  );
  await chooseCandidate(view);
  await fireEvent.input(view.getByLabelText("Ticket reference"), {
    target: { value: "T-42" },
  });
  await fireEvent.click(view.getByRole("button", { name: "Cancel" }));
  expect(view.queryByRole("group", { name: "Edit parent" })).toBeNull();
  await waitFor(() =>
    expect(document.activeElement).toBe(view.getByRole("button", { name: "Edit parent" }))
  );
  await fireEvent.click(view.getByRole("button", { name: "Edit parent" }));
  expect((view.getByLabelText("Search existing Tickets") as HTMLInputElement).value).toBe("");
  expect((view.getByLabelText("Ticket reference") as HTMLInputElement).value).toBe("");
  expect(view.queryByRole("radio")).toBeNull();
  expect(fetcher.mock.calls.every(([, init]) => (init as RequestInit | undefined)?.method !== "PUT"))
    .toBe(true);
});

test.each(["ticket", "refreshToken"] as const)(
  "%s change refreshes both relations while retaining parent drafts and uses the complete newly observed CAS",
  async (changedProp) => {
    const ticket = detail(true);
    let observed = ticket.parent_link;
    let page = children(ticket);
    const bodies: string[] = [];
    vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const path = String(input);
      if (init?.method === "PUT") {
        bodies.push(String(init.body));
        const body = JSON.parse(String(init.body));
        observed = {
          ticket_id: ticket.id,
          observation: { parent_ticket_id: candidate.id, last_operation_key: body.operation_key },
          parent: candidate,
        };
        return Response.json(observed);
      }
      if (path.endsWith("/parent")) return Response.json(observed);
      if (path.includes("/children?")) return Response.json(page);
      return reads(ticket, path);
    }));
    const token = {};
    const view = render(TicketHierarchy, {
      workspaceId: "ws",
      routeTicketId: ticket.id,
      ticket,
      refreshToken: token,
    });
    await waitFor(() => expect(view.getByText("No children.")).toBeTruthy());
    await fireEvent.click(view.getByRole("button", { name: "Edit parent" }));
    await chooseCandidate(view);
    await fireEvent.input(view.getByLabelText("Ticket reference"), {
      target: { value: "T-42" },
    });
    observed = {
      ticket_id: ticket.id,
      observation: { parent_ticket_id: null, last_operation_key: "external-unlink" },
      parent: null,
    };
    page = children(ticket, [child]);
    await view.rerender({
      workspaceId: "ws",
      routeTicketId: ticket.id,
      ticket: changedProp === "ticket" ? { ...ticket, title: "Updated Ticket" } : ticket,
      refreshToken: changedProp === "refreshToken" ? {} : token,
    });
    await waitFor(() => {
      expect(view.getByText("No parent.")).toBeTruthy();
      expect(view.getByRole("link", { name: /T-10 Child work/ })).toBeTruthy();
      expect(view.getByRole("button", { name: "Set selected parent" }).hasAttribute("disabled"))
        .toBe(false);
    });
    expect((view.getByLabelText("Search existing Tickets") as HTMLInputElement).value).toBe("Existing");
    expect((view.getByLabelText("Ticket reference") as HTMLInputElement).value).toBe("T-42");
    expect((view.getByRole("radio", { name: /T-9 Existing work/ }) as HTMLInputElement).checked)
      .toBe(true);
    expectNoReload(view);
    await fireEvent.click(view.getByRole("button", { name: "Set selected parent" }));
    await waitFor(() => {
      expect(view.getByRole("link", { name: /T-9 Existing work/ })).toBeTruthy();
      expect(view.queryByRole("group", { name: "Edit parent" })).toBeNull();
    });
    expect(bodies).toHaveLength(1);
    expect(JSON.parse(bodies[0])).toMatchObject({
      expected: { parent_ticket_id: null, last_operation_key: "external-unlink" },
      parent: candidate.id,
    });
    expect(view.getByText("Parent change saved.")).toBeTruthy();
  },
);

test("same-ticket refresh losing parent permission hides the editor without discarding drafts when permission returns", async () => {
  const base = fixtureDetail("T-2");
  const ticket = {
    ...base,
    action_eligibility: { ...base.action_eligibility, can_set_parent: true },
  };
  const loadedChild = { ...child, id: "child-3", resource_key: "T-13", title: "Updated child" };
  let childrenReads = 0;
  const writes: string[] = [];
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = String(input);
    if (init?.method === "PUT") writes.push(String(init.body));
    if (path.includes("/children?")) {
      ++childrenReads;
      return Response.json(children(ticket, [loadedChild]));
    }
    return reads(ticket, path);
  }));
  const view = mount({
    workspaceId: "ws", routeTicketId: ticket.id, ticket, refreshToken: 0,
  });
  await waitFor(() => {
    expect(view.getByRole("link", { name: /T-13 Updated child/ })).toBeTruthy();
    expect(view.getByRole("button", { name: "Set parent" }).hasAttribute("disabled"))
      .toBe(false);
  });
  await fireEvent.click(view.getByRole("button", { name: "Set parent" }));
  await fireEvent.input(view.getByLabelText("Search existing Tickets"), {
    target: { value: "Keep relation draft" },
  });
  await fireEvent.input(view.getByLabelText("Ticket reference"), {
    target: { value: "T-42" },
  });
  await view.rerender({
    workspaceId: "ws",
    routeTicketId: ticket.id,
    ticket: {
      ...ticket,
      action_eligibility: { ...ticket.action_eligibility, can_set_parent: false },
    },
    refreshToken: 1,
  });
  await waitFor(() => {
    expect(childrenReads).toBe(2);
    expect(view.queryByRole("group", { name: "Edit parent" })).toBeNull();
  });
  expect(view.queryByRole("button", { name: "Set parent" })).toBeNull();
  expect(view.queryByRole("button", { name: "Edit parent" })).toBeNull();
  expect(view.getByRole("link", { name: /T-13 Updated child/ })).toBeTruthy();
  await view.rerender({
    workspaceId: "ws", routeTicketId: ticket.id, ticket: { ...ticket }, refreshToken: 2,
  });
  await waitFor(() => {
    expect(childrenReads).toBe(3);
    expect((view.getByLabelText("Search existing Tickets") as HTMLInputElement).value)
      .toBe("Keep relation draft");
    expect((view.getByLabelText("Ticket reference") as HTMLInputElement).value)
      .toBe("T-42");
  });
  expect(writes).toEqual([]);
});

test("unlink saves the observed parent and automatically shows the separately reread result", async () => {
  const ticket = detail(true);
  let observed = ticket.parent_link;
  let sent = "";
  let parentReads = 0;
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = String(input);
    if (init?.method === "PUT") {
      sent = String(init.body);
      const body = JSON.parse(sent);
      observed = {
        ticket_id: ticket.id,
        observation: { parent_ticket_id: null, last_operation_key: body.operation_key },
        parent: null,
      };
      return Response.json(observed);
    }
    if (path.endsWith("/parent")) {
      ++parentReads;
      return Response.json(observed);
    }
    return reads(ticket, path);
  }));
  const view = render(TicketHierarchy, {
    workspaceId: "ws", routeTicketId: ticket.id, ticket,
  });
  await waitFor(() => expect(view.getByText("No children.")).toBeTruthy());
  await fireEvent.click(view.getByRole("button", { name: "Edit parent" }));
  await fireEvent.click(view.getByRole("button", { name: "Unlink parent" }));
  await waitFor(() => {
    expect(view.getByText("No parent.")).toBeTruthy();
    expect(view.queryByRole("group", { name: "Edit parent" })).toBeNull();
  });
  expect(JSON.parse(sent)).toMatchObject({ expected: ticket.parent_link.observation, parent: null });
  expect(typeof JSON.parse(sent).operation_key).toBe("string");
  expect(parentReads).toBe(2);
  expect(sessionStorage.length).toBe(0);
  expectNoReload(view);
});

test("common refresh and cancel do not discard an unknown operation or change its exact retry body", async () => {
  const ticket = detail(true);
  let observed = ticket.parent_link;
  const bodies: string[] = [];
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = String(input);
    if (init?.method === "PUT") {
      bodies.push(String(init.body));
      throw new TypeError("response lost");
    }
    if (path.endsWith("/parent")) return Response.json(observed);
    return reads(ticket, path);
  }));
  const view = render(TicketHierarchy, {
    workspaceId: "ws",
    routeTicketId: ticket.id,
    ticket,
  });
  await waitFor(() => expect(view.getByText("No children.")).toBeTruthy());
  await fireEvent.click(view.getByRole("button", { name: "Edit parent" }));
  await chooseCandidate(view);
  await fireEvent.click(view.getByRole("button", { name: "Set selected parent" }));
  await waitFor(() => expect(view.getByText(/Outcome unavailable or unknown/)).toBeTruthy());
  const storageKey = sessionStorage.key(0)!;
  const retained = sessionStorage.getItem(storageKey);
  expect(JSON.parse(bodies[0])).toMatchObject({
    expected: ticket.parent_link.observation,
    parent: candidate.id,
  });
  observed = {
    ...observed,
    observation: { parent_ticket_id: candidate.id, last_operation_key: "some-other-operation" },
    parent: candidate,
  };
  await view.rerender({ workspaceId: "ws", routeTicketId: ticket.id, ticket: { ...ticket } });
  await waitFor(() => {
    expect(view.getByRole("link", { name: /T-9 Existing work/ })).toBeTruthy();
    expect(view.getByText(/The latest observation does not confirm this operation/)).toBeTruthy();
  });
  expect((view.getByLabelText("Search existing Tickets") as HTMLInputElement).value).toBe("Existing");
  expect(view.getByRole("button", { name: "Set selected parent" }).hasAttribute("disabled"))
    .toBe(true);
  expect(view.queryByRole("button", { name: "Use refreshed parent observation" })).toBeNull();
  expect(sessionStorage.getItem(storageKey)).toBe(retained);
  await fireEvent.click(view.getByRole("button", { name: "Cancel" }));
  expect(view.getByText("Unresolved parent operation retained. New changes are blocked."))
    .toBeTruthy();
  await fireEvent.click(view.getByRole("button", { name: "Retry exact parent operation" }));
  await waitFor(() => expect(bodies).toHaveLength(2));
  expect(bodies[1]).toBe(bodies[0]);
  expect(view.queryByText("Parent change saved.")).toBeNull();
});

test("common refresh arriving during initial reads is deferred rather than dropped", async () => {
  const ticket = detail();
  let resolveParent!: (response: Response) => void;
  let resolveChildren!: (response: Response) => void;
  const parentPending = new Promise<Response>((done) => { resolveParent = done; });
  const childrenPending = new Promise<Response>((done) => { resolveChildren = done; });
  let parentReads = 0;
  let childrenReads = 0;
  const updatedParent = { ...parent, title: "Refreshed parent" };
  vi.stubGlobal("fetch", vi.fn((input: RequestInfo | URL) => {
    const path = String(input);
    if (path.endsWith("/parent")) {
      if (++parentReads === 1) return parentPending;
      return Promise.resolve(Response.json({ ...ticket.parent_link, parent: updatedParent }));
    }
    if (path.includes("/children?")) {
      if (++childrenReads === 1) return childrenPending;
      return Promise.resolve(Response.json(children(ticket, [child])));
    }
    throw new Error(`Unexpected request ${path}`);
  }));
  const view = render(TicketHierarchy, {
    workspaceId: "ws", routeTicketId: ticket.id, ticket, refreshToken: 0,
  });
  await waitFor(() => expect(view.getByText("Loading children…")).toBeTruthy());
  await view.rerender({
    workspaceId: "ws", routeTicketId: ticket.id, ticket, refreshToken: 1,
  });
  resolveParent(Response.json(ticket.parent_link));
  resolveChildren(Response.json(children(ticket)));
  await waitFor(() => {
    expect(view.getByRole("link", { name: /T-8 Refreshed parent/ })).toBeTruthy();
    expect(view.getByRole("link", { name: /T-10 Child work/ })).toBeTruthy();
  });
  expect(parentReads).toBe(2);
  expect(childrenReads).toBe(2);
  expectNoReload(view);
});

test("refresh during an unconfirmed parent save waits and preserves its retained request", async () => {
  const ticket = detail(true);
  let rejectSave!: (cause: Error) => void;
  const saving = new Promise<Response>((_, reject) => { rejectSave = reject; });
  let parentReads = 0;
  let childrenReads = 0;
  let sent = "";
  vi.stubGlobal("fetch", vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
    const path = String(input);
    if (init?.method === "PUT") {
      sent = String(init.body);
      return saving;
    }
    if (path.endsWith("/parent")) ++parentReads;
    if (path.includes("/children?")) ++childrenReads;
    return Promise.resolve(reads(ticket, path));
  }));
  const view = render(TicketHierarchy, {
    workspaceId: "ws", routeTicketId: ticket.id, ticket, refreshToken: 0,
  });
  await waitFor(() => expect(view.getByText("No children.")).toBeTruthy());
  await fireEvent.click(view.getByRole("button", { name: "Edit parent" }));
  await chooseCandidate(view);
  await fireEvent.click(view.getByRole("button", { name: "Set selected parent" }));
  await waitFor(() => expect(sent).not.toBe(""));
  await view.rerender({
    workspaceId: "ws", routeTicketId: ticket.id, ticket: { ...ticket }, refreshToken: 1,
  });
  expect(parentReads).toBe(1);
  expect(childrenReads).toBe(1);
  rejectSave(new TypeError("response lost"));
  await waitFor(() => {
    expect(parentReads).toBe(2);
    expect(childrenReads).toBe(2);
    expect(view.getByRole("button", { name: "Retry exact parent operation" }).hasAttribute("disabled"))
      .toBe(false);
  });
  expect((view.getByLabelText("Search existing Tickets") as HTMLInputElement).value)
    .toBe("Existing");
  expect(view.getByText(/Outcome unavailable or unknown/)).toBeTruthy();
  expect(view.queryByText("Parent change saved.")).toBeNull();
  const retained = JSON.parse(sessionStorage.getItem(sessionStorage.key(0)!)!);
  expect(retained.operation.body).toBe(sent);
});

test("failed parent and child reads expose independent retries, never an unloaded empty state", async () => {
  const ticket = detail(true);
  let failParent = true;
  let failChildren = true;
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => {
    const path = String(input);
    if (path.endsWith("/parent") && failParent) return new Response(null, { status: 503 });
    if (path.includes("/children?") && failChildren) return new Response(null, { status: 503 });
    return reads(ticket, path);
  }));
  const view = render(TicketHierarchy, {
    workspaceId: "ws", routeTicketId: ticket.id, ticket,
  });
  await waitFor(() => expect(view.getAllByRole("alert")).toHaveLength(2));
  expect(view.queryByText("No children.")).toBeNull();
  expect(view.getByRole("link", { name: /T-8 Parent work/ })).toBeTruthy();
  expect(view.getByRole("button", { name: "Edit parent" }).hasAttribute("disabled"))
    .toBe(true);
  failParent = false;
  await fireEvent.click(view.getByRole("button", { name: "Retry loading parent" }));
  await waitFor(() => expect(view.queryByRole("button", { name: "Retry loading parent" })).toBeNull());
  expect(view.getByRole("button", { name: "Retry loading children" })).toBeTruthy();
  failChildren = false;
  await fireEvent.click(view.getByRole("button", { name: "Retry loading children" }));
  await waitFor(() => expect(view.getByText("No children.")).toBeTruthy());
  expect(view.queryByRole("alert")).toBeNull();
  expectNoReload(view);
});

test("child pagination retries its cursor and common refresh replaces loaded pages from the first page", async () => {
  const ticket = detail();
  const nextChild = { ...child, id: "next-child", resource_key: "T-11", title: "Next child" };
  const cursors: (string | null)[] = [];
  let failMore = true;
  let refreshed = false;
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => {
    const path = String(input);
    if (!path.includes("/children?")) return reads(ticket, path);
    const cursor = new URL(path, "https://workspace.test").searchParams.get("cursor");
    cursors.push(cursor);
    if (cursor === null) {
      return Response.json(refreshed
        ? children(ticket, [nextChild])
        : children(ticket, [child], "next-page"));
    }
    if (failMore) {
      failMore = false;
      return new Response(null, { status: 503 });
    }
    return Response.json(children(ticket, [nextChild]));
  }));
  const view = render(TicketHierarchy, {
    workspaceId: "ws", routeTicketId: ticket.id, ticket, refreshToken: 0,
  });
  await waitFor(() => expect(view.getByRole("link", { name: /T-10 Child work/ })).toBeTruthy());
  expectNoReload(view);
  await fireEvent.click(view.getByRole("button", { name: "Show more children" }));
  await waitFor(() => expect(view.getByRole("button", { name: "Retry loading more children" })).toBeTruthy());
  expect(view.getByRole("link", { name: /T-10 Child work/ })).toBeTruthy();
  expect(view.queryByRole("button", { name: "Show more children" })).toBeNull();
  await fireEvent.click(view.getByRole("button", { name: "Retry loading more children" }));
  await waitFor(() => expect(view.getByRole("link", { name: /T-11 Next child/ })).toBeTruthy());
  expect(view.getByRole("link", { name: /T-10 Child work/ })).toBeTruthy();
  expect(cursors).toEqual([null, "next-page", "next-page"]);
  refreshed = true;
  await view.rerender({
    workspaceId: "ws", routeTicketId: ticket.id, ticket, refreshToken: 1,
  });
  await waitFor(() => expect(view.queryByRole("link", { name: /T-10 Child work/ })).toBeNull());
  expect(view.getByRole("link", { name: /T-11 Next child/ })).toBeTruthy();
  expect(cursors).toEqual([null, "next-page", "next-page", null]);
  expectNoReload(view);
});

test.each([403, 409])("parent save rejection %s preserves recovery and never claims success", async (status) => {
  const ticket = detail(true);
  const bodies: string[] = [];
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    if (init?.method === "PUT") {
      bodies.push(String(init.body));
      const code = status === 403 ? "host_authorization_denied" : "ticket_conflict";
      return Response.json({ error: status === 403 ? "Forbidden" : "Conflict", message: "private", diagnostics: [{ severity: "error", code, message: "private" }] }, { status });
    }
    return reads(ticket, String(input));
  }));
  const view = render(TicketHierarchy, {
    workspaceId: "ws", routeTicketId: ticket.id, ticket,
  });
  await waitFor(() => expect(view.getByText("No children.")).toBeTruthy());
  await fireEvent.click(view.getByRole("button", { name: "Edit parent" }));
  await chooseCandidate(view);
  await fireEvent.click(view.getByRole("button", { name: "Set selected parent" }));
  await waitFor(() => expect(view.getByRole("alert").textContent)
    .toContain(status === 403 ? "Permission denied" : "Parent update conflict"));
  expect(bodies).toHaveLength(1);
  expect(view.queryByText("Parent change saved.")).toBeNull();
  expect(view.getByText("Unresolved parent operation retained. New changes are blocked."))
    .toBeTruthy();
  if (status === 403) {
    expect(view.queryByRole("group", { name: "Edit parent" })).toBeNull();
    expect(view.queryByRole("button", { name: "Retry exact parent operation" })).toBeNull();
  } else {
    expect((view.getByLabelText("Search existing Tickets") as HTMLInputElement).value)
      .toBe("Existing");
    expect(view.getByRole("button", { name: "Set selected parent" }).hasAttribute("disabled"))
      .toBe(true);
    expect(view.queryByRole("button", { name: "Use refreshed parent observation" })).toBeNull();
    await fireEvent.click(view.getByRole("button", { name: "Reread and reconcile parent" }));
    await waitFor(() => expect(view.getByRole("button", { name: "Use refreshed parent observation" })).toBeTruthy());
    await fireEvent.click(view.getByRole("button", { name: "Use refreshed parent observation" }));
    expect(view.queryByText("Unresolved parent operation retained. New changes are blocked."))
      .toBeNull();
    expect(bodies).toHaveLength(1);
    expect(view.getByRole("button", { name: "Set selected parent" }).hasAttribute("disabled"))
      .toBe(false);
  }
});

test("unreadable 409 keeps the exact attempt until a permitted GET confirms its own key", async () => {
  const ticket = detail(true);
  const bodies: string[] = [];
  let permitted = false;
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    if (init?.method === "PUT") {
      bodies.push(String(init.body));
      return new Response("private", { status: 409, headers: { "content-type": "application/json" } });
    }
    if (String(input).endsWith("/parent") && bodies.length) {
      if (!permitted) return new Response(null, { status: 403 });
      return Response.json({
        ...ticket.parent_link, parent: candidate,
        observation: { parent_ticket_id: candidate.id, last_operation_key: JSON.parse(bodies[0]).operation_key },
      });
    }
    return reads(ticket, String(input));
  }));
  const view = render(TicketHierarchy, { workspaceId: "ws", routeTicketId: ticket.id, ticket });
  await waitFor(() => expect(view.getByText("No children.")).toBeTruthy());
  await fireEvent.click(view.getByRole("button", { name: "Edit parent" }));
  await chooseCandidate(view);
  await fireEvent.click(view.getByRole("button", { name: "Set selected parent" }));
  await waitFor(() => expect(view.getByRole("alert").textContent).toContain("HTTP 409"));
  expect(view.container.textContent).not.toContain("private");
  const retained = sessionStorage.getItem(sessionStorage.key(0)!)!;
  expect(JSON.parse(retained)).toMatchObject({ rejected: false, operation: { body: bodies[0] } });
  await fireEvent.click(view.getByRole("button", { name: "Reread and reconcile parent" }));
  await waitFor(() => expect(view.container.textContent).toContain("HTTP 403"));
  expect(view.queryByRole("button", { name: "Retry exact parent operation" })).toBeNull();
  expect(sessionStorage.getItem(sessionStorage.key(0)!)).toBe(retained);
  expect(view.container.textContent).not.toContain("Parent work");
  expect(view.container.textContent).not.toContain(JSON.parse(bodies[0]).operation_key);
  session.snapshot.value.authentication_reference = "auth-b";
  const other = render(TicketHierarchy, { workspaceId: "ws", routeTicketId: ticket.id, ticket });
  await waitFor(() => expect(other.container.textContent).toContain("HTTP 403"));
  expect(other.container.textContent).not.toContain("Unresolved parent operation");
  other.unmount();
  session.snapshot.value.authentication_reference = "auth-a";
  permitted = true;
  await view.rerender({ workspaceId: "ws", routeTicketId: ticket.id, ticket: { ...ticket } });
  await waitFor(() => expect(view.getByText("Parent change saved.")).toBeTruthy());
  expect(bodies).toHaveLength(1);
  expect(sessionStorage.length).toBe(0);
});
