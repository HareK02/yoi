// @vitest-environment happy-dom
import { cleanup, fireEvent, render, waitFor, within } from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import { fixtureDetail } from "#lib/workspace/home/dashboard.test-fixtures.ts";
import type { ComponentProps } from "svelte";
import type { TicketDetail } from "#lib/generated/ticket-api.ts";
import PageContent from "./PageContent.svelte";
const ticket = (): TicketDetail => fixtureDetail("T-1");
function data() { return { workspaceId: "team", ticketId: "internal-T-1", ticket: { data: ticket(), error: null }, repositories: { data: { workspace_id: "team", source: "fixture", diagnostics: [], items: [{ repository_key: "main", default_selector: "develop", kind: "git", provider: "git", source: { kind: "local_path", uri: "/fixture/main" }, source_fingerprint: "fixture", observed_status: "ready", record_authority: "fixture" }] }, error: null }, postRef: null } satisfies ComponentProps<typeof PageContent>["data"]; }
afterEach(() => { cleanup(); vi.unstubAllGlobals(); });
function install(handler: (path: string, init?: RequestInit) => Response | Promise<Response>) {
  vi.stubGlobal("fetch", async (path: string, init?: RequestInit) => {
    if (path.endsWith("/parent")) return Response.json(ticket().parent_link);
    if (path.includes("/children?")) return Response.json({ parent_ticket_id: ticket().id, items: [], next_cursor: null, has_more: false });
    if (path.endsWith("/conversation-members")) return Response.json({ candidates: [{ kind: "subject", subject_id: "member-a", display_name: "Participant" }], next_cursor: null });
    if (path.endsWith("/assignment-tracking/assignments?limit=20")) return Response.json({ items: [], next_assignment_id: null });
    return handler(path, init);
  });
}

test("selected in-body identity reaches comment request; lost response retries the same body and identities", async () => {
  const writes: string[] = [];
  install((path, init) => {
    if (path.endsWith("/conversation-candidates")) return Response.json({ candidates: [
      { kind: "subject", subject_id: "a", display_name: "Mika" }, { kind: "subject", subject_id: "b", display_name: "Mika" },
    ], next_cursor: null });
    if (path.endsWith("/conversation-comments")) { writes.push(String(init?.body)); throw new Error("Lost response"); }
    return new Response(null, { status: 403 });
  });
  const view = render(PageContent, { data: data() });
  await waitFor(() => expect(view.container.querySelector("header .ticket-participants")?.textContent).toContain("Participant"));
  expect(view.container.querySelector(".ticket-thread-composer .ticket-participants")).toBeNull();
  const input = view.getByRole("textbox", { name: "Comment" });
  await fireEvent.input(input, { target: { value: "Ask @Mi", selectionStart: 7, selectionEnd: 7 } });
  await fireEvent.focus(input);
  await waitFor(() => expect(view.getByRole("option", { name: "Mika Subject · b" })).toBeTruthy());
  await fireEvent.click(view.getByRole("option", { name: "Mika Subject · b" }));
  await fireEvent.click(view.getByRole("button", { name: "Add comment" }));
  await waitFor(() => expect(view.getByRole("button", { name: "Retry exact comment" })).toBeTruthy());
  expect(JSON.parse(writes[0])).toMatchObject({ body: "Ask @Mika ", mentions: [{ kind: "subject", subject_id: "b" }], reply_to: null });
  expect(input).toHaveProperty("disabled", true);
  await fireEvent.click(view.getByRole("button", { name: "Retry exact comment" }));
  await waitFor(() => expect(writes).toHaveLength(2));
  expect(writes[1]).toBe(writes[0]);
});

