// @vitest-environment happy-dom
import { cleanup, fireEvent, render, waitFor } from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import type { TicketEventDetail } from "#lib/generated/ticket-api.ts";
import TicketPost from "./TicketPost.svelte";
import { parseTicketEvent } from "#lib/workspace/api/ticket-browser.ts";

afterEach(cleanup);
function post(overrides: Partial<TicketEventDetail> = {}): TicketEventDetail {
  return { sequence: 0, event_ref: "post-1", kind: "comment", is_initial: true,
    author: "Mika", at: "2026-10-12T09:00:00Z", body: "Original request",
    editable: true, body_truncated: false, body_digest: "a".repeat(64), edited_at: null, edited_by: null, author_worker_key: null, edited_by_worker_key: null,
    attributes: {}, references: [], ...overrides };
}

test.each([true, false])("initial=%s has the same author, timestamp and body-only edit action", async (is_initial) => {
  const value = post({ is_initial, attributes: is_initial ? {} : { assignment_id: "assignment-1", input_event_id: "input-1" } });
  const save = vi.fn(async () => {});
  const load = vi.fn(async () => value);
  const view = render(TicketPost, { post: value, busy: false, load, save });
  expect(view.getByText("Mika")).toBeTruthy();
  expect(view.container.querySelector("time")?.dateTime).toBe(value.at);
  await fireEvent.click(view.container.querySelector("header details.ticket-post-actions > summary")!);
  await fireEvent.click(view.getByRole("button", { name: "Edit post" }));
  expect(view.getByRole("textbox", { name: "Post body" })).toHaveProperty("value", value.body);
  expect(view.getByText("Editing a comment does not resend it. Send additional content as a new comment.")).toBeTruthy();
  expect(view.queryByRole("textbox", { name: "Title" })).toBeNull();
  await fireEvent.input(view.getByRole("textbox", { name: "Post body" }), { target: { value: "Revised request" } });
  await fireEvent.click(view.getByRole("button", { name: "Save post" }));
  await waitFor(() => expect(save).toHaveBeenCalledWith(value, "Revised request"));
  expect(load).toHaveBeenCalledWith(value);
});

test.each([true, false])("initial=%s renders distinct retained Worker references without identity leaks or links", (is_initial) => {
  const value = post({ is_initial, editable: false,
    author: "worker:runtime-a/01a20e6d-0ec3-7ef3-933c-ccc80d10f03a", author_worker_key: "W-1000",
    edited_by: "worker:runtime-b/01a20e6d-0ec3-7ef3-933c-ccc80d10f03a", edited_by_worker_key: "W-1001",
    edited_at: "2026-10-13T11:30:00Z" });
  const view = render(TicketPost, { post: value, busy: false, load: async () => value, save: async () => {} });
  expect(view.getByText("W-1000")).toBeTruthy();
  expect(view.container.querySelector(".ticket-post-edited")?.textContent).toContain("by W-1001");
  expect(view.container.textContent).not.toContain("01a20e6d");
  expect(view.container.textContent).not.toContain("runtime-");
  expect(view.queryByRole("link")).toBeNull();
  expect(view.queryByRole("button", { name: "Edit post" })).toBeNull();
});

test.each([null, "not-a-formal-key"])("unresolved or inaccessible Worker reference %s has a safe fallback", (author_worker_key) => {
  const value = post({ author: "worker:private-runtime/secret-worker-id", author_worker_key,
    edited_by: "worker:missing-runtime/secret-editor-id", edited_by_worker_key: null, edited_at: "2026-10-13T11:30:00Z" });
  const view = render(TicketPost, { post: value, busy: false, load: async () => value, save: async () => {} });
  expect(view.getAllByText(/Worker \(reference unavailable\)/)).toHaveLength(2);
  expect(view.container.textContent).not.toContain("secret-");
  expect(view.container.textContent).not.toContain("runtime");
  expect(view.queryByRole("link")).toBeNull();
});

test("a User display value is not inferred from a key alone", () => {
  const value = post({ author: "Mika", author_worker_key: "W-1000" });
  const view = render(TicketPost, { post: value, busy: false, load: async () => value, save: async () => {} });
  expect(view.getByText("Mika")).toBeTruthy();
  expect(view.queryByText("W-1000")).toBeNull();
});

test("non-editable and unknown-author posts do not infer authorship or editing permission", () => {
  const value = post({ editable: false, author: null, at: null });
  const view = render(TicketPost, { post: value, busy: false, load: async () => value, save: async () => {} });
  expect(view.getByText("Unknown author")).toBeTruthy();
  expect(view.getByText("Unknown time")).toBeTruthy();
  expect(view.queryByRole("button", { name: "Edit post" })).toBeNull();
});

