import { browserSession } from "#lib/workspace/auth/session-state.ts";
import {
  NotificationController,
  type NotificationGateway,
  type NotificationPage,
  type NotificationState,
  type UserNotification,
} from "./model.ts";
import {
  notificationGateway,
  notificationHref,
  parseNotificationPage,
} from "./api.ts";

declare const Deno: {
  test(name: string, fn: () => void | Promise<void>): void;
};

function assert(value: unknown, message = "assertion failed"): asserts value {
  if (!value) throw new Error(message);
}
const item = (id: number, read_at: string | null = null): UserNotification => ({
  id: String(id),
  at: `2026-12-13T12:${String(Math.floor(id / 60)).padStart(2, "0")}:${
    String(id % 60).padStart(2, "0")
  }Z`,
  read_at,
  target: {
    kind: "ticket_post",
    ticket_ref: `T-${id}`,
    event_ref: `post:${id}`,
  },
});
const page = (
  items: UserNotification[],
  sync = "20",
  next: string | null = null,
): NotificationPage => ({
  workspace_id: "W",
  items,
  removed_ids: [],
  next_cursor: next,
  sync_cursor: sync,
});
function harness(gateway: NotificationGateway) {
  let finish: (() => void) | null = null;
  const controller = new NotificationController(
    gateway,
    (state: NotificationState) => {
      if (!state.loading) finish?.();
    },
  );
  return {
    controller,
    settle(action: () => void) {
      return new Promise<void>((resolve) => {
        finish = () => {
          finish = null;
          resolve();
        };
        action();
      });
    },
  };
}

Deno.test("subscription then HTTP closes initial fetch race and explicit read is the only mutation", async () => {
  const queries: unknown[] = [], reads: string[] = [];
  const h = harness({
    page(query) {
      queries.push(query);
      return Promise.resolve(
        query.after ? page([item(21)], "21") : page([item(20)]),
      );
    },
    read(id) {
      reads.push(id);
      return Promise.resolve(item(Number(id), "2026-12-13T13:00:00Z"));
    },
  });
  await h.settle(() => h.controller.subscribed());
  assert(h.controller.state.items.length === 2 && reads.length === 0);
  assert(JSON.stringify(queries) === '[{},{"after":"20"}]');
  await h.controller.markRead("20");
  assert(
    reads.join() === "20" &&
      h.controller.state.items.find((value) => value.id === "20")?.read_at !==
        null,
  );
  h.controller.dispose();
});

Deno.test("reconnect recovers more than one page by advancing after, deduplicates, and applies read removals", async () => {
  let reconnect = false;
  const afters: string[] = [];
  const h = harness({
    page(query) {
      if (!query.after) {
        return Promise.resolve(
          page([item(reconnect ? 62 : 20)], reconnect ? "62" : "20"),
        );
      }
      afters.push(query.after);
      if (!reconnect) return Promise.resolve(page([], "20"));
      if (query.after === "20") {
        return Promise.resolve(
          page(Array.from({ length: 20 }, (_, n) => item(n + 21)), "62", "40"),
        );
      }
      if (query.after === "40") {
        return Promise.resolve(
          page(Array.from({ length: 20 }, (_, n) => item(n + 41)), "62", "60"),
        );
      }
      return Promise.resolve({
        ...page([item(61), item(62, "read")], "62"),
        removed_ids: ["30"],
      });
    },
    read() {
      throw new Error("not requested");
    },
  });
  await h.settle(() => h.controller.subscribed());
  h.controller.disconnected();
  assert(h.controller.state.items.length === 0);
  reconnect = true;
  await h.settle(() => h.controller.subscribed());
  assert(afters.join() === "20,20,40,60");
  assert(
    Number(h.controller.state.items.length) === 41 &&
      !h.controller.state.items.some((value) => value.id === "30"),
  );
  assert(
    h.controller.state.items.find((value) => value.id === "62")?.read_at ===
      "read",
  );
  h.controller.dispose();
});

Deno.test("late HTTP result after disconnect or account/workspace disposal is never displayed", async () => {
  let resolve!: (page: NotificationPage) => void;
  let delivered = 0;
  const controller = new NotificationController({
    page: () =>
      new Promise((done) => {
        resolve = done;
      }),
    read: () => Promise.resolve(item(1)),
  }, (state) => {
    delivered += state.items.length;
  });
  controller.subscribed();
  controller.disconnected();
  controller.dispose();
  resolve(page([item(1)]));
  await Promise.resolve();
  await Promise.resolve();
  assert(delivered === 0 && controller.state.items.length === 0);
});

Deno.test("large recovery has bounded work and explicit continuation, never a latest-page reset", async () => {
  let calls = 0;
  const h = harness({
    page(query) {
      ++calls;
      return Promise.resolve(
        query.after
          ? page([item(calls)], String(calls), String(calls))
          : page([item(1)], "1"),
      );
    },
    read: () => Promise.resolve(item(1)),
  });
  await h.settle(() => h.controller.subscribed());
  assert(calls === 6 && h.controller.state.catchupPending);
  h.controller.dispose();
});