test("candidate permission failure is explicit and plain @text never guesses a recipient", async () => {
  const writes: unknown[] = [];
  install((path, init) => {
    if (path.endsWith("/conversation-comments")) { writes.push(JSON.parse(String(init?.body))); return new Response(null, { status: 403 }); }
    return new Response(null, { status: 403 });
  });
  const view = render(PageContent, { data: data() });
  const input = view.getByRole("textbox", { name: "Comment" });
  await fireEvent.input(input, { target: { value: "@Mika", selectionStart: 5, selectionEnd: 5 } });
  await fireEvent.focus(input);
  await waitFor(() => expect(view.getByRole("button", { name: "Retry loading people" })).toBeTruthy());
  expect(view.queryByRole("list", { name: "Mentions" })).toBeNull();
  await fireEvent.click(view.getByRole("button", { name: "Add comment" }));
  await waitFor(() => expect(writes).toHaveLength(1));
  expect(writes[0]).toMatchObject({ body: "@Mika", mentions: [] });
  expect(input).toHaveProperty("value", "@Mika");
});

test("resource row edit retains other rows, failed drafts, and cancel restores saved values", async () => {
  const source = data();
  source.ticket.data.targets = [
    { repository_key: "main", ref_selector: "develop", access: "read_write" },
    { repository_key: "docs", ref_selector: "published", access: "read_only" },
  ];
  let patch: unknown;
  install((_path, init) => {
    if (init?.method === "PATCH") { patch = JSON.parse(String(init.body)); return new Response("Conflict", { status: 409 }); }
    return new Response(null, { status: 403 });
  });
  const view = render(PageContent, { data: source });
  const region = view.getByRole("region", { name: "Repository resources" });
  const resources = within(region);
  expect(resources.getByText("develop")).toBeTruthy();
  const menu = region.querySelector<HTMLDetailsElement>("details.ticket-resource-actions")!;
  expect(menu.open).toBe(false);
  expect(menu.querySelector("summary")?.getAttribute("aria-label")).toBe("Actions for resource main");
  await fireEvent.click(menu.querySelector("summary")!);
  await fireEvent.click(within(menu).getByRole("button", { name: "Edit resource" }));
  expect(resources.getByText("published", { selector: "code" })).toBeTruthy();
  expect(resources.getAllByRole("textbox", { name: "Ref selector" })).toHaveLength(1);
  await fireEvent.input(resources.getByRole("textbox", { name: "Ref selector" }), { target: { value: "work/ux" } });
  await fireEvent.click(resources.getByRole("button", { name: "Save resource" }));
  await waitFor(() => expect(resources.getByRole("alert").textContent).toContain("409"));
  expect(patch).toEqual({ target: { action: "set", targets: [
    { repository_key: "main", ref_selector: "work/ux", access: "read_write" },
    { repository_key: "docs", ref_selector: "published", access: "read_only" },
  ] } });
  expect(resources.getByRole("textbox", { name: "Ref selector" })).toHaveProperty("value", "work/ux");
  await fireEvent.click(resources.getByRole("button", { name: "Cancel" }));
  expect(resources.getByText("develop", { selector: "code" })).toBeTruthy();
  expect(resources.getByText("published", { selector: "code" })).toBeTruthy();
  const currentMenu = region.querySelector("details.ticket-resource-actions")!;
  await fireEvent.click(currentMenu.querySelector("summary")!);
  await fireEvent.click(within(currentMenu as HTMLElement).getByRole("button", { name: "Edit resource" }));
  expect(resources.getByRole("textbox", { name: "Ref selector" })).toHaveProperty("value", "develop");
});

