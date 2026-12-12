// @vitest-environment happy-dom
import {
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from "@testing-library/svelte";
import { conversationFixture } from "#lib/workspace/tickets/ticket-conversation.test-fixtures.ts";
import { afterEach, expect, test, vi } from "vitest";
import PageContent from "./PageContent.svelte";
import {
  fixtureDetail,
  fixturePost,
} from "#lib/workspace/home/dashboard.test-fixtures.ts";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});
function data(key: string, body: string) {
  const ticket = fixtureDetail(key);
  ticket.initial_post = fixturePost(body, { event_ref: `${ticket.id}:-1` });
  return {
    workspaceId: "test",
    ticketId: ticket.id,
    ticket: { data: ticket, error: null },
    repositories: { data: null, error: "Catalog unavailable" },
    postRef: null,
  };
}

async function unknownComment() {
  const first = data("T-1", "Original body");
  const writes: { path: string; method: string; body: string }[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn(async (path: string, init?: RequestInit) => {
      if (init?.method === "POST") {
        writes.push({ path, method: init.method, body: String(init.body) });
        throw new TypeError("Response lost");
      }
      if (path.endsWith("/conversation-candidates")) {
        return Response.json({
          candidates: [{
            kind: "subject",
            subject_id: "producer",
            display_name: path.includes("/internal-T-2/")
              ? "Second Producer"
              : "Producer",
          }],
          next_cursor: null,
        });
      }
      return new Response(null, { status: 403 });
    }),
  );
  const view = render(PageContent, { data: first });
  await fireEvent.click(view.container.querySelector("header details.ticket-post-actions > summary")!);
  await fireEvent.click(view.getByRole("button", { name: "Reply" }));
  const input = view.getByRole("textbox", { name: "Comment" }) as HTMLTextAreaElement;
  await fireEvent.input(input, { target: { value: "Unknown comment draft @Pro", selectionStart: 26, selectionEnd: 26 } });
  await fireEvent.focus(input);
  await waitFor(() => expect(view.getByRole("option", { name: "Producer Subject · producer" })).toBeTruthy());
  await fireEvent.click(view.getByRole("option", { name: "Producer Subject · producer" }));
  await fireEvent.click(view.getByRole("button", { name: "Add comment" }));
  await waitFor(() =>
    expect(view.getByRole("button", { name: "Retry exact comment" }))
      .toHaveProperty("disabled", false)
  );
  expect(writes).toHaveLength(1);
  expect(JSON.parse(writes[0].body)).toMatchObject({
    body: "Unknown comment draft @Producer ",
    mentions: [{ kind: "subject", subject_id: "producer" }],
    reply_to: first.ticket.data.initial_post.event_ref,
  });
  return { view, writes };
}

test("same-Ticket refresh preserves unknown comment draft, mention, reply and exact retry input", async () => {
  const { view, writes } = await unknownComment();
  await view.rerender({ data: data("T-1", "Fresh server body") });
  expect(view.getByRole("textbox", { name: "Comment" })).toHaveProperty(
    "value",
    "Unknown comment draft @Producer ",
  );
  expect(view.getByRole("textbox", { name: "Comment" })).toHaveProperty(
    "disabled",
    true,
  );
  expect(view.getByRole("list", { name: "Mentions" }).textContent).toContain("Subject · producer");
  expect(view.getByRole("button", { name: "Cancel reply" })).toBeTruthy();
  await fireEvent.click(
    view.getByRole("button", { name: "Retry exact comment" }),
  );
  await waitFor(() => expect(writes).toHaveLength(2));
  expect(writes[1]).toEqual(writes[0]);
});

test("different Ticket isolates draft, mention candidates and selection, reply and old retry operation", async () => {
  const { view, writes } = await unknownComment();
  const second = data("T-2", "Second Ticket body");
  await view.rerender({ data: second });
  expect(view.getByRole("textbox", { name: "Comment" })).toHaveProperty(
    "value",
    "",
  );
  expect(view.getByRole("textbox", { name: "Comment" })).toHaveProperty(
    "disabled",
    false,
  );
  expect(view.queryByRole("list", { name: "Mentions" })).toBeNull();
  expect(view.queryByRole("button", { name: "Cancel reply" })).toBeNull();
  expect(view.queryByRole("button", { name: "Retry exact comment" }))
    .toBeNull();
  const input = view.getByRole("textbox", { name: "Comment" });
  await fireEvent.input(input, { target: { value: "@", selectionStart: 1, selectionEnd: 1 } });
  await fireEvent.focus(input);
  await waitFor(() => expect(view.getByRole("option", { name: "Second Producer Subject · producer" })).toBeTruthy());
  await fireEvent.input(view.getByRole("textbox", { name: "Comment" }), {
    target: { value: "New Ticket comment" },
  });
  await fireEvent.click(view.getByRole("button", { name: "Add comment" }));
  await waitFor(() => expect(writes).toHaveLength(2));
  expect(writes[1].path).toBe(
    `/api/w/test/tickets/${second.ticketId}/conversation-comments`,
  );
  const next = JSON.parse(writes[1].body);
  expect(next).toMatchObject({
    body: "New Ticket comment",
    mentions: [],
    reply_to: null,
  });
  expect(next.operation_key).not.toBe(JSON.parse(writes[0].body).operation_key);
});

