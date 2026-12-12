// Keep the existing browser task entry, but exercise the replacement conversation
// path rather than resurrecting the retired Assign/Answer UI.
Deno.test("explicit multi-Subject conversation and legacy history replace assignment inputs", async () => {
  await import("./ticket-conversation.browser.ts");
});
