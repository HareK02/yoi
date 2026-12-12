// @vitest-environment happy-dom
import { cleanup, fireEvent, render, waitFor, within } from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import { fixtureDetail, fixturePost } from "../home/dashboard.test-fixtures.ts";
import type {
  TicketDetail,
  TicketEventDetail,
} from "#lib/generated/ticket-api.ts";
import TicketTimeline from "./TicketTimeline.svelte";

async function editPost(article: HTMLElement) {
  await fireEvent.click(article.querySelector("header details.ticket-post-actions > summary")!);
  await fireEvent.click(within(article).getByRole("button", { name: "Edit post" }));
}

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});
const post = (
  sequence: number,
  body = `Conversation ${sequence}`,
): TicketEventDetail =>
  fixturePost(body, {
    sequence,
    is_initial: false,
    event_ref: `ticket:${sequence}`,
  });
const detail = (events: TicketEventDetail[]): TicketDetail => ({
  ...fixtureDetail(),
  events,
  event_count: 205,
});
test("comments with retained input context are editable conversation, while plan and implementation reports remain separate kinds", async () => {
  const comment = { ...post(0, "Input sent to Subject"), attributes: { assignment_id: "assignment-1", input_event_id: "input-1" } };
  const plan = { ...post(1, "Plan body"), kind: "plan" };
  const report = { ...post(2, "Report body"), kind: "implementation_report" };
  const activity = { ...post(3, "State activity"), kind: "state_changed" };
  const load = vi.fn(async (value: TicketEventDetail) => value);
  const save = vi.fn(async () => {});
  const view = render(TicketTimeline, {
    ticket: detail([comment, plan, report, activity]),
    path: "/api/ticket",
    busy: false,
    load,
    save,
  });
  expect(view.container.querySelectorAll(".ticket-conversation-post")).toHaveLength(3);
  expect(view.container.querySelectorAll(".ticket-activity")).toHaveLength(1);
  const discussion = view.getByRole("article", { name: "Discussion post" });
  expect(discussion.textContent).toContain(comment.body);
  expect(view.getByRole("article", { name: "plan" }).textContent).toContain(plan.body);
  expect(view.getByRole("article", { name: "implementation report" }).textContent).toContain(report.body);
  expect(view.queryByText("Assignment answer")).toBeNull();
  await editPost(discussion);
  await waitFor(() => expect(view.getByRole("textbox", { name: "Post body" })).toHaveProperty("value", comment.body));
  expect(load).toHaveBeenCalledWith(comment);
  expect(save).not.toHaveBeenCalled();
});

const initial = () => detail([post(203), post(204)]);
const full = async (value: TicketEventDetail) => ({
  ...value,
  sequence: value.sequence + 1,
});

