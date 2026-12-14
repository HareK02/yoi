declare const Deno: {
  test(name: string, fn: () => void | Promise<void>): void;
  readTextFile(path: URL): Promise<string>;
};

function assertEquals<T>(actual: T, expected: T): void {
  if (JSON.stringify(actual) !== JSON.stringify(expected)) {
    throw new Error(
      `expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`,
    );
  }
}

Deno.test("Ticket authoring creates the target collection without singular authority", async () => {
  const source = await Deno.readTextFile(
    new URL(
      "../../../routes/w/[workspaceId]/tickets/PageContent.svelte",
      import.meta.url,
    ),
  );

  assertEquals(source.includes("const request: NewTicket"), true);
  assertEquals(source.includes("targets: normalizedCreateTargets()"), true);
  assertEquals(source.includes('value="read_write"'), true);
  assertEquals(source.includes('value="read_only"'), true);
  assertEquals(source.includes("repository_key: create"), false);
  assertEquals(source.includes("ref_selector: create"), false);
});

Deno.test("ticket detail keeps the operation rail outside main content", async () => {
  const css = await Deno.readTextFile(
    new URL("../styles/tickets.css", import.meta.url),
  );

  assertEquals(css.includes("container: ticket-detail / inline-size;"), true);
  assertEquals(
    css.includes(".ticket-detail-main {\n    overflow-wrap: anywhere;"),
    true,
  );
  assertEquals(
    css.includes("@container ticket-detail (max-width: 48rem)"),
    true,
  );
  assertEquals(css.includes("min-width: 0;"), true);
});
