import { HttpResponseError } from "#lib/workspace/api/http.ts";
declare const Deno: {
  test(name: string, fn: () => void | Promise<void>): void;
};
function ordered(value: unknown): unknown {
  return Array.isArray(value)
    ? value.map(ordered)
    : value && typeof value === "object"
    ? Object.fromEntries(
      Object.entries(value).sort(([a], [b]) => a.localeCompare(b)).map((
        [key, item],
      ) => [key, ordered(item)]),
    )
    : value;
}
function assertEquals(actual: unknown, expected: unknown): void {
  if (JSON.stringify(ordered(actual)) !== JSON.stringify(ordered(expected))) {
    throw new Error(
      `Expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`,
    );
  }
}
function assertStringIncludes(actual: string, expected: string): void {
  if (!actual.includes(expected)) {
    throw new Error(`${actual} does not include ${expected}`);
  }
}
import { observeOperation, operationError } from "./ticket-operations.ts";

Deno.test("operation snapshots are serialized once rather than silently rebased for exact retry", () => {
  const body = {
    operation_key: "saved",
    tag_ids: ["stable-id"],
    expected_tag_ids: [] as string[],
  };
  const operation = observeOperation("/tags", "PUT", body);
  body.tag_ids[0] = "renamed-id";
  assertEquals(JSON.parse(operation.body!).tag_ids, ["stable-id"]);
});
Deno.test("conflict, permission, unavailable and unknown errors never claim successful mutation", () => {
  assertStringIncludes(
    operationError(new HttpResponseError({ status: 409, kind: "other_media" })),
    "Stale observation",
  );
  assertStringIncludes(
    operationError(new HttpResponseError({ status: 403, kind: "other_media" })),
    "Permission denied",
  );
  assertStringIncludes(
    operationError(new HttpResponseError({ status: 404, kind: "other_media" })),
    "unavailable",
  );
  assertStringIncludes(
    operationError(new Error("network response lost")),
    "Outcome unknown",
  );
});
