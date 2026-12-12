// @vitest-environment happy-dom
import { cleanup, fireEvent, render, waitFor, within } from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import type { ComponentProps } from "svelte";
import TicketResources from "./TicketResources.svelte";

afterEach(cleanup);
const first = { repository_key: "main", ref_selector: "develop", access: "read_write" as const };
const second = { repository_key: "docs", ref_selector: null, access: "read_only" as const };
function props(save = vi.fn(async () => {})): ComponentProps<typeof TicketResources> {
  return { targets: [first, second], repositories: ["main", "docs", "extra"].map(repository_key => ({ repository_key, default_selector: "develop", kind: "git", provider: "git", source: { kind: "local_path", uri: "/fixture" }, source_fingerprint: "fixture", observed_status: "ready", record_authority: "fixture" })), busy: false, save };
}
async function edit(view: { container: HTMLElement }, key: string) {
  const row = view.container.querySelectorAll("li")[key === "main" ? 0 : 1];
  await fireEvent.click(within(row).getByRole("button", { name: `Edit resource ${key}` }));
}

test("one row edit preserves other displayed values and saves their exact order and null selector", async () => {
  const save = vi.fn(async () => {});
  const view = render(TicketResources, props(save));
  await edit(view, "main");
  expect(view.getAllByRole("textbox")).toHaveLength(1);
  expect(view.getByText("docs", { selector: "strong" })).toBeTruthy();
  expect(view.getByText("Ref not specified")).toBeTruthy();
  await fireEvent.input(view.getByRole("textbox", { name: "Ref selector" }), { target: { value: "work/row" } });
  await fireEvent.click(view.getByRole("button", { name: "Save resource" }));
  await waitFor(() => expect(save).toHaveBeenCalledExactlyOnceWith([{ ...first, ref_selector: "work/row" }, second]));
  await waitFor(() => expect(view.queryByRole("textbox")).toBeNull());
});

test("cancel discards only the row draft; failed permission and transport writes retain it", async () => {
  for (const message of ["Permission denied (403)", "Response lost"]) {
    const save = vi.fn(async () => { throw new Error(message); });
    const view = render(TicketResources, props(save));
    await edit(view, "main");
    await fireEvent.input(view.getByRole("textbox"), { target: { value: "draft" } });
    await fireEvent.click(view.getByRole("button", { name: "Save resource" }));
    await waitFor(() => expect(view.getByRole("alert").textContent).toContain(message));
    const editor = within(view.getByRole("form", { name: "Edit resource main" }));
    expect(editor.getByRole("heading", { name: "Edit resource: main" })).toBeTruthy();
    expect(editor.getByRole("alert")).toBe(view.getByRole("alert"));
    expect(editor.getByRole("button", { name: "Save resource" })).toBeTruthy();
    expect(editor.getByRole("button", { name: "Cancel" })).toBeTruthy();
    expect(view.getByRole("textbox")).toHaveProperty("value", "draft");
    expect(view.getByText("docs", { selector: "strong" })).toBeTruthy();
    await fireEvent.click(view.getByRole("button", { name: "Cancel" }));
    expect(view.getByText("develop", { selector: "code" })).toBeTruthy();
    expect(save).toHaveBeenCalledTimes(1);
    view.unmount();
  }
});

test("removing a row preserves all unaffected resource values", async () => {
  const save = vi.fn(async () => {});
  const view = render(TicketResources, props(save));
  const row = within(view.container.querySelectorAll("li")[1]);
  await fireEvent.click(row.getByRole("button", { name: "Remove resource docs" }));
  await waitFor(() => expect(save).toHaveBeenLastCalledWith([first]));
});

test("pending writes suppress double submission and observed changes to the edited row are rejected", async () => {
  let finish!: () => void;
  const save = vi.fn(() => new Promise<void>(resolve => { finish = resolve; }));
  const source = props(save);
  const view = render(TicketResources, source);
  await edit(view, "main");
  await fireEvent.submit(view.getByRole("form"));
  await fireEvent.submit(view.getByRole("form"));
  expect(save).toHaveBeenCalledTimes(1);
  expect(view.getByRole("status").textContent).toBe("Saving…");
  expect(view.getByRole("button", { name: "Cancel" })).toHaveProperty("disabled", true);
  finish();
  await waitFor(() => expect(view.queryByRole("textbox")).toBeNull());
  await edit(view, "main");
  await fireEvent.input(view.getByRole("textbox"), { target: { value: "local draft" } });
  await view.rerender({ ...source, targets: [{ ...first, ref_selector: "remote-change" }, second] });
  await fireEvent.submit(view.getByRole("form"));
  expect(save).toHaveBeenCalledTimes(1);
  expect(view.getByRole("alert").textContent).toContain("changed while you were editing");
  expect(view.getByRole("textbox")).toHaveProperty("value", "local draft");
});

test("an observed update to another row is preserved without resetting the active draft", async () => {
  const save = vi.fn(async () => {});
  const source = props(save);
  const view = render(TicketResources, source);
  await edit(view, "main");
  await fireEvent.input(view.getByRole("textbox"), { target: { value: "local draft" } });
  const updatedOther = { ...second, ref_selector: "new-docs" };
  await view.rerender({ ...source, targets: [first, updatedOther] });
  await fireEvent.submit(view.getByRole("form"));
  await waitFor(() => expect(save).toHaveBeenCalledWith([{ ...first, ref_selector: "local draft" }, updatedOther]));
});
