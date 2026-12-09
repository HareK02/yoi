// @vitest-environment happy-dom
import {
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from "@testing-library/svelte";
import { activityFixture } from "#lib/workspace/tickets/ticket-activity.test-fixtures.ts";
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

test("history refresh connects latest evidence and Subject handling while preserving comment and title drafts", async () => {
  const { ticket } = activityFixture();
  const first = {
    ...data("T-948", "Activity context"),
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
    vi.fn(async (path: string) =>
      path.endsWith("/show")
        ? Response.json(latest)
        : new Response(null, { status: 403 })
    ),
  );
  const view = render(PageContent, { data: first });
  await fireEvent.input(view.getByRole("textbox", { name: "Comment" }), {
    target: { value: "Unsent comment" },
  });
  await fireEvent.click(view.getByRole("button", { name: "Edit title" }));
  await fireEvent.input(view.getByRole("textbox", { name: "Title" }), {
    target: { value: "Local title draft" },
  });
  await fireEvent.click(view.getByRole("button", { name: "Refresh history" }));
  await waitFor(() =>
    expect(view.getByText("Self-reported handling: waiting")).toBeTruthy()
  );
  const evidence = within(
    view.getByRole("region", { name: "Conversation evidence" }),
  );
  expect(evidence.getByText("waiting — Need the sync interface")).toBeTruthy();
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