test("cancelling a resource add keeps existing rows; row removal and final clear use the array PATCH contract", async () => {
  const source = data();
  const main = { repository_key: "main", ref_selector: "develop", access: "read_write" as const };
  const docs = { repository_key: "docs", ref_selector: "published", access: "read_only" as const };
  source.ticket.data.targets = [main, docs];
  source.repositories.data.items.push({ ...source.repositories.data.items[0], repository_key: "docs" });
  const writes: unknown[] = [];
  let current = structuredClone(source.ticket.data);
  install((_path, init) => {
    if (init?.method === "PATCH") {
      const patch = JSON.parse(String(init.body));
      writes.push(patch);
      current = { ...current, targets: patch.target.action === "clear" ? [] : patch.target.targets };
      return Response.json(current);
    }
    return new Response(null, { status: 403 });
  });
  const view = render(PageContent, { data: source });
  const region = view.getByRole("region", { name: "Repository resources" });
  const resources = within(region);
  await fireEvent.click(resources.getByRole("button", { name: "Add repository resource" }));
  expect(resources.getByText("develop", { selector: "code" })).toBeTruthy();
  expect(resources.getByText("published", { selector: "code" })).toBeTruthy();
  await fireEvent.input(resources.getByRole("textbox", { name: "Ref selector" }), { target: { value: "Cancelled add draft" } });
  expect(resources.getByRole("button", { name: "Add resource" })).toHaveProperty("disabled", true);
  await fireEvent.click(resources.getByRole("button", { name: "Cancel" }));
  expect(writes).toEqual([]);
  expect(resources.queryByRole("form", { name: "Add repository resource" })).toBeNull();
  expect(resources.getByText("develop", { selector: "code" })).toBeTruthy();
  expect(resources.getByText("published", { selector: "code" })).toBeTruthy();
  // Repository selection, duplicate suppression and successful add are covered
  // by ticket_followup_ux_test.ts in Chromium. happyDOM does not reliably apply
  // repeated select changes through Svelte's select binding.
  for (const [key, expected] of [["main", [docs]], ["docs", []]] as const) {
    const summary = region.querySelector(`summary[aria-label="Actions for resource ${key}"]`)!;
    await fireEvent.click(summary);
    await fireEvent.click(within(summary.parentElement!).getByRole("button", { name: "Remove resource" }));
    await waitFor(() => expect(region.querySelector(`summary[aria-label="Actions for resource ${key}"]`)).toBeNull());
    expect(writes.at(-1)).toEqual({ target: expected.length ? { action: "set", targets: expected } : { action: "clear" } });
  }
  expect(resources.getByText("No repository targets.")).toBeTruthy();
  expect(resources.queryByRole("button", { name: "Save targets" })).toBeNull();
  expect(resources.queryByRole("button", { name: "Edit resources" })).toBeNull();
});

test("reply to a legacy post never infers its author; two explicit Subjects share the ordinary comment request", async () => {
  const source = data();
  source.ticket.data.initial_post.author = "legacy:unmapped-worker";
  const writes: Record<string, unknown>[] = [];
  install((path, init) => {
    if (path.endsWith("/conversation-candidates")) return Response.json({ candidates: [
      { kind: "subject", subject_id: "a", display_name: "Research" },
      { kind: "subject", subject_id: "b", display_name: "Design" },
    ], next_cursor: null });
    if (path.endsWith("/conversation-comments")) { writes.push(JSON.parse(String(init?.body))); throw new Error("Lost response"); }
    return new Response(null, { status: 403 });
  });
  const view = render(PageContent, { data: source });
  await fireEvent.click(view.getByRole("button", { name: "Reply" }));
  expect(view.getByText(/To notify someone, select them with @/)).toBeTruthy();
  expect(view.queryByRole("list", { name: "Mentions" })).toBeNull();
  const input = view.getByRole("textbox", { name: "Comment" });
  await fireEvent.input(input, { target: { value: "@Research", selectionStart: 9, selectionEnd: 9 } });
  await fireEvent.focus(input);
  await waitFor(() => expect(view.getByRole("option", { name: "Research Subject · a" })).toBeTruthy());
  await fireEvent.keyDown(input, { key: "Enter" });
  await fireEvent.input(input, { target: { value: "@Research @Design", selectionStart: 17, selectionEnd: 17 } });
  await waitFor(() => expect(view.getByRole("option", { name: "Design Subject · b" })).toBeTruthy());
  await fireEvent.keyDown(input, { key: "Enter" });
  expect(view.getByRole("list", { name: "Mentions" }).children).toHaveLength(2);
  await fireEvent.click(view.getByRole("button", { name: "Add comment" }));
  await waitFor(() => expect(writes).toHaveLength(1));
  expect(writes[0]).toMatchObject({ mentions: [{ kind: "subject", subject_id: "a" }, { kind: "subject", subject_id: "b" }], reply_to: source.ticket.data.initial_post.event_ref });
  expect(writes[0]).not.toHaveProperty("assignment_id");
});
