// @vitest-environment happy-dom
import { cleanup, fireEvent, render, waitFor, within } from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import PageContent from "./PageContent.svelte";
import { activityWireFixture } from "#lib/workspace/tickets/ticket-activity-reader.test-fixtures.ts";
import { fixturePost } from "#lib/workspace/home/dashboard.test-fixtures.ts";

// HTTP応答だけをfixtureにし、本番PageContent→Timeline→Reader/parserで取得後の反映を検証する。
afterEach(() => { cleanup(); vi.unstubAllGlobals(); });

function setup() {
  const { ticket, directory } = activityWireFixture();
  const m2 = structuredClone(directory);
  m2.candidates = m2.candidates.filter((item) => !(item.kind === "subject" && item.subject_id === "s-2"));
  m2.candidates.push({ kind: "user", account_id: "u-new", display_name: "Observer M2" } as typeof m2.candidates[number]);
  const data = {
    workspaceId: "team", ticketId: ticket.id,
    ticket: { data: ticket, error: null },
    repositories: { data: null, error: "Catalog unavailable in isolated fixture" },
    postRef: null as string | null,
  };
  return { ticket, directory, m2, data };
}

async function showRoster(view: ReturnType<typeof within>) {
  await waitFor(() => expect(view.queryByText(/Loading conversation members/)).toBeNull());
  const more = view.queryByRole("button", { name: /More evidence/ });
  if (more) await fireEvent.click(more);
  await waitFor(() => expect(view.getByText("Designer")).toBeTruthy());
}

test("equal-detail route delivery refreshes members without resetting drafts; manual refresh still works", async () => {
  const { ticket, directory, m2, data } = setup();
  let phase = 1;
  let memberReads = 0;
  let detailReads = 0;
  vi.stubGlobal("fetch", vi.fn(async (input: string, init?: RequestInit) => {
    const path = String(input);
    if (path.endsWith("/conversation-members")) {
      memberReads++;
      return Response.json(phase === 1 ? directory : m2);
    }
    if (path.endsWith("/show")) { detailReads++; return Response.json(ticket); }
    throw new Error(`Unexpected fixture endpoint ${init?.method ?? "GET"} ${path}`);
  }));
  const view = render(PageContent, { data });
  await showRoster(view);
  expect(memberReads).toBe(1);
  await fireEvent.input(view.getByRole("textbox", { name: "Comment" }), { target: { value: "Unsent route probe draft" } });
  await fireEvent.click(view.getByRole("button", { name: "Edit title" }));
  await fireEvent.input(view.getByRole("textbox", { name: "Title" }), { target: { value: "Local title probe" } });
  phase = 2;
  const redelivered = structuredClone(data);
  expect(redelivered).not.toBe(data);
  expect(JSON.stringify(redelivered.ticket.data)).toBe(JSON.stringify(ticket));
  await view.rerender({ data: redelivered });
  await waitFor(() => expect(view.getByText("Observer M2")).toBeTruthy());
  expect(memberReads).toBeGreaterThan(1);
  expect(view.queryByText("Designer")).toBeNull();
  await fireEvent.click(view.getByRole("button", { name: "Refresh history" }));
  await waitFor(() => expect(view.getByText("Observer M2")).toBeTruthy());
  expect(memberReads).toBeGreaterThan(1);
  expect(detailReads).toBeGreaterThan(0);
  expect(view.queryByText("Designer")).toBeNull();
  expect(view.getByRole("textbox", { name: "Comment" })).toHaveProperty("value", "Unsent route probe draft");
  expect(view.getByRole("textbox", { name: "Title" })).toHaveProperty("value", "Local title probe");
});

