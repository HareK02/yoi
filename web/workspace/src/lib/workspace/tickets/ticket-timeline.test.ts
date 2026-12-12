declare const Deno: {
  test(name: string, fn: () => Promise<void> | void): void;
};
function assertEquals(actual: unknown, expected: unknown): void {
  if (JSON.stringify(actual) !== JSON.stringify(expected)) {
    throw new Error(
      `Expected ${JSON.stringify(expected)}, received ${
        JSON.stringify(actual)
      }`,
    );
  }
}
function assertThrows(operation: () => unknown, _type: typeof Error): void {
  try {
    operation();
  } catch {
    return;
  }
  throw new Error("Expected error");
}
import { fixtureDetail, fixturePost } from "../home/dashboard.test-fixtures.ts";
import {
  historyGaps,
  mergeHistory,
  readHistoryPage,
  replacePost,
} from "./ticket-timeline.ts";
const post = (sequence: number) =>
  fixturePost(`Post ${sequence}`, {
    sequence,
    event_ref: `ticket:${sequence}`,
    is_initial: false,
  });

Deno.test("history pages overlap without duplicate refs and retain numeric order, not arrival order", () => {
  const old = [post(2), post(3), post(4)];
  const edited = { ...post(3), body: "Edited" };
  assertEquals(
    mergeHistory(old, [post(5), edited, post(4)]).map(
      (p) => [p.sequence, p.body],
    ),
    [[2, "Post 2"], [3, "Edited"], [4, "Post 4"], [5, "Post 5"]],
  );
  assertEquals(historyGaps([post(2), post(3), post(8)]), [{
    before: 2,
    count: 2,
  }, { before: 8, count: 4 }]);
  assertEquals(historyGaps([post(0), post(1)]), []);
});

Deno.test("single-post sequence including the initial body never reorders the history sequence", () => {
  const full = {
    ...post(3),
    sequence: 4,
    body: "Full edited post",
    editable: false,
  };
  const replaced = replacePost([post(2), post(3), post(4)], full);
  assertEquals(replaced.map((p) => p.sequence), [2, 3, 4]);
  assertEquals(replaced[1].body, full.body);
  assertEquals(replaced[1].editable, false);
  assertEquals(replacePost([post(2)], full), [post(2)]);
});

Deno.test("history read connects numeric cursors to the strict detail parser and rejects failed partial pages", async () => {
  const paths: Array<[string, unknown]> = [];
  const fetcher = (async (path: string | URL | Request, init?: RequestInit) => {
    paths.push([String(path), JSON.parse(String(init?.body))]);
    return Response.json({
      ...fixtureDetail(),
      events: [post(0)],
      event_count: 4,
    });
  }) as typeof fetch;
  assertEquals(
    (await readHistoryPage("/api/ticket", 4, fetcher)).events[0].event_ref,
    "ticket:0",
  );
  assertEquals(paths, [["/api/ticket/show", {
    event_limit: 100,
    event_cursor: "4",
  }]]);
  for (const status of [403, 503]) {
    let error = "";
    try {
      await readHistoryPage(
        "/api/ticket",
        4,
        (async () => new Response("private", { status })) as typeof fetch,
      );
    } catch (e) {
      error = String(e);
    }
    assertEquals(error.includes(String(status)), true);
    assertEquals(error.includes("private"), false);
  }
  let malformed = false;
  try {
    await readHistoryPage(
      "/api/ticket",
      4,
      (async () =>
        Response.json({
          ...fixtureDetail(),
          events: [{ event_ref: "unsafe" }],
        })) as typeof fetch,
    );
  } catch {
    malformed = true;
  }
  assertEquals(malformed, true);
  assertThrows(() => historyGaps([post(-1)]), Error);
});

Deno.test("same-digest incoming page keeps the full body but takes current editability; a new digest invalidates cached text", () => {
  const complete = post(3);
  const preview = {
    ...complete,
    body: "Short",
    body_truncated: true,
    editable: false,
  };
  assertEquals(mergeHistory([complete], [preview])[0], {
    ...preview,
    body: complete.body,
    body_truncated: false,
  });
  const changed = { ...preview, body_digest: "new-digest" };
  assertEquals(mergeHistory([complete], [changed])[0], changed);
});
