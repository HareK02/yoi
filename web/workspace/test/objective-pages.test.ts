import {
  assert,
  assertEquals,
  assertFalse,
  assertStringIncludes,
} from "jsr:@std/assert";
import { redirect } from "@sveltejs/kit";
import { settle } from "../src/lib/workspace/navigation/deferred.ts";
import { load } from "../src/routes/w/[workspaceId]/objectives/[objectiveId]/+page.ts";

// 本番loaderとHTTP parserを接続し、fetchと親の認証境界だけを代替する。
// Backend側のmigration対応とticket.read認可は、このsuiteでは検証しない。
function event(
  objectiveId: string,
  fetch: typeof globalThis.fetch,
  parent: () => Promise<unknown> = async () => ({}),
): Parameters<typeof load>[0] {
  return {
    params: { workspaceId: "team space", objectiveId },
    url: new URL(
      "https://workspace.test/w/team%20space/objectives/old?q=mine#entry",
    ),
    fetch,
    parent,
  } as unknown as Parameters<typeof load>[0];
}

Deno.test("legacy Objective detail resolves its kind explicitly and redirects to the canonical Ticket with suffix", async () => {
  for (
    const [oldReference, apiReference] of [
      ["O-10-old-title", "O-10"],
      ["old-objective-internal-id", "old-objective-internal-id"],
    ]
  ) {
    const calls: [unknown, unknown][] = [];
    const result = await settle(load(event(oldReference, (input, init) => {
      calls.push([input, init]);
      return Promise.resolve(
        Response.json({ ticket_id: "canonical-ticket-internal-id" }),
      );
    })));
    assertEquals(calls, [[
      `/api/w/team%20space/tickets/migration-origins/objective/${apiReference}`,
      undefined,
    ]]);
    assert(!result.ok);
    assertEquals(result.failure.status, 308);
    assertEquals(
      result.failure.redirect,
      "/w/team%20space/tickets/canonical-ticket-internal-id?q=mine#entry",
    );
  }
});

Deno.test("legacy Objective detail preserves HTTP read failures without redirecting or exposing response text", async () => {
  for (const status of [401, 403, 404, 500, 503]) {
    const result = await settle(load(event(
      "O-10",
      () =>
        Promise.resolve(
          new Response("private backend diagnostic", { status }),
        ),
    )));
    assert(!result.ok);
    assertEquals(result.failure.status, status);
    assertEquals(result.failure.redirect, null);
    assertFalse(result.failure.message.includes("private backend diagnostic"));
  }
});

Deno.test("legacy Objective detail refuses invalid metadata, malformed JSON and transport failure", async () => {
  const responses = [
    () => Promise.resolve(Response.json(null)),
    () => Promise.resolve(Response.json({})),
    () => Promise.resolve(Response.json({ ticket_id: "" })),
    () => Promise.resolve(Response.json({ ticket_id: 12 })),
    () => Promise.resolve(new Response("not JSON")),
    () => Promise.reject(new Error("private transport diagnostic")),
  ];
  for (const fetch of responses) {
    const result = await settle(load(event("O-10", fetch)));
    assert(!result.ok);
    assertEquals(result.failure.redirect, null);
    assertEquals(result.failure.status, null);
    assertFalse(result.failure.message.includes("private transport diagnostic"));
  }
});

Deno.test("legacy Objective detail waits for parent admission and does not fetch after an auth redirect", async () => {
  let release!: () => void;
  const admission = new Promise<void>((resolve) => {
    release = resolve;
  });
  let calls = 0;
  const pending = settle(load(event("O-10", () => {
    ++calls;
    return Promise.resolve(Response.json({ ticket_id: "canonical-id" }));
  }, async () => {
    await admission;
    redirect(307, "/login?returnTo=%2Fw%2Fteam%2Fobjectives%2FO-10");
  })));
  await Promise.resolve();
  assertEquals(calls, 0);
  release();
  const result = await pending;
  assert(!result.ok);
  assertEquals(result.failure.status, 307);
  assertEquals(
    result.failure.redirect,
    "/login?returnTo=%2Fw%2Fteam%2Fobjectives%2FO-10",
  );
  assertEquals(calls, 0);
});

Deno.test("legacy Objective list remains a suffix-preserving redirect without an API read", async () => {
  const source = await Deno.readTextFile(new URL(
    "../src/routes/w/[workspaceId]/objectives/+page.ts",
    import.meta.url,
  ));
  assertStringIncludes(source, "redirect(");
  assertStringIncludes(source, "/tickets");
  assert(source.includes("browserUrlSuffix(url)"));
  assertFalse(source.includes("fetch("));
  assertFalse(source.includes("workspaceApiPath"));
});
