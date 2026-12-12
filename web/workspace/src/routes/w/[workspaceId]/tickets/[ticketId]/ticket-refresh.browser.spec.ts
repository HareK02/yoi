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

test.each([false, true])("permalink read failure=%s does not block route delivery or discard loaded range and drafts", async (failReference) => {
  const { ticket, data } = setup();
  data.postRef = "outside:7";
  const fresh = structuredClone(ticket);
  fresh.assignment_tracking[0].tracking = { status: "waiting", progress: "Latest progress" };
  const older = fixturePost("Loaded earlier probe range", { event_ref: "post:80", sequence: 80, is_initial: false });
  const reference = fixturePost("Referenced outside the current range", { event_ref: "outside:7", sequence: 7, is_initial: false });
  let referenceReads = 0;
  const historyCursors: unknown[] = [];
  vi.stubGlobal("fetch", vi.fn(async (input: string, init?: RequestInit) => {
    const path = String(input);
    if (path.includes("/posts/")) {
      referenceReads++;
      return failReference
        ? new Response("SYNTHETIC_PRIVATE_REJECTION", { status: 403 })
        : Response.json(reference);
    }
    if (path.endsWith("/show")) {
      const body = JSON.parse(String(init?.body));
      historyCursors.push(body.event_cursor ?? null);
      return Response.json({ ...ticket, events: [older] });
    }
    return new Response(null, { status: 403 });
  }));
  const view = render(PageContent, { data });
  if (failReference) {
    // Other fixture reads can also fail with 403. Wait for the permalink's
    // own error before paging, rather than accidentally observing participants.
    await waitFor(() => expect(view.container.querySelector(".ticket-discussion [role=alert]")?.textContent).toContain("403"));
    expect(view.container.textContent).not.toContain("SYNTHETIC_PRIVATE_REJECTION");
  } else {
    await waitFor(() => expect(view.getByText(reference.body!, { selector: ".rich-markdown p" })).toBeTruthy());
  }
  await fireEvent.click(view.getByRole("button", { name: "Load earlier history" }));
  await waitFor(() => expect(view.getByText(older.body!, { selector: ".rich-markdown p" })).toBeTruthy());
  await fireEvent.input(view.getByRole("textbox", { name: "Comment" }), { target: { value: "Unsent reference probe draft" } });
  await fireEvent.click(view.getByRole("button", { name: "Edit title" }));
  await fireEvent.input(view.getByRole("textbox", { name: "Title" }), { target: { value: "Reference title draft" } });
  const beforeHistoryCount = historyCursors.length;
  await view.rerender({ data: { ...data, ticket: { data: fresh, error: null } } });
  await waitFor(() => expect(view.getByText("Latest progress")).toBeTruthy());
  expect(view.getByText("Self-reported handling: waiting")).toBeTruthy();
  // Successfully loaded references stay cached. Rejected references are not
  // loaded posts; route delivery may retry them, so do not impose a one-read
  // cache contract on failures. Their rejection was verified before paging.
  if (!failReference) expect(referenceReads).toBe(1);
  expect(view.container.textContent).not.toContain("SYNTHETIC_PRIVATE_REJECTION");
  expect(historyCursors).toHaveLength(beforeHistoryCount);
  expect(view.getByText(older.body!, { selector: ".rich-markdown p" })).toBeTruthy();
  if (!failReference) expect(view.getByText(reference.body!, { selector: ".rich-markdown p" })).toBeTruthy();
  expect(view.getByRole("textbox", { name: "Comment" })).toHaveProperty("value", "Unsent reference probe draft");
  expect(view.getByRole("textbox", { name: "Title" })).toHaveProperty("value", "Reference title draft");
  expect(view.queryByRole("textbox", { name: "Post reference" })).toBeNull();
  expect(view.queryByRole("button", { name: "Refresh history" })).toBeNull();
});

test("equal-detail route delivery fences late pagination from an earlier same-Ticket read", async () => {
  const { ticket, data } = setup();
  const stale = { ...structuredClone(ticket), events: [fixturePost("Obsolete history must not display", { event_ref: "stale:80", sequence: 80, is_initial: false })] };
  let started = false;
  let release!: (value: Response) => void;
  const pending = new Promise<Response>(resolve => { release = resolve; });
  vi.stubGlobal("fetch", vi.fn(async (input: string) => {
    if (String(input).endsWith("/show")) {
      started = true;
      return await pending;
    }
    return new Response(null, { status: 403 });
  }));
  const view = render(PageContent, { data });
  await fireEvent.click(view.getByRole("button", { name: "Load earlier history" }));
  await waitFor(() => expect(started).toBe(true));
  await view.rerender({ data: structuredClone(data) });
  await waitFor(() => expect(view.getByRole("button", { name: "Load earlier history" })).toHaveProperty("disabled", false));
  release(Response.json(stale));
  await pending;
  await new Promise(resolve => setTimeout(resolve, 0));
  expect(view.container.textContent).not.toContain("Obsolete history must not display");
  expect(view.getByText("Inspecting the view")).toBeTruthy();
});
