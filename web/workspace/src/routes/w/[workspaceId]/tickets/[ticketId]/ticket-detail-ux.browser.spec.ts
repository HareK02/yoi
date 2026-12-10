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

test("header resource editing replaces the list, retains failed drafts, and cancel restores saved targets", async () => {
  const source = data();
  source.ticket.data.targets = [{ repository_key: "main", ref_selector: "develop", access: "read_write" }];
  let patch: unknown;
  install((_path, init) => {
    if (init?.method === "PATCH") { patch = JSON.parse(String(init.body)); return new Response("Conflict", { status: 409 }); }
    return new Response(null, { status: 403 });
  });
  const view = render(PageContent, { data: source });
  const resources = within(view.getByRole("region", { name: "Repository resources" }));
  expect(resources.getByText("develop")).toBeTruthy();
  await fireEvent.click(resources.getByRole("button", { name: "Edit resources" }));
  expect(resources.queryByText("develop", { selector: "code" })).toBeNull();
  await fireEvent.input(resources.getByRole("textbox", { name: "Ref selector" }), { target: { value: "work/ux" } });
  await fireEvent.click(resources.getByRole("button", { name: "Save targets" }));
  await waitFor(() => expect(patch).toEqual({ target: { action: "set", targets: [{ repository_key: "main", ref_selector: "work/ux", access: "read_write" }] } }));
  expect(resources.getByRole("textbox", { name: "Ref selector" })).toHaveProperty("value", "work/ux");
  await fireEvent.click(resources.getByRole("button", { name: "Cancel resource edit" }));
  expect(resources.getByText("develop")).toBeTruthy();
  await fireEvent.click(resources.getByRole("button", { name: "Edit resources" }));
  expect(resources.getByRole("textbox", { name: "Ref selector" })).toHaveProperty("value", "develop");
});
