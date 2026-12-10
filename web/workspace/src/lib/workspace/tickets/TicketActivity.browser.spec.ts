// @vitest-environment happy-dom
import {
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import TicketActivity from "./TicketActivity.svelte";
import TicketTimeline from "./TicketTimeline.svelte";
import { activityFixture } from "./ticket-activity.test-fixtures.ts";
import { activityWireFixture } from "./ticket-activity-reader.test-fixtures.ts";
import { fixtureDetail, fixturePost } from "../home/dashboard.test-fixtures.ts";
import type { TicketEventDetail } from "#lib/generated/ticket-api.ts";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

test("saved conversation, self-report and participation remain distinct; stable reply source opens without invented Worker state", async () => {
  const { ticket, conversation } = activityFixture();
  const openPost = vi.fn(async () => {});
  const view = render(TicketActivity, {
    ticket,
    posts: ticket.events,
    conversation,
    openPost,
  });
  expect(view.getByText(/Current activity unknown. These are saved posts/))
    .toBeTruthy();
  expect(view.getByText("Reply saved")).toBeTruthy();
  expect(view.getByText("Last self-report (not live activity)")).toBeTruthy();
  await fireEvent.click(view.getByRole("button", { name: /More evidence/ }));
  expect(view.getAllByText("Participation only")).toHaveLength(2);
  expect(view.getByText("Designer")).toBeTruthy();
  await fireEvent.click(
    view.getByRole("button", { name: "Read reply source" }),
  );
  expect(openPost).toHaveBeenCalledWith("post:3-outside-range");
  expect(view.container.textContent).not.toMatch(
    /Worker running|Runtime accepted|unfinished tasks|heartbeat/i,
  );
});

// 本番Timeline -> 履歴HTTP reader/parser -> projectionを接続。API境界だけfixture。
// 同じTicketで取得済み区間・編集中postを維持し、最新detailを親へ返す更新入口を検証する。
test("refresh updates evidence and returns latest affected detail without discarding a loaded range or post draft", async () => {
  const { ticket, directory } = activityWireFixture();
  ticket.events = ticket.events.slice(0, 2);
  const updated = structuredClone(ticket);
  updated.assignment_tracking[0].tracking = {
    status: "waiting",
    progress: "Waiting after inspection",
  };
  updated.events[1].body = "Changed on server";
  updated.events[1].body_digest = "c".repeat(64);
  let memberReads = 0;
  vi.stubGlobal(
    "fetch",
    vi.fn(async (_path: string, init: RequestInit) => {
      if (_path.endsWith("/conversation-members")) {
        memberReads++;
        return Response.json(directory);
      }
      const before = JSON.parse(String(init.body)).event_cursor;
      const value = structuredClone(updated);
      if (before === "100") {
        value.events = [
          fixturePost("Earlier post", {
            is_initial: false,
            sequence: 99,
            event_ref: "post:99",
          }),
        ];
      }
      return Response.json(value);
    }),
  );
  const onrefresh = vi.fn();
  const view = render(TicketTimeline, {
    ticket,
    path: "/api/ticket",
    busy: false,
    load: async (post: TicketEventDetail) => post,
    save: async () => {},
    onrefresh,
  });
  await fireEvent.click(
    view.getByRole("button", { name: "Load earlier history" }),
  );
  await waitFor(() =>
    expect(view.getByText("Earlier post", { selector: ".rich-markdown p" }))
      .toBeTruthy()
  );
  // 本番のrange追加だけでは名簿を反復取得しない。
  expect(memberReads).toBe(1);
  expect(view.getByText("Reply saved")).toBeTruthy();
  const article = view.getAllByRole("article", { name: "Discussion post" })
    .find((node) => node.textContent?.includes("frontend patch"))!;
  await fireEvent.click(
    within(article).getByRole("button", { name: "Edit post" }),
  );
  await fireEvent.input(view.getByRole("textbox", { name: "Post body" }), {
    target: { value: "Keep this local draft" },
  });
  await fireEvent.click(view.getByRole("button", { name: "Refresh history" }));
  await waitFor(() => expect(onrefresh).toHaveBeenCalledTimes(1));
  await waitFor(() => expect(memberReads).toBe(2));
  expect(onrefresh.mock.calls[0][0].assignment_tracking[0].tracking.status)
    .toBe("waiting");
  const overview = within(
    view.getByRole("region", { name: "Conversation evidence" }),
  );
  expect(overview.getByText("waiting — Waiting after inspection")).toBeTruthy();
  expect(view.getByRole("textbox", { name: "Post body" })).toHaveProperty(
    "value",
    "Keep this local draft",
  );
  expect(view.getByText("Earlier post", { selector: ".rich-markdown p" }))
    .toBeTruthy();
});

test("late refresh on an unmounted Ticket cannot notify or contaminate a different Ticket's evidence", async () => {
  const { ticket } = activityFixture();
  let resolve!: (response: Response) => void;
  vi.stubGlobal(
    "fetch",
    (path: string) =>
      path.endsWith("/conversation-members")
        ? Promise.resolve(Response.json({ candidates: [], next_cursor: null }))
        : new Promise<Response>((done) => {
          resolve = done;
        }),
  );
  const onrefresh = vi.fn();
  const first = render(TicketTimeline, {
    ticket,
    path: "/old",
    busy: false,
    load: async (post: TicketEventDetail) => post,
    save: async () => {},
    onrefresh,
  });
  await fireEvent.click(first.getByRole("button", { name: "Refresh history" }));
  first.unmount();
  const next = render(TicketTimeline, {
    ticket: fixtureDetail("T-949"),
    path: "/new",
    busy: false,
    load: async (post: TicketEventDetail) => post,
    save: async () => {},
  });
  resolve(Response.json(ticket));
  await new Promise((done) => setTimeout(done, 0));
  expect(onrefresh).not.toHaveBeenCalled();
  expect(next.queryByText(/Old report:/)).toBeNull();
  expect(next.getByText(/No posts or self-reports in this view/)).toBeTruthy();
});