test("same-Ticket route refresh preserves composer and post drafts; a different Ticket resets and rejects old PATCH", async () => {
  let resolvePatch!: (response: Response) => void;
  const first = data("T-1", "Original body");
  vi.stubGlobal(
    "fetch",
    vi.fn(async (path: string, init?: RequestInit) => {
      if (path.includes("/posts/")) {
        if (init?.method === "PATCH") {
          return await new Promise<Response>((resolve) => {
            resolvePatch = resolve;
          });
        }
        return Response.json(first.ticket.data.initial_post);
      }
      return new Response(null, { status: 403 });
    }),
  );
  const view = render(PageContent, { data: first });
  await fireEvent.input(view.getByRole("textbox", { name: "Comment" }), {
    target: { value: "Composer draft" },
  });
  await fireEvent.click(view.container.querySelector("header details.ticket-post-actions > summary")!);
  await fireEvent.click(view.getByRole("button", { name: "Edit post" }));
  await waitFor(() =>
    expect(view.getByRole("textbox", { name: "Post body" })).toBeTruthy()
  );
  await fireEvent.input(view.getByRole("textbox", { name: "Post body" }), {
    target: { value: "Editor draft" },
  });
  const refreshed = data("T-1", "Fresh server body");
  await view.rerender({ data: refreshed });
  expect(view.getByRole("textbox", { name: "Comment" })).toHaveProperty(
    "value",
    "Composer draft",
  );
  expect(view.getByRole("textbox", { name: "Post body" })).toHaveProperty(
    "value",
    "Editor draft",
  );
  await fireEvent.click(view.getByRole("button", { name: "Save post" }));
  await waitFor(() => expect(resolvePatch).toBeTypeOf("function"));
  await view.rerender({ data: data("T-2", "Second Ticket body") });
  expect(view.getByRole("textbox", { name: "Comment" })).toHaveProperty(
    "value",
    "",
  );
  resolvePatch(Response.json(first.ticket.data));
  await waitFor(() =>
    expect(view.getByText("Second Ticket body")).toBeTruthy()
  );
  expect(view.queryByText("Original body")).toBeNull();
  expect(view.queryByRole("textbox", { name: "Post body" })).toBeNull();
});

test("route delivery connects latest Subject handling while preserving comment and title drafts", async () => {
  const { ticket } = conversationFixture();
  const first = {
    ...data(ticket.id, "Conversation context"),
    ticket: { data: ticket, error: null },
  };
  const latest = structuredClone(ticket);
  latest.title = "External title update";
  latest.assignment_tracking[0].tracking = {
    status: "waiting",
    progress: "Need the sync interface",
  };
  vi.stubGlobal(
    "fetch",
    vi.fn(async () => new Response(null, { status: 403 })),
  );
  const view = render(PageContent, { data: first });
  await fireEvent.input(view.getByRole("textbox", { name: "Comment" }), {
    target: { value: "Unsent comment" },
  });
  await fireEvent.click(view.getByRole("button", { name: "Edit title" }));
  await fireEvent.input(view.getByRole("textbox", { name: "Title" }), {
    target: { value: "Local title draft" },
  });
  await view.rerender({ data: { ...first, ticket: { data: latest, error: null } } });
  await waitFor(() =>
    expect(view.getByText("Self-reported handling: waiting")).toBeTruthy()
  );
  expect(view.getByText("Need the sync interface")).toBeTruthy();
  expect(view.queryByRole("region", { name: "Conversation evidence" })).toBeNull();
  expect(view.getByRole("textbox", { name: "Comment" })).toHaveProperty(
    "value",
    "Unsent comment",
  );
  expect(view.getByRole("textbox", { name: "Title" })).toHaveProperty(
    "value",
    "Local title draft",
  );
  expect(view.getByRole("heading", { name: "External title update" }))
    .toBeTruthy();
});
