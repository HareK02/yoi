// @vitest-environment happy-dom
import { cleanup, fireEvent, render, waitFor } from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import PageContent from "./PageContent.svelte";
import { conversationFixture } from "#lib/workspace/tickets/ticket-conversation.test-fixtures.ts";
import { fixturePost } from "#lib/workspace/home/dashboard.test-fixtures.ts";

// HTTP応答だけをfixtureにし、本番PageContent→Timeline/parserで取得後の反映を検証する。
afterEach(() => { cleanup(); vi.unstubAllGlobals(); });

function setup() {
  const { ticket } = conversationFixture();
  const data = {
    workspaceId: "team", ticketId: ticket.id,
    ticket: { data: ticket, error: null },
    repositories: { data: null, error: "Catalog unavailable in isolated fixture" },
    postRef: null as string | null,
  };
  return { ticket, data };
}

test.each([false, true])("reference failure=%s does not block current detail or discard loaded range and drafts", async (failReference) => {
  const { ticket, data } = setup();
  data.postRef = "outside:7";
  const fresh = structuredClone(ticket);
  fresh.assignment_tracking[0].tracking = { status: "waiting", progress: "Latest progress" };
  const older = fixturePost("Loaded earlier probe range", { event_ref: "post:80", sequence: 80, is_initial: false });
  const reference = fixturePost("Reference admitted at first read", { event_ref: "outside:7", sequence: 7, is_initial: false });
  let phase = 1;
  let referenceReads = 0;
  const historyCursors: unknown[] = [];
  vi.stubGlobal("fetch", vi.fn(async (input: string, init?: RequestInit) => {
    const path = String(input);
    if (path.includes("/posts/")) {
      referenceReads++;
      return phase === 2 && failReference
        ? new Response("SYNTHETIC_PRIVATE_REJECTION", { status: 403 })
        : Response.json(reference);
    }
    if (path.endsWith("/show")) {
      const body = JSON.parse(String(init?.body));
      historyCursors.push(body.event_cursor ?? null);
      if (phase === 1) return Response.json({ ...ticket, events: [older] });
      return Response.json(body.event_cursor == null ? fresh : { ...fresh, events: [older] });
    }
    return new Response(null, { status: 403 });
  }));
  const view = render(PageContent, { data });
  await waitFor(() => expect(view.getByText("Reference admitted at first read", { selector: ".rich-markdown p" })).toBeTruthy());
  await fireEvent.click(view.getByRole("button", { name: "Load earlier history" }));
  await waitFor(() => expect(view.getByText("Loaded earlier probe range", { selector: ".rich-markdown p" })).toBeTruthy());
  await fireEvent.input(view.getByRole("textbox", { name: "Comment" }), { target: { value: "Unsent reference probe draft" } });
  await fireEvent.click(view.getByRole("button", { name: "Edit title" }));
  await fireEvent.input(view.getByRole("textbox", { name: "Title" }), { target: { value: "Reference title draft" } });
  const beforeHistoryCount = historyCursors.length;
  phase = 2;
  await fireEvent.click(view.getByRole("button", { name: "Refresh history" }));
  await waitFor(() => expect(view.getByText("Latest progress")).toBeTruthy());
  expect(view.getByText("Self-reported handling: waiting")).toBeTruthy();
  if (failReference) {
    await waitFor(() => expect(view.getAllByRole("alert").some(node => node.textContent?.includes("Referenced post refresh failed"))).toBe(true));
    expect(view.container.textContent).toContain("403");
    expect(view.container.textContent).not.toContain("SYNTHETIC_PRIVATE_REJECTION");
    expect(view.getByText("Reference admitted at first read", { selector: ".rich-markdown p" })).toBeTruthy();
  } else {
    expect(view.queryAllByRole("alert").some(node => node.textContent?.includes("refresh failed"))).toBe(false);
  }
  expect(referenceReads).toBe(2);
  expect(historyCursors.length).toBeGreaterThan(beforeHistoryCount);
  expect(historyCursors.slice(beforeHistoryCount)).toContain(null);
  expect(view.getByText("Loaded earlier probe range", { selector: ".rich-markdown p" })).toBeTruthy();
  expect(view.getByRole("textbox", { name: "Comment" })).toHaveProperty("value", "Unsent reference probe draft");
  expect(view.getByRole("textbox", { name: "Title" })).toHaveProperty("value", "Reference title draft");
});

test("equal-detail delivery fences late history from an earlier same-Ticket read", async () => {
  const { ticket, data } = setup();
  const stale = structuredClone(ticket);
  stale.assignment_tracking[0].tracking = { status: "waiting", progress: "Obsolete response must not display" };
  let phase = "initial";
  let started = false;
  let release!: (value: Response) => void;
  const pending = new Promise<Response>(resolve => { release = resolve; });
  vi.stubGlobal("fetch", vi.fn(async (input: string) => {
    if (String(input).endsWith("/show") && phase === "old") {
      started = true;
      return await pending;
    }
    return new Response(null, { status: 403 });
  }));
  const view = render(PageContent, { data });
  phase = "old";
  await fireEvent.click(view.getByRole("button", { name: "Refresh history" }));
  await waitFor(() => expect(started).toBe(true));
  phase = "new";
  await view.rerender({ data: structuredClone(data) });
  await waitFor(() => expect(view.getByRole("button", { name: "Refresh history" })).toHaveProperty("disabled", false));
  release(Response.json(stale));
  await pending;
  await new Promise(resolve => setTimeout(resolve, 0));
  expect(view.container.textContent).not.toContain("Obsolete response must not display");
  expect(view.getByText("Inspecting the view")).toBeTruthy();
});
