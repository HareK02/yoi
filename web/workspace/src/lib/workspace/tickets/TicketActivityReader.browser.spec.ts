// @vitest-environment happy-dom
import { cleanup, fireEvent, render, waitFor } from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import TicketActivityReader from "./TicketActivityReader.svelte";
import { activityWireFixture } from "./ticket-activity-reader.test-fixtures.ts";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

// 本番reader -> HTTP/parser -> 正規化 -> 本番projection/表示。HTTP応答だけfixture。
test("HTTP directory and public post attributes reach rendered User/Subject participation and outside-range reply source", async () => {
  const { ticket, directory } = activityWireFixture();
  const fetcher = vi.fn(async () => Response.json(directory));
  vi.stubGlobal("fetch", fetcher);
  const openPost = vi.fn(async () => {});
  const view = render(TicketActivityReader, {
    ticket,
    posts: ticket.events,
    path: "/api/w/team/tickets/T-948",
    busy: false,
    openPost,
  });
  await waitFor(() =>
    expect(view.queryByText(/Loading conversation members/)).toBeNull()
  );
  expect(fetcher.mock.calls).toHaveLength(1);
  expect(view.getByText("Reply saved")).toBeTruthy();
  expect(view.getAllByText("Producer")).toHaveLength(2);
  await fireEvent.click(view.getByRole("button", { name: /More evidence/ }));
  expect(view.getAllByText("Participation only")).toHaveLength(2);
  expect(view.getByText("Designer")).toBeTruthy();
  await fireEvent.click(
    view.getByRole("button", { name: "Read reply source" }),
  );
  expect(openPost).toHaveBeenCalledWith("post:3-outside-range");
});

test.each([403, 404])(
  "failed member refresh %s clears old roster and exposes unknown, never a private response or empty success",
  async (status) => {
    const { ticket, directory } = activityWireFixture();
    let failed = false;
    vi.stubGlobal(
      "fetch",
      vi.fn(async () =>
        failed
          ? new Response("SECRET private body", { status })
          : Response.json(directory)
      ),
    );
    const view = render(TicketActivityReader, {
      ticket,
      posts: ticket.events,
      path: "/api/ticket",
      busy: false,
      openPost: async () => {},
    });
    await waitFor(() =>
      expect(view.queryByText(/Loading conversation members/)).toBeNull()
    );
    await fireEvent.click(view.getByRole("button", { name: /More evidence/ }));
    expect(view.getByText("Designer")).toBeTruthy();
    failed = true;
    await view.rerender({ ticket: { ...ticket } });
    await waitFor(() =>
      expect(view.getByRole("status").textContent).toContain(`HTTP ${status}`)
    );
    expect(view.getByRole("status").textContent).toContain(
      "membership unknown",
    );
    expect(view.container.textContent).not.toContain("SECRET");
    expect(view.queryByText("Designer")).toBeNull();
    expect(view.getByText("Reply saved")).toBeTruthy();
    expect(view.getByText(/not a member roster/)).toBeTruthy();
  },
);

test("late old-Workspace directory is fenced even if the fetcher ignores abort and retained Ticket id matches", async () => {
  const { ticket, directory } = activityWireFixture();
  let resolve!: (response: Response) => void;
  let signal: AbortSignal | undefined;
  vi.stubGlobal(
    "fetch",
    vi.fn(async (path: string, init: RequestInit) => {
      if (path.startsWith("/old")) {
        signal = init.signal as AbortSignal;
        return await new Promise<Response>((done) => {
          resolve = done;
        });
      }
      return Response.json({ candidates: [], next_cursor: null });
    }),
  );
  const view = render(TicketActivityReader, {
    ticket,
    posts: [],
    path: "/old/ticket",
    busy: false,
    openPost: async () => {},
  });
  await waitFor(() => expect(resolve).toBeTypeOf("function"));
  await view.rerender({ ticket: { ...ticket }, path: "/new/ticket" });
  await waitFor(() =>
    expect(view.queryByText(/Loading conversation members/)).toBeNull()
  );
  expect(signal?.aborted).toBe(true);
  resolve(Response.json(directory));
  await new Promise((done) => setTimeout(done, 0));
  expect(view.queryByText("Designer")).toBeNull();
  expect(view.queryByText("Mika")).toBeNull();
});

test("invalid identity or reply attributes are visible as unknown context, without manufacturing a reply", async () => {
  const { ticket } = activityWireFixture();
  ticket.events[1].attributes.reply_to = " ";
  vi.stubGlobal(
    "fetch",
    vi.fn(async () => Response.json({ candidates: [], next_cursor: null })),
  );
  const view = render(TicketActivityReader, {
    ticket,
    posts: ticket.events,
    path: "/api/ticket",
    busy: false,
    openPost: async () => {},
  });
  await waitFor(() =>
    expect(view.queryByText(/Loading conversation members/)).toBeNull()
  );
  expect(
    view.getByText(
      "Post identity or reply context unavailable. Read the source post.",
    ),
  ).toBeTruthy();
  expect(view.queryByRole("button", { name: "Read reply source" })).toBeNull();
});