test.each([false, true])("reference failure=%s does not block current detail/members or discard loaded range and drafts", async (failReference) => {
  const { ticket, directory, m2, data } = setup();
  data.postRef = "outside:7";
  const fresh = structuredClone(ticket);
  fresh.assignment_tracking[0].tracking = { status: "waiting", progress: "Latest progress M2" };
  const older = fixturePost("Loaded earlier probe range", { event_ref: "post:80", sequence: 80, is_initial: false });
  const reference = fixturePost("Reference admitted at first read", { event_ref: "outside:7", sequence: 7, is_initial: false });
  let phase = 1;
  let memberReads = 0;
  let referenceReads = 0;
  const historyCursors: unknown[] = [];
  vi.stubGlobal("fetch", vi.fn(async (input: string, init?: RequestInit) => {
    const path = String(input);
    if (path.endsWith("/conversation-members")) {
      memberReads++;
      return Response.json(phase === 1 ? directory : m2);
    }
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
    throw new Error(`Unexpected fixture endpoint ${init?.method ?? "GET"} ${path}`);
  }));
  const view = render(PageContent, { data });
  await showRoster(view);
  await waitFor(() => expect(view.getByText("Reference admitted at first read", { selector: ".rich-markdown p" })).toBeTruthy());
  await fireEvent.click(view.getByRole("button", { name: "Load earlier history" }));
  await waitFor(() => expect(view.getByText("Loaded earlier probe range", { selector: ".rich-markdown p" })).toBeTruthy());
  await fireEvent.input(view.getByRole("textbox", { name: "Comment" }), { target: { value: "Unsent reference probe draft" } });
  await fireEvent.click(view.getByRole("button", { name: "Edit title" }));
  await fireEvent.input(view.getByRole("textbox", { name: "Title" }), { target: { value: "Reference title draft" } });
  const beforeHistoryCount = historyCursors.length;
  phase = 2;
  await fireEvent.click(view.getByRole("button", { name: "Refresh history" }));
  await waitFor(() => expect(view.getByText("Observer M2")).toBeTruthy());
  const evidence = within(view.getByRole("region", { name: "Conversation evidence" }));
  expect(evidence.getByText("waiting — Latest progress M2")).toBeTruthy();
  expect(memberReads).toBeGreaterThan(1);
  expect(view.queryByText("Designer")).toBeNull();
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

test.each(["members", "history"])("equal-detail delivery fences late %s from an earlier same-Ticket read", async (delayed) => {
  const { ticket, directory, m2, data } = setup();
  const stale = structuredClone(ticket);
  stale.assignment_tracking[0].tracking = { status: "waiting", progress: "Obsolete response must not display" };
  let phase = "initial";
  let started = false;
  let release!: (value: Response) => void;
  const pending = new Promise<Response>(resolve => { release = resolve; });
  vi.stubGlobal("fetch", vi.fn(async (input: string) => {
    const path = String(input);
    if ((delayed === "members" && path.endsWith("/conversation-members") || delayed === "history" && path.endsWith("/show")) && phase === "old") {
      started = true;
      return await pending; // Abortを無視する応答でも新しいroute配信へ混ぜない。
    }
    if (path.endsWith("/conversation-members")) return Response.json(phase === "new" ? m2 : directory);
    if (path.endsWith("/show")) return Response.json(ticket);
    throw new Error(`Unexpected fixture endpoint ${path}`);
  }));
  const view = render(PageContent, { data });
  await showRoster(view);
  phase = "old";
  if (delayed === "members") await view.rerender({ data: structuredClone(data) });
  else await fireEvent.click(view.getByRole("button", { name: "Refresh history" }));
  await waitFor(() => expect(started).toBe(true));
  phase = "new";
  await view.rerender({ data: structuredClone(data) });
  await waitFor(() => expect(view.getByText("Observer M2")).toBeTruthy());
  release(Response.json(delayed === "members" ? directory : stale));
  await pending;
  // HTTP bodyの読み込みとSvelte更新まで進めてから遅延応答の非採用を確認する。
  await new Promise(resolve => setTimeout(resolve, 0));
  expect(view.getByText("Observer M2")).toBeTruthy();
  expect(view.queryByText("Designer")).toBeNull();
  expect(view.container.textContent).not.toContain("Obsolete response must not display");
});
