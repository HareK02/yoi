// @vitest-environment happy-dom
import { cleanup, fireEvent, render, waitFor, within } from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import PageContent from "./PageContent.svelte";
import { conversationFixture } from "#lib/workspace/tickets/ticket-conversation.test-fixtures.ts";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

function setup(empty = false) {
  const { ticket, directory } = conversationFixture();
  if (empty) {
    ticket.events = [];
    ticket.assignment_tracking = [];
  } else {
    ticket.assignment_tracking[0].current = false;
  }
  const data = {
    workspaceId: "team",
    ticketId: ticket.id,
    ticket: { data: ticket, error: null },
    repositories: { data: null, error: "Fixture catalog unavailable" },
    postRef: null,
  };
  return { ticket, directory, data };
}

test.each([false, true])(
  "Evidence is absent with empty=%s; normal conversation and members remain",
  async (empty) => {
    const { ticket, directory, data } = setup(empty);
    let rosterReads = 0;
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: string) => {
        if (String(input).endsWith("/conversation-members")) {
          rosterReads++;
          return Response.json(directory);
        }
        return new Response(null, { status: 403 });
      }),
    );
    const view = render(PageContent, { data });
    expect(view.queryByRole("region", { name: "Conversation evidence" })).toBeNull();
    expect(view.container.querySelector(".ticket-evidence-overview")).toBeNull();
    expect(view.container.textContent).not.toMatch(
      /Evidence at a glance|More evidence|Current activity unknown|No posts or self-reports/,
    );
    const timeline = view.container.querySelector(".ticket-timeline")!;
    expect([...timeline.children].map((node) => node.getAttribute("aria-label"))).toEqual([
      "Description",
      "Conversation and activity",
    ]);
    expect(rosterReads).toBe(0);
    if (!empty) {
      expect(view.getByRole("article", { name: "implementation report" }).textContent).toContain(
        ticket.events[2].body,
      );
      expect(view.getByRole("button", { name: "Load earlier history" })).toBeTruthy();
    }
    const roster = view.container.querySelector(
      ".ticket-conversation-members",
    ) as HTMLDetailsElement;
    roster.open = true;
    await fireEvent(roster, new Event("toggle"));
    await waitFor(() => expect(within(roster).getByText("Designer · Subject")).toBeTruthy());
    expect(rosterReads).toBeGreaterThan(0);
  },
);

test("member rejection stays visible and reply with typed mention still posts through the conversation API", async () => {
  const { ticket, directory, data } = setup();
  let submitted: Record<string, unknown> | undefined;
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: string, init?: RequestInit) => {
      const path = String(input);
      if (path.endsWith("/conversation-members")) {
        return new Response("PRIVATE_DETAIL", { status: 403 });
      }
      if (path.includes("/conversation-candidates")) return Response.json(directory);
      if (path.endsWith("/conversation-comments")) {
        submitted = JSON.parse(String(init?.body));
        return Response.json({
          ticket_id: ticket.id,
          event_ref: "reply:103",
          operation_key: submitted!.operation_key,
          author: { kind: "user", account_id: "u-1" },
          body: submitted!.body,
          mentions: submitted!.mentions,
          reply_to: submitted!.reply_to,
          at: "2026-01-03T00:00:00Z",
        });
      }
      if (path === `/api/w/team/tickets/${ticket.id}`) return Response.json(ticket);
      return new Response(null, { status: 403 });
    }),
  );
  const view = render(PageContent, { data });
  const roster = view.container.querySelector(".ticket-conversation-members") as HTMLDetailsElement;
  roster.open = true;
  await fireEvent(roster, new Event("toggle"));
  await waitFor(() => expect(within(roster).getByRole("alert").textContent).toContain("403"));
  expect(roster.textContent).not.toContain("PRIVATE_DETAIL");
  const post = view.getAllByRole("article", { name: "Discussion post" })[0];
  await fireEvent.click(within(post).getByRole("button", { name: "Reply" }));
  await fireEvent.input(view.getByRole("textbox", { name: "Comment" }), {
    target: { value: "Please inspect this reply" },
  });
  const picker = view.container.querySelector(".ticket-mention-picker") as HTMLDetailsElement;
  picker.open = true;
  await fireEvent(picker, new Event("toggle"));
  await waitFor(() =>
    expect(view.getByRole("checkbox", { name: "Producer · Subject" })).toBeTruthy()
  );
  await fireEvent.click(view.getByRole("checkbox", { name: "Producer · Subject" }));
  await fireEvent.click(view.getByRole("button", { name: "Add comment" }));
  await waitFor(() =>
    expect(view.getByText("Comment saved. Notification delivery and replies are separate."))
      .toBeTruthy()
  );
  expect(submitted).toMatchObject({
    body: "Please inspect this reply",
    reply_to: "post:100",
    mentions: [{ kind: "subject", subject_id: "s-1" }],
  });
  expect(view.queryByRole("region", { name: "Conversation evidence" })).toBeNull();
});