// 本番component -> 本番HTTP reader/parser -> fixture応答を接続し、range更新後も同じeditorを保持する。
test("older page, route delivery, permalink reference and edit-response reload retain order and drafts", async () => {
  let oldBody = "Conversation 103";
  const fetcher = vi.fn(async (_path: string, init: RequestInit) => {
    if (_path.endsWith("/conversation-members")) {
      return Response.json({ candidates: [], next_cursor: null });
    }
    const request = JSON.parse(String(init.body));
    return Response.json(
      detail(
        ["203", "104"].includes(request.event_cursor)
          ? [post(102), post(103, oldBody)]
          : [post(203), post(204)],
      ),
    );
  });
  vi.stubGlobal("fetch", fetcher);
  const load = vi.fn(async (value: TicketEventDetail) =>
    value.event_ref === "ticket:3"
      ? post(3, "Referenced outside history")
      : full(value)
  );
  const save = vi.fn(async () => {
    oldBody = "Edited old post";
  });
  const view = render(TicketTimeline, {
    ticket: initial(),
    path: "/api/ticket",
    busy: false,
    load,
    save,
  });
  await fireEvent.click(
    view.getByRole("button", { name: "Load earlier history" }),
  );
  await waitFor(() =>
    expect(view.getByText("Conversation 103", { selector: ".rich-markdown p" }))
      .toBeTruthy()
  );
  const latest = view.getAllByRole("article", { name: "Discussion post" }).find(
    (node) => node.textContent?.includes("Conversation 204"),
  )!;
  await editPost(latest);
  await waitFor(() =>
    expect(view.getByRole("textbox", { name: "Post body" })).toBeTruthy()
  );
  await fireEvent.input(view.getByRole("textbox", { name: "Post body" }), {
    target: { value: "Unsent draft" },
  });
  // Normal route delivery merges the latest page without a bespoke history reload.
  await view.rerender({ ticket: initial() });
  expect(view.getByRole("textbox", { name: "Post body" })).toHaveProperty(
    "value",
    "Unsent draft",
  );
  const refs = Array.from(
    view.container.querySelectorAll(".ticket-history [id]"),
  ).map((node) => node.id);
  expect(new Set(refs).size).toBe(refs.length);
  await view.rerender({ postRef: "ticket:3" });
  await waitFor(() =>
    expect(view.getByRole("region", { name: "Referenced post" })).toBeTruthy()
  );
  expect(
    view.getByText("Referenced outside history", {
      selector: ".rich-markdown p",
    }),
  ).toBeTruthy();
  expect(view.getByRole("textbox", { name: "Post body" })).toHaveProperty(
    "value",
    "Unsent draft",
  );
  expect(view.getAllByRole("button", { name: "Load earlier history" }).length)
    .toBeGreaterThan(0);
  await fireEvent.click(view.getByRole("button", { name: "Cancel post edit" }));
  const old = view.getAllByRole("article", { name: "Discussion post" }).find(
    (node) => node.textContent?.includes("Conversation 103"),
  )!;
  await editPost(old);
  await waitFor(() =>
    expect(view.getByRole("textbox", { name: "Post body" })).toBeTruthy()
  );
  await fireEvent.input(view.getByRole("textbox", { name: "Post body" }), {
    target: { value: "Edited old post" },
  });
  load.mockImplementation(async (value) =>
    value.event_ref === "ticket:103"
      ? { ...value, body: oldBody, sequence: 104 }
      : full(value)
  );
  await fireEvent.click(view.getByRole("button", { name: "Save post" }));
  await waitFor(() =>
    expect(view.getByText("Edited old post", { selector: ".rich-markdown p" }))
      .toBeTruthy()
  );
  expect(save).toHaveBeenCalled();
  expect(view.getByText("Conversation 102", { selector: ".rich-markdown p" }))
    .toBeTruthy();
  expect(view.getByText("Conversation 204", { selector: ".rich-markdown p" }))
    .toBeTruthy();
});

test("partial page permission failure is an error, not empty or discarded history", async () => {
  vi.stubGlobal(
    "fetch",
    vi.fn(async () => new Response("private", { status: 403 })),
  );
  const view = render(TicketTimeline, {
    ticket: initial(),
    path: "/api/ticket",
    busy: false,
    load: full,
    save: async () => {},
  });
  const article = view.getAllByRole("article", { name: "Discussion post" })[0];
  await editPost(article);
  await fireEvent.input(view.getByRole("textbox", { name: "Post body" }), { target: { value: "Draft before failed page" } });
  await fireEvent.click(
    view.getByRole("button", { name: "Load earlier history" }),
  );
  await waitFor(() =>
    expect(view.getByRole("alert").textContent).toContain("403")
  );
  expect(view.getByText("Conversation 204", { selector: ".rich-markdown p" }))
    .toBeTruthy();
  expect(view.queryByText("No conversation or activity yet.")).toBeNull();
  expect(view.getByRole("textbox", { name: "Post body" })).toHaveProperty("value", "Draft before failed page");
  expect(view.getByRole("button", { name: "Load earlier history" }))
    .toHaveProperty("disabled", false);
});