test("edited metadata is separate from the preserved original author and time", () => {
  const value = post({ edited_at: "2026-10-13T11:30:00Z", edited_by: "Rin" });
  const view = render(TicketPost, { post: value, busy: false, load: async () => value, save: async () => {} });
  expect(view.getByText("Mika")).toBeTruthy();
  expect(view.container.querySelector(".ticket-post-edited")?.textContent).toContain("by Rin");
  expect(Array.from(view.container.querySelectorAll("time")).map((time) => time.dateTime)).toEqual([value.at, value.edited_at]);
});

test.each(["close", "state_changed", "plan", "implementation_report"])("immutable %s records never offer post editing", (kind) => {
  const value = post({ kind, is_initial: false });
  const view = render(TicketPost, { post: value, busy: false, load: async () => value, save: async () => {} });
  expect(view.queryByRole("button", { name: "Edit post" })).toBeNull();
});

test.each([false, true])("edited comment discloses its frozen sent text (shortened=%s), while ordinary and unchanged comments do not", async (body_truncated) => {
  const ordinary = parseTicketEvent(post({ is_initial: false, body: "Ordinary comment" }));
  expect(ordinary).not.toHaveProperty("sent_input");
  const view = render(TicketPost, { post: ordinary, busy: false, load: async () => ordinary, save: async () => {} });
  expect(view.getByText("Ordinary comment")).toBeTruthy();
  expect(view.container.querySelector(".ticket-sent-input")).toBeNull();
  expect(view.container.querySelector("header details.ticket-post-actions button")?.textContent).toBe("Edit post");

  const sent_input = { assignment_id: "assignment-1", body: "Original submitted text", body_truncated };
  const edited = parseTicketEvent(post({ is_initial: false, body: "Edited comment text", sent_input, edited_at: "2026-10-13T11:30:00Z", edited_by: "Rin" }));
  expect(edited.sent_input).toEqual(sent_input);
  await view.rerender({ post: edited });
  expect(view.getByText("Edited comment text")).toBeTruthy();
  const disclosure = view.container.querySelector<HTMLDetailsElement>(".ticket-sent-input")!;
  expect(disclosure.open).toBe(false);
  expect(disclosure.querySelector("summary")?.textContent).toBe("Original text sent to Subject");
  expect(disclosure.textContent).toContain("Original submitted text");
  expect(disclosure.textContent?.includes("This sent text is shortened.")).toBe(body_truncated);
  expect(view.container.querySelector("header details.ticket-post-actions button")?.textContent).toBe("Edit post");

  await view.rerender({ post: parseTicketEvent({ ...edited, body: sent_input.body, body_truncated }) });
  expect(view.container.querySelector(".ticket-sent-input")).toBeNull();
});

test("null sent input is absent under the optional-nullable API contract and never replaces current text", () => {
  const value = parseTicketEvent(post({ body: "Current text", sent_input: null }));
  expect(value).not.toHaveProperty("sent_input");
  const view = render(TicketPost, { post: value, busy: false, load: async () => value, save: async () => {} });
  expect(view.getByText("Current text")).toBeTruthy();
  expect(view.container.querySelector(".ticket-sent-input")).toBeNull();
});

test.each([
  ["extra private request field", { assignment_id: "assignment-1", body: "Sent text", body_truncated: false, runtime_request: {} }],
  ["missing assignment", { body: "Sent text", body_truncated: false }],
  ["missing body", { assignment_id: "assignment-1", body_truncated: false }],
  ["missing truncation flag", { assignment_id: "assignment-1", body: "Sent text" }],
  ["non-string assignment", { assignment_id: 1, body: "Sent text", body_truncated: false }],
  ["non-string body", { assignment_id: "assignment-1", body: 1, body_truncated: false }],
  ["non-boolean truncation flag", { assignment_id: "assignment-1", body: "Sent text", body_truncated: "false" }],
  ["oversized assignment", { assignment_id: "a".repeat(262_145), body: "Sent text", body_truncated: false }],
  ["oversized body", { assignment_id: "assignment-1", body: "a".repeat(262_145), body_truncated: false }],
])("sent input parser rejects %s", (_label, sent_input) => {
  expect(() => parseTicketEvent({ ...post(), sent_input })).toThrow();
});

test("truncated post fetches the full body and its observation before editing", async () => {
  const preview = post({ body: "Short preview", body_truncated: true });
  const full = post({ body: "Complete post including the unseen ending", body_digest: "b".repeat(64) });
  const save = vi.fn(async () => {});
  const load = vi.fn(async () => full);
  const view = render(TicketPost, { post: preview, busy: false, load, save });
  expect(view.queryByRole("textbox")).toBeNull();
  await fireEvent.click(view.container.querySelector("header details.ticket-post-actions > summary")!);
  await fireEvent.click(view.getByRole("button", { name: "Edit post" }));
  await waitFor(() => expect(view.getByRole("textbox", { name: "Post body" })).toHaveProperty("value", full.body));
  await fireEvent.click(view.getByRole("button", { name: "Save post" }));
  await waitFor(() => expect(save).toHaveBeenCalledWith(full, full.body));
  expect(load).toHaveBeenCalledWith(preview);
});

