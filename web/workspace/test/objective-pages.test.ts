import { assert, assertFalse, assertStringIncludes } from "jsr:@std/assert";

const detailLoader = await Deno.readTextFile(new URL(
  "../src/routes/w/[workspaceId]/objectives/[objectiveId]/+page.ts",
  import.meta.url,
));
const listLoader = await Deno.readTextFile(new URL(
  "../src/routes/w/[workspaceId]/objectives/+page.ts",
  import.meta.url,
));

Deno.test("legacy Objective routes only redirect to normal Tickets without reading protected data", () => {
  for (const source of [detailLoader, listLoader]) {
    assertStringIncludes(source, "redirect(");
    assertStringIncludes(source, "/tickets");
    assertFalse(source.includes("fetch("));
    assertFalse(source.includes("apiPath"));
    assertFalse(source.includes("ObjectiveDetail"));
  }
  assertStringIncludes(detailLoader, "encodeURIComponent(`objective:${resourceKey(params.objectiveId)}`)");
  assert(detailLoader.includes("browserUrlSuffix(url)"));
});