test("late old-Ticket history and referenced-post responses cannot alter the next mounted Ticket", async () => {
  let resolvePage!: (response: Response) => void;
  vi.stubGlobal(
    "fetch",
    (path: string) =>
      path.endsWith("/conversation-members")
        ? Promise.resolve(Response.json({ candidates: [], next_cursor: null }))
        : new Promise<Response>((resolve) => {
          resolvePage = resolve;
        }),
  );
  const old = render(TicketTimeline, {
    ticket: initial(),
    path: "/api/old",
    busy: false,
    load: full,
    save: async () => {},
  });
  await fireEvent.click(
    old.getByRole("button", { name: "Load earlier history" }),
  );
  old.unmount();
  const current = render(TicketTimeline, {
    ticket: detail([post(0, "New Ticket only")]),
    path: "/api/new",
    busy: false,
    load: full,
    save: async () => {},
  });
  resolvePage(Response.json(detail([post(1, "Stale history")])));
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(current.getByText("New Ticket only", { selector: ".rich-markdown p" }))
    .toBeTruthy();
  expect(current.queryByText("Stale history")).toBeNull();
  current.unmount();
  let resolvePost!: (post: TicketEventDetail) => void;
  const pending = render(TicketTimeline, {
    ticket: initial(),
    path: "/api/old",
    postRef: "ticket:50",
    busy: false,
    load: () =>
      new Promise((resolve) => {
        resolvePost = resolve;
      }),
    save: async () => {},
  });
  await waitFor(() => expect(resolvePost).toBeTypeOf("function"));
  pending.unmount();
  const next = render(TicketTimeline, {
    ticket: detail([post(0, "Next Ticket")]),
    path: "/api/new",
    busy: false,
    load: full,
    save: async () => {},
  });
  resolvePost(post(50, "Stale referenced post"));
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(next.queryByText("Stale referenced post")).toBeNull();
});

test("opening another reference preserves the first referenced editor and never merges post sequences into ranges", async () => {
  vi.stubGlobal(
    "fetch",
    vi.fn(async () => Response.json({ candidates: [], next_cursor: null })),
  );
  const view = render(TicketTimeline, {
    ticket: initial(),
    path: "/api/ticket",
    busy: false,
    load: async (value) =>
      post(
        Number(value.event_ref.split(":")[1]) + 1,
        `Reference ${value.event_ref}`,
      ),
    save: async () => {},
  });
  // Refs are opaque to production; this fixture deliberately returns a different sequence, not a different identity.
  await view.rerender({
    load: async (value) => ({
      ...value,
      sequence: 900,
      is_initial: false,
      body: `Reference ${value.event_ref}`,
    }),
  });
  await view.rerender({ postRef: "ticket:3" });
  await waitFor(() =>
    expect(
      view.getByText("Reference ticket:3", { selector: ".rich-markdown p" }),
    ).toBeTruthy()
  );
  const first = view.getByRole("region", { name: "Referenced post" });
  await editPost(first);
  await waitFor(() =>
    expect(view.getByRole("textbox", { name: "Post body" })).toBeTruthy()
  );
  await fireEvent.input(view.getByRole("textbox", { name: "Post body" }), {
    target: { value: "Draft on referenced post" },
  });
  await view.rerender({ postRef: "ticket:4" });
  await waitFor(() =>
    expect(
      view.getByText("Reference ticket:4", { selector: ".rich-markdown p" }),
    ).toBeTruthy()
  );
  expect(view.getByRole("textbox", { name: "Post body" })).toHaveProperty(
    "value",
    "Draft on referenced post",
  );
  expect(
    view.container.querySelectorAll(".ticket-history .ticket-conversation-post")
      .length,
  ).toBe(2);
});

test("reply-source navigation still loads an exact post without a reference-entry field", async () => {
  const source = post(3, "Original reply source");
  const reply = { ...post(203, "Reply in the loaded range"), attributes: { reply_to: source.event_ref } };
  const load = vi.fn(async () => source);
  const view = render(TicketTimeline, { ticket: detail([reply]), path: "/api/ticket", busy: false, load, save: async () => {} });
  expect(view.queryByRole("textbox", { name: "Post reference" })).toBeNull();
  expect(view.queryByRole("button", { name: "Refresh history" })).toBeNull();
  await fireEvent.click(view.getByRole("button", { name: "Read reply source" }));
  await waitFor(() => expect(view.getByRole("region", { name: "Referenced post" })).toBeTruthy());
  expect(view.getByText("Original reply source", { selector: ".rich-markdown p" })).toBeTruthy();
  expect(load).toHaveBeenCalledWith(expect.objectContaining({ event_ref: source.event_ref }));
  expect(view.container.querySelectorAll(".ticket-history .ticket-conversation-post")).toHaveLength(1);
});
