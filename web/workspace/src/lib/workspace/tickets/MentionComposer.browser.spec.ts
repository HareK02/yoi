// @vitest-environment happy-dom
import { cleanup, fireEvent, render, waitFor, within } from "@testing-library/svelte";
import { afterEach, expect, test } from "vitest";
import MentionComposer from "./MentionComposer.svelte";
const candidates = [
  { kind: "user" as const, account_id: "user-a", display_name: "Mika" },
  { kind: "subject" as const, subject_id: "subject-a", display_name: "Mika" },
  { kind: "subject" as const, subject_id: "subject-b", display_name: "Mika" },
];
afterEach(cleanup);
function mount() {
  const view = render(MentionComposer, { candidates, loading: false, loaded: true, error: null, hasMore: false, load() {} });
  const input = view.getByRole("textbox", { name: "Comment" }) as HTMLTextAreaElement;
  return { ...view, input };
}
async function type(view: ReturnType<typeof mount>, value: string, caret = value.length) {
  await fireEvent.input(view.input, { target: { value, selectionStart: caret, selectionEnd: caret } });
  await fireEvent.focus(view.input);
}

test("in-body completion disambiguates stable identities, supports keyboard and deduplicates repeated mentions", async () => {
  const view = mount();
  await type(view, "Hello @Mi");
  expect(view.getAllByRole("option")).toHaveLength(3);
  await fireEvent.keyDown(view.input, { key: "ArrowDown" });
  await fireEvent.keyDown(view.input, { key: "Enter" });
  await waitFor(() => expect(view.input.value).toBe("Hello @Mika "));
  const recipients = within(view.getByRole("list", { name: "Mentions" }));
  expect(recipients.getByText("Subject · subject-a")).toBeTruthy();
  expect(view.queryByRole("listbox")).toBeNull();
  await type(view, "Hello @Mika @Mi");
  await fireEvent.click(view.getByRole("option", { name: "Mika Subject · subject-b" }));
  expect(recipients.getAllByRole("button")).toHaveLength(2);
  await type(view, "Hello @Mika @Mika @Mi");
  await fireEvent.click(view.getByRole("option", { name: "Mika Subject · subject-a" }));
  expect(recipients.getAllByRole("button")).toHaveLength(2);
  await fireEvent.click(recipients.getByRole("button", { name: "Remove mention Mika Subject · subject-a" }));
  expect(view.input.value).toBe("Hello  @Mika  ");
  expect(recipients.queryByText("Subject · subject-a")).toBeNull();
  expect(recipients.getByText("Subject · subject-b")).toBeTruthy();
});

test("editing or deleting a confirmed token clears recipients, and plain matching text never creates one", async () => {
  const view = mount();
  await type(view, "@Mi");
  await fireEvent.click(view.getByRole("option", { name: "Mika User · user-a" }));
  expect(view.getByRole("list", { name: "Mentions" })).toBeTruthy();
  await type(view, "@Mik ");
  expect(view.queryByRole("list", { name: "Mentions" })).toBeNull();
  await type(view, "@Mika @Mika");
  expect(view.queryByRole("list", { name: "Mentions" })).toBeNull();
});

test("Escape cancels completion and composition Enter does not select a person or swallow the committed text", async () => {
  const view = mount();
  await type(view, "@Mi");
  await fireEvent.keyDown(view.input, { key: "Escape" });
  expect(view.queryByRole("listbox")).toBeNull();
  await type(view, "@M");
  await fireEvent.compositionStart(view.input);
  await fireEvent.keyDown(view.input, { key: "Enter", isComposing: true, keyCode: 229 });
  expect(view.input.value).toBe("@M");
  expect(view.queryByRole("list", { name: "Mentions" })).toBeNull();
  await fireEvent.compositionEnd(view.input);
  await fireEvent.keyDown(view.input, { key: "Enter" });
  expect(view.getByRole("list", { name: "Mentions" })).toBeTruthy();
});