test("a failed or still-truncated full-post read cannot open a partial editor", async () => {
  const preview = post({ body: "Short preview", body_truncated: true });
  const save = vi.fn(async () => {});
  const view = render(TicketPost, { post: preview, busy: false, load: async () => preview, save });
  await fireEvent.click(view.container.querySelector("header details.ticket-post-actions > summary")!);
  await fireEvent.click(view.getByRole("button", { name: "Edit post" }));
  await waitFor(() => expect(view.getByRole("alert").textContent).toContain("No partial text can be saved"));
  expect(view.queryByRole("textbox")).toBeNull();
  expect(save).not.toHaveBeenCalled();
});

test("conflicts retain the draft and stale digest until explicit discard and reload", async () => {
  const value = post();
  const current = post({ body: "Another editor's update", body_digest: "c".repeat(64) });
  const save = vi.fn(async () => { throw new Error("HTTP (409)"); });
  const load = vi.fn(async () => current).mockResolvedValueOnce(value);
  const view = render(TicketPost, { post: value, busy: false, load, save });
  await fireEvent.click(view.container.querySelector("header details.ticket-post-actions > summary")!);
  await fireEvent.click(view.getByRole("button", { name: "Edit post" }));
  await fireEvent.input(view.getByRole("textbox", { name: "Post body" }), { target: { value: "My draft" } });
  await fireEvent.click(view.getByRole("button", { name: "Save post" }));
  await waitFor(() => expect(view.getByRole("alert").textContent).toContain("Post update conflict"));
  expect(view.getByRole("textbox", { name: "Post body" })).toHaveProperty("value", "My draft");
  expect(view.getByRole("button", { name: "Save post" })).toHaveProperty("disabled", true);
  expect(save).toHaveBeenCalledWith(value, "My draft");
  expect(load).toHaveBeenCalledWith(value);
  await fireEvent.click(view.getByRole("button", { name: "Discard draft and load current post" }));
  await waitFor(() => expect(view.getByRole("textbox", { name: "Post body" })).toHaveProperty("value", current.body));
  expect(view.getByRole("button", { name: "Save post" })).toHaveProperty("disabled", false);
});

// DOM Testing Library may find controls inside a closed details element. Assert
// disclosure structure/open state rather than treating queryByRole as visibility.
test.each([true, false])("initial=%s keeps Reply, Edit and permalink inside a closed header disclosure", async (is_initial) => {
  const value = post({ is_initial });
  const onreply = vi.fn();
  const view = render(TicketPost, { post: value, busy: false, load: async () => value, save: async () => {}, href: "?post=post-1", onreply });
  const actions = view.container.querySelector<HTMLDetailsElement>("article > header > details.ticket-post-actions")!;
  expect(actions).toBeTruthy();
  expect(actions.open).toBe(false);
  expect(actions.querySelector("summary")?.getAttribute("aria-label")).toBe(is_initial ? "Actions for initial post" : "Post actions");
  expect(Array.from(actions.querySelectorAll("button")).map(node => node.textContent)).toEqual(["Reply", "Edit post"]);
  expect(actions.querySelector("a")?.textContent).toBe("Link to this post");
  expect(actions.querySelector("a")?.getAttribute("href")).toBe("?post=post-1");
  expect(Array.from(view.container.querySelectorAll("button, a")).every(node => actions.contains(node))).toBe(true);
  await fireEvent.click(actions.querySelector("summary")!);
  await fireEvent.click(actions.querySelector("button")!);
  expect(onreply).toHaveBeenCalledWith(value);
});

test("a non-editable other-Worker comment still offers reply and permalink but never editing", () => {
  const value = post({ is_initial: false, editable: false, author: "worker:runtime/other", author_worker_key: "W-7" });
  const view = render(TicketPost, { post: value, busy: false, load: async () => value, save: async () => {}, href: "?post=post-1", onreply: () => {} });
  const actions = view.container.querySelector<HTMLDetailsElement>("header > details.ticket-post-actions")!;
  expect(actions.open).toBe(false);
  expect(Array.from(actions.querySelectorAll("button")).map(node => node.textContent)).toEqual(["Reply"]);
  expect(actions.querySelector("a")?.getAttribute("href")).toBe("?post=post-1");
  expect(view.queryByRole("button", { name: "Edit post" })).toBeNull();
});