Deno.test("notification HTTP contract binds workspace and exact item, rejects foreign/malformed pages", async () => {
  const original = globalThis.fetch;
  const seen: string[] = [];
  try {
    globalThis.fetch = ((input: RequestInfo | URL, init?: RequestInit) => {
      const url = new URL(String(input), "https://example.test");
      seen.push(`${init?.method} ${url.pathname}`);
      assert(!url.searchParams.has("account_id"));
      return Promise.resolve(
        Response.json(
          init?.method === "POST" ? item(1, "read") : page([item(1)]),
        ),
      );
    }) as typeof fetch;
    const gateway = notificationGateway("W");
    const signal = new AbortController().signal;
    assert(
      (await gateway.page({ after: 'opaque: {"n":1}' }, signal)).items
        .length === 1,
    );
    assert((await gateway.read("1", signal)).read_at === "read");
    assert(
      seen.join() ===
        "GET /api/w/W/user-notifications,POST /api/w/W/user-notifications/1/read",
    );
    globalThis.fetch = (() =>
      Promise.resolve(
        Response.json({ ...page([]), workspace_id: "other" }),
      )) as typeof fetch;
    let denied = false;
    try {
      await gateway.page({}, signal);
    } catch {
      denied = true;
    }
    assert(denied);
    for (
      const invalid of [null, {}, {
        ...page([]),
        items: Array(101).fill(item(1)),
      }, { ...page([]), sync_cursor: "" }]
    ) {
      let rejected = false;
      try {
        parseNotificationPage(invalid);
      } catch {
        rejected = true;
      }
      assert(rejected);
    }
    const href = new URL(
      notificationHref("space /", {
        ...item(1),
        target: {
          kind: "ticket_post",
          ticket_ref: "T-1",
          event_ref: "post:1 /",
        },
      }),
      "https://example.test",
    );
    assert(
      href.pathname === "/w/space%20%2F/tickets/T-1" &&
        href.searchParams.get("post") === "post:1 /",
    );
  } finally {
    globalThis.fetch = original;
  }
});

Deno.test("invalidation during initial HTTP is coalesced and drained after the subscribed snapshot", async () => {
  let first!: (value: NotificationPage) => void;
  let finish!: () => void;
  const settled = new Promise<void>((resolve) => {
    finish = resolve;
  });
  const queries: string[] = [];
  const controller = new NotificationController({
    page(query) {
      queries.push(query.after ?? "initial");
      if (!query.after) {
        return new Promise((resolve) => {
          first = resolve;
        });
      }
      return Promise.resolve(
        page(
          [item(query.after === "1" ? 2 : 3)],
          query.after === "1" ? "2" : "3",
        ),
      );
    },
    read: () => Promise.reject(new Error("Reads must be explicit")),
  }, (state) => {
    if (!state.loading && state.items.some((item) => item.id === "3")) finish();
  });
  controller.subscribed();
  controller.invalidate();
  assert(queries.length === 1);
  first(page([item(1)], "1"));
  await settled;
  assert(queries.join() === "initial,1,2");
  assert(controller.state.items.length === 3);
  controller.dispose();
});

Deno.test("authentication mutation fences a delayed personal HTTP response", async () => {
  const original = globalThis.fetch;
  let finish!: (value: Response) => void;
  try {
    globalThis.fetch = (() =>
      new Promise((resolve) => {
        finish = resolve;
      })) as typeof fetch;
    const request = notificationGateway("W").page(
      {},
      new AbortController().signal,
    );
    browserSession.invalidate(true);
    finish(Response.json(page([item(1)], "1")));
    let rejected = false;
    try {
      await request;
    } catch {
      rejected = true;
    }
    assert(
      rejected,
      "A response from the old authenticated generation was accepted",
    );
  } finally {
    globalThis.fetch = original;
  }
});

Deno.test("filtered history is page-bounded and preserves the first snapshot watermark", async () => {
  const queries: string[] = [];
  const h = harness({
    page(query) {
      queries.push(query.after ?? query.cursor ?? "initial");
      if (query.after) return Promise.resolve(page([item(1)], "10"));
      return Promise.resolve(
        page([], query.cursor ? "10" : "0", `older-${queries.length}`),
      );
    },
    read: () => Promise.reject(new Error("not requested")),
  });
  await h.settle(() => h.controller.subscribed());
  assert(
    queries.length === 6 && queries[5] === "0",
    "Later history pages skipped concurrent new notifications",
  );
  assert(
    h.controller.state.items[0].id === "1" &&
      h.controller.state.nextCursor === "older-5",
  );
  h.controller.dispose();
});
