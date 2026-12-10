// @vitest-environment happy-dom
import { cleanup, fireEvent, render, waitFor, type RenderResult } from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import type {
  TicketAssignmentTrackingProjection,
  TicketDetail,
} from "#lib/generated/ticket-api.ts";
import { fixtureDetail } from "../home/dashboard.test-fixtures.ts";
import TicketHandling from "./TicketHandling.svelte";
import TicketTags from "./TicketTags.svelte";
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});
const assignment = (
  id = "delegation-1",
  status: "waiting" | "done" = "waiting",
): TicketAssignmentTrackingProjection => ({
  workspace_id: "team",
  ticket_id: "T-1",
  assignment_id: id,
  role: "orchestrator",
  principal: { kind: "subject", subject_id: "subject-a" },
  assigned_by: "user",
  assigned_at: "2026-01-01T00:00:00Z",
  current: true,
  tracking: {
    status,
    waiting_reason: status === "waiting" ? "User answer needed" : null,
    result: status === "done" ? "Options returned" : null,
  },
  last_event_id: "event-1",
});
function detail(row = assignment()): TicketDetail {
  return {
    ...fixtureDetail("T-1"),
    action_eligibility: {
      ...fixtureDetail("T-1").action_eligibility,
      can_assign_orchestrator: true,
      can_unassign_orchestrator: true,
    },
    assignment_tracking: [row],
    assignments: [{
      assignment_id: row.assignment_id,
      role: row.role,
      principal: row.principal,
      assigned_by: row.assigned_by,
      assigned_at: row.assigned_at,
    }],
  };
}
function reads(path: string, row: TicketAssignmentTrackingProjection) {
  if (path.includes("/subjektiv/subjects")) return Response.json({ limit: 100, items: [{ id: "subject-a", role: "Research", state: "active", behavior_md: "", memory_fingerprint: "f", created_at: "2026-01-01T00:00:00Z", updated_at: "2026-01-01T00:00:00Z" }], has_more: false, next_cursor: null });
  if (path.includes("/assignment-tracking/assignments")) {
    return Response.json({ items: [row], next_assignment_id: null });
  }
  throw new Error(`Unexpected read ${path}`);
}
test("a comment to Subject response loss keeps exact assignment/event/key/body for retry even when observed responsibility changes", async () => {
  const row = assignment();
  const sent: string[] = [];
  let attempts = 0;
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const path = String(input);
      if (path.endsWith("/assignment-answer")) {
        sent.push(String(init?.body));
        if (++attempts === 1) throw new Error("response lost");
        return Response.json({
          assignment_id: row.assignment_id,
          input_event_id: "input-2",
          event_index: 2,
        });
      }
      return reads(path, row);
    }),
  );
  const refresh = vi.fn(async () => {});
  const view = render(TicketHandling, {
    workspaceId: "team",
    ticket: detail(row),
    refresh,
  });
  await fireEvent.input(
    view.getByLabelText("Comment to Subject"),
    { target: { value: "Use option B" } },
  );
  await fireEvent.click(view.getByText("Send comment to Subject"));
  await waitFor(() => expect(view.getByText(/Outcome unknown\./)).toBeTruthy());
  await view.rerender({ ticket: detail(assignment("delegation-2")) });
  expect(
    (view.getByText("Send comment to Subject") as HTMLButtonElement)
      .disabled,
  ).toBe(true);
  await fireEvent.click(view.getByText("Retry exact operation"));
  await waitFor(() => expect(refresh).toHaveBeenCalledTimes(1));
  expect(sent).toHaveLength(2);
  expect(sent[1]).toBe(sent[0]);
  expect(JSON.parse(sent[1])).toEqual({
    assignment_id: "delegation-1",
    expected_last_event_id: "event-1",
    body: "Use option B",
    operation_key: expect.any(String),
  });
  expect(view.container.textContent).toContain("Handling status is unchanged");
});
test("a done reissue persists before a failed refresh and does not pretend delivery or execution succeeded", async () => {
  const row = assignment("delegation-1", "done");
  const sent: unknown[] = [];
  const paths: string[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      paths.push(String(input));
      if (init?.method === "PUT") {
        sent.push(JSON.parse(String(init.body)));
        return Response.json({
          workspace_id: "team",
          ticket_id: "T-1",
          assignment: {
            assignment_id: "delegation-2",
            workspace_id: "team",
            ticket_id: "T-1",
            role: "orchestrator",
            principal: row.principal,
            assigned_at: row.assigned_at,
            assigned_by: row.assigned_by,
          },
        });
      }
      return reads(String(input), row);
    }),
  );
  const view = render(TicketHandling, {
    workspaceId: "team",
    ticket: detail(row),
    refresh: vi.fn(async () => {
      throw new Error("refresh unavailable");
    }),
  });
  await fireEvent.click(view.getByRole("button", { name: "Change responsible Subject" }));
  await waitFor(() => expect(view.queryByText("Loading Subjects…")).toBeNull());
  // Current Subject is the observed reissue candidate; different-Subject native selection is covered in Playwright.
  await fireEvent.click(view.getByText("Request again (new assignment)"));
  await waitFor(() =>
    expect(view.getByText(/Assignment operation saved: delegation-2/))
      .toBeTruthy()
  );
  expect(sent).toHaveLength(1);
  expect(sent[0]).toMatchObject({ expected_assignment_id: "delegation-1" });
  expect(view.queryByText("Retry exact operation")).toBeNull();
  await waitFor(() =>
    expect(view.getByRole("alert").textContent).toContain(
      "Operation saved; latest projection unavailable",
    )
  );
  expect(view.container.querySelector(".ticket-delivery")).toBeNull();
  expect(view.queryByText("Delivery and execution")).toBeNull();
  expect(paths.some((path) => path.includes("assignment-diagnostics"))).toBe(false);
  expect(view.container.textContent).toContain("Self-reported handling: done");
});
test("classification conflict keeps stable IDs and the original observed set across an exact retry", async () => {
  const tag = {
    workspace_id: "team",
    id: "tag-1",
    name: "closed",
    last_operation_key: "tag-create",
    deleted: false,
  };
  const requests: string[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
      if (init?.method === "PUT") {
        requests.push(String(init.body));
        return new Response("", { status: 409 });
      }
      return Response.json([tag]);
    }),
  );
  const view = render(TicketTags, {
    workspaceId: "team",
    ticket: { ...detail(), tags: [] },
    refresh: vi.fn(async () => {}),
  });
  await waitFor(() => expect(view.queryByText("Loading tag catalog…")).toBeNull());
  await fireEvent.click(view.getByRole("button", { name: "Edit tags" }));
  await fireEvent.click(view.getByLabelText("closed"));
  await fireEvent.click(view.getByText("Save classification"));
  await waitFor(() => expect(view.getByText(/Stale observation/)).toBeTruthy());
  await view.rerender({ ticket: { ...detail(), tags: [tag] } });
  await fireEvent.click(view.getByText("Retry exact tag operation"));
  await waitFor(() => expect(requests).toHaveLength(2));
  expect(requests[1]).toBe(requests[0]);
  expect(JSON.parse(requests[1])).toMatchObject({
    expected_tag_ids: [],
    tag_ids: ["tag-1"],
  });
  expect((view.getByText("Save classification") as HTMLButtonElement).disabled)
    .toBe(true);
  await waitFor(() => expect((view.getByRole("button", { name: "Refresh and reconcile tags" }) as HTMLButtonElement).disabled).toBe(false));
  await fireEvent.click(view.getByRole("button", { name: "Refresh and reconcile tags" }));
  await waitFor(() => expect(view.queryByRole("button", { name: "Retry exact tag operation" })).toBeNull());
  expect(view.getByRole("button", { name: "Remove closed from selection" })).toBeTruthy();
  expect(view.getByText(/Ticket tags changed while editing/)).toBeTruthy();
  expect((view.getByRole("button", { name: "Save classification" }) as HTMLButtonElement).disabled).toBe(true);
  expect(requests).toHaveLength(2);
});

// These exercise rendered controls through the production HTTP/parsing helpers.
// The HTTP boundary is fixture-backed, not an authorization or persistence proof.
const classificationTag = (id: string, name: string, deleted = false) => ({ workspace_id: "team", id, name, deleted, last_operation_key: `created-${id}` });
const alpha = classificationTag("tag-alpha", "Alpha");
const beta = classificationTag("tag-beta", "Beta");
const gamma = classificationTag("tag-gamma", "Gamma");

async function editTags(view: RenderResult<typeof TicketTags>) {
  await waitFor(() => expect(view.queryByText("Loading tag catalog…")).toBeNull());
  await fireEvent.click(view.getByRole("button", { name: "Edit tags" }));
}

test("searchable multiselect keeps selections visible across filtering, cancels drafts and saves only Ticket tag IDs", async () => {
  const requests: { method?: string; path: string; body: unknown }[] = [];
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    if (init?.method) {
      requests.push({ method: init.method, path: String(input), body: JSON.parse(String(init.body)) });
      return Response.json([beta, gamma]);
    }
    return Response.json([alpha, beta, gamma, classificationTag("retired", "Retired", true)]);
  }));
  const initial = { ...detail(), tags: [alpha] };
  const refresh = vi.fn(async (): Promise<void> => { await view.rerender({ ticket: { ...initial, tags: [beta, gamma] } }); });
  const view = render(TicketTags, { workspaceId: "team", ticket: initial, refresh });
  expect(view.queryByRole("searchbox", { name: "Search tags" })).toBeNull();
  expect(view.getByText("Alpha")).toBeTruthy();
  expect(view.queryByRole("textbox", { name: "New tag name" })).toBeNull();
  await editTags(view);
  const search = view.getByRole("searchbox", { name: "Search tags" });
  expect(document.activeElement).toBe(search);
  expect(view.getByRole("button", { name: "Remove Alpha from selection" })).toBeTruthy();
  await fireEvent.input(search, { target: { value: "bE" } });
  expect(view.queryByRole("checkbox", { name: "Alpha" })).toBeNull();
  await fireEvent.click(view.getByRole("checkbox", { name: "Beta" }));
  expect(view.getByRole("button", { name: "Remove Alpha from selection" })).toBeTruthy();
  expect(view.getByRole("button", { name: "Remove Beta from selection" })).toBeTruthy();
  await fireEvent.input(search, { target: { value: "nothing matches" } });
  expect(view.getByText("No matching tags.")).toBeTruthy();
  expect(view.getByRole("button", { name: "Remove Beta from selection" })).toBeTruthy();
  await fireEvent.keyDown(search, { key: "Enter" });
  expect(requests).toHaveLength(0);
  await fireEvent.click(view.getByRole("button", { name: "Remove Alpha from selection" }));
  await fireEvent.click(view.getByRole("button", { name: "Cancel" }));
  expect(view.getByText("Alpha")).toBeTruthy();
  expect(view.queryByRole("button", { name: "Remove Beta from selection" })).toBeNull();
  expect(document.activeElement).toBe(view.getByRole("button", { name: "Edit tags" }));
  expect(requests).toHaveLength(0);
  await editTags(view);
  expect((view.getByRole("searchbox", { name: "Search tags" }) as HTMLInputElement).value).toBe("");
  expect((view.getByRole("checkbox", { name: "Alpha" }) as HTMLInputElement).checked).toBe(true);
  expect((view.getByRole("checkbox", { name: "Beta" }) as HTMLInputElement).checked).toBe(false);
  expect(view.queryByRole("checkbox", { name: "Retired" })).toBeNull();
  await fireEvent.click(view.getByRole("checkbox", { name: "Beta" }));
  await fireEvent.click(view.getByRole("checkbox", { name: "Gamma" }));
  await fireEvent.click(view.getByRole("button", { name: "Remove Alpha from selection" }));
  await fireEvent.click(view.getByRole("button", { name: "Save classification" }));
  await waitFor(() => expect(refresh).toHaveBeenCalledTimes(1));
  expect(requests).toEqual([{ method: "PUT", path: "/api/w/team/tickets/internal-T-1/tags", body: {
    expected_tag_ids: [alpha.id], tag_ids: [beta.id, gamma.id], operation_key: expect.any(String),
  } }]);
  await waitFor(() => expect(view.queryByRole("form", { name: "Edit classification tags" })).toBeNull());
  expect(view.getByText("Beta")).toBeTruthy();
  expect(view.getByText("Gamma")).toBeTruthy();
});

test("tag permission rejection preserves the unsaved selection and exact retry without claiming success", async () => {
  const requests: string[] = [];
  vi.stubGlobal("fetch", vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
    if (init?.method === "PUT") { requests.push(String(init.body)); return new Response("", { status: 403 }); }
    return Response.json([alpha, beta]);
  }));
  const refresh = vi.fn(async () => {});
  const view = render(TicketTags, { workspaceId: "team", ticket: { ...detail(), tags: [alpha] }, refresh });
  await editTags(view);
  expect(view.getByRole("button", { name: "Remove Alpha from selection" })).toBeTruthy();
  await fireEvent.input(view.getByRole("searchbox", { name: "Search tags" }), { target: { value: "beta" } });
  await fireEvent.click(view.getByRole("checkbox", { name: "Beta" }));
  await fireEvent.click(view.getByRole("button", { name: "Save classification" }));
  await waitFor(() => expect(view.getByRole("alert").textContent).toContain("Permission denied"));
  expect(view.queryByText("Tag operation saved.")).toBeNull();
  expect(view.getByRole("button", { name: "Remove Alpha from selection" })).toBeTruthy();
  expect(view.getByRole("button", { name: "Remove Beta from selection" })).toBeTruthy();
  expect((view.getByRole("searchbox", { name: "Search tags" }) as HTMLInputElement).value).toBe("beta");
  expect(JSON.parse(requests[0])).toMatchObject({ expected_tag_ids: [alpha.id], tag_ids: [alpha.id, beta.id] });
  expect((view.getByRole("button", { name: "Save classification" }) as HTMLButtonElement).disabled).toBe(true);
  await fireEvent.click(view.getByRole("button", { name: "Retry exact tag operation" }));
  await waitFor(() => expect(requests).toHaveLength(2));
  expect(requests[1]).toBe(requests[0]);
  expect(refresh).not.toHaveBeenCalled();
});

test("same-Ticket refresh retains the tag draft and search instead of overwriting concurrent selections", async () => {
  const fetcher = vi.fn(async () => Response.json([alpha, beta, gamma]));
  vi.stubGlobal("fetch", fetcher);
  const view = render(TicketTags, { workspaceId: "team", ticket: { ...detail(), tags: [alpha] }, refresh: vi.fn(async () => {}) });
  await editTags(view);
  await fireEvent.input(view.getByRole("searchbox", { name: "Search tags" }), { target: { value: "beta" } });
  await fireEvent.click(view.getByRole("checkbox", { name: "Beta" }));
  await view.rerender({ ticket: { ...detail(), tags: [alpha, gamma] } });
  expect(view.getByRole("button", { name: "Remove Beta from selection" })).toBeTruthy();
  expect(view.queryByRole("button", { name: "Remove Gamma from selection" })).toBeNull();
  expect((view.getByRole("searchbox", { name: "Search tags" }) as HTMLInputElement).value).toBe("beta");
  expect(view.getByText(/Ticket tags changed while editing/)).toBeTruthy();
  expect((view.getByRole("button", { name: "Save classification" }) as HTMLButtonElement).disabled).toBe(true);
  await fireEvent.click(view.getByRole("button", { name: "Cancel" }));
  expect(view.getByText("Gamma")).toBeTruthy();
  await editTags(view);
  expect((view.getByRole("checkbox", { name: "Gamma" }) as HTMLInputElement).checked).toBe(true);
  expect((view.getByRole("checkbox", { name: "Beta" }) as HTMLInputElement).checked).toBe(false);
  expect(view.queryByText(/Ticket tags changed while editing/)).toBeNull();
  expect(fetcher).toHaveBeenCalledTimes(1);
});

test("Workspace dictionary is explicit and separate from Ticket selection, with observed-key rename and delete scope", async () => {
  let catalog = [alpha, beta];
  const requests: unknown[] = [];
  vi.stubGlobal("confirm", vi.fn(() => true));
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    if (init?.method === "POST") {
      expect(String(input)).toBe("/api/w/team/ticket-tags");
      const request = JSON.parse(String(init.body));
      requests.push(request);
      if (request.action.kind === "rename") {
        const renamed = { ...beta, name: request.action.name, last_operation_key: request.operation_key };
        catalog = [alpha, renamed];
        return Response.json(renamed);
      }
      const removed = { ...catalog[1], deleted: true, last_operation_key: request.operation_key };
      catalog = [alpha, removed];
      return Response.json(removed);
    }
    return Response.json(catalog);
  }));
  const view = render(TicketTags, { workspaceId: "team", ticket: { ...detail(), tags: [alpha] }, refresh: vi.fn(async () => {}) });
  await editTags(view);
  await fireEvent.click(view.getByRole("checkbox", { name: "Beta" }));
  expect(view.queryByRole("region", { name: "Workspace tag dictionary" })).toBeNull();
  await fireEvent.click(view.getByRole("button", { name: "Manage Workspace tags" }));
  expect(view.getByRole("region", { name: "Workspace tag dictionary" })).toBeTruthy();
  expect(view.getByText(/affects the whole Workspace/)).toBeTruthy();
  await fireEvent.change(view.getByRole("combobox", { name: "Existing tag" }), { target: { value: beta.id } });
  expect((view.getByRole("textbox", { name: "Rename tag" }) as HTMLInputElement).value).toBe("Beta");
  await fireEvent.input(view.getByRole("textbox", { name: "Rename tag" }), { target: { value: "Renamed Beta" } });
  await fireEvent.click(view.getByRole("button", { name: "Rename tag" }));
  await waitFor(() => expect(view.getByRole("button", { name: "Remove Renamed Beta from selection" })).toBeTruthy());
  // chip更新はbusy解除より先なので、次の操作が可能になるまで待つ。
  await waitFor(() => expect((view.getByRole("combobox", { name: "Existing tag" }) as HTMLSelectElement).disabled).toBe(false));
  expect(requests[0]).toEqual({ operation_key: expect.any(String), action: { kind: "rename", tag_id: beta.id, expected_last_operation_key: beta.last_operation_key, name: "Renamed Beta" } });
  // Catalog refresh must not discard the unsaved Ticket selection.
  expect(view.getByRole("button", { name: "Remove Alpha from selection" })).toBeTruthy();
  await fireEvent.change(view.getByRole("combobox", { name: "Existing tag" }), { target: { value: beta.id } });
  await fireEvent.click(view.getByRole("button", { name: "Delete tag" }));
  await waitFor(() => expect(requests).toHaveLength(2));
  expect(requests[1]).toEqual({ operation_key: expect.any(String), action: { kind: "delete", tag_id: beta.id, expected_last_operation_key: (requests[0] as { operation_key: string }).operation_key } });
  expect(vi.mocked(confirm).mock.calls[0][0]).toContain("Workspace dictionary and all Tickets");
});

test("dictionary response loss retries the same create operation without resetting the Ticket draft", async () => {
  const requests: string[] = [];
  vi.stubGlobal("fetch", vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
    if (init?.method === "POST") {
      requests.push(String(init.body));
      if (requests.length === 1) throw new Error("response lost");
      return Response.json(gamma);
    }
    return Response.json([alpha, beta, gamma]);
  }));
  const view = render(TicketTags, { workspaceId: "team", ticket: { ...detail(), tags: [alpha] }, refresh: vi.fn(async () => {}) });
  await editTags(view);
  await fireEvent.click(view.getByRole("checkbox", { name: "Beta" }));
  await fireEvent.click(view.getByRole("button", { name: "Manage Workspace tags" }));
  await fireEvent.input(view.getByRole("textbox", { name: "New tag name" }), { target: { value: "Gamma" } });
  await fireEvent.click(view.getByRole("button", { name: "Create tag" }));
  await waitFor(() => expect(view.getByRole("alert").textContent).toContain("Outcome unknown"));
  expect((view.getByRole("textbox", { name: "New tag name" }) as HTMLInputElement).value).toBe("Gamma");
  await fireEvent.click(view.getByRole("button", { name: "Retry exact tag operation" }));
  await waitFor(() => expect(requests).toHaveLength(2));
  expect(requests[1]).toBe(requests[0]);
  await waitFor(() => expect(view.getByText("Tag operation saved.")).toBeTruthy());
  expect(view.getByRole("button", { name: "Remove Beta from selection" })).toBeTruthy();
  expect((view.getByRole("checkbox", { name: "Beta" }) as HTMLInputElement).checked).toBe(true);
});

test("filtered candidate changes retain UI and Investigation selections when all candidates become hidden", async () => {
  const ui = classificationTag("tag-ui", "UI");
  const investigation = classificationTag("tag-investigation", "Investigation");
  const requests: string[] = [];
  vi.stubGlobal("fetch", vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
    if (init?.method === "PUT") { requests.push(String(init.body)); return Response.json([investigation, ui]); }
    return Response.json([investigation, ui]);
  }));
  const view = render(TicketTags, { workspaceId: "team", ticket: { ...detail(), tags: [investigation] }, refresh: vi.fn(async () => {}) });
  await editTags(view);
  const search = view.getByRole("searchbox", { name: "Search tags" });
  await fireEvent.input(search, { target: { value: "UI" } });
  await fireEvent.click(view.getByRole("checkbox", { name: "UI" }));
  expect(view.getByRole("button", { name: "Remove UI from selection" })).toBeTruthy();
  expect(view.getByRole("button", { name: "Remove Investigation from selection" })).toBeTruthy();
  await fireEvent.input(search, { target: { value: "Investigation" } });
  const checkbox = view.getByRole("checkbox", { name: "Investigation" }) as HTMLInputElement;
  expect(checkbox.checked).toBe(true);
  // happy-dom does not implement native Space activation. Exercise the two native
  // checkbox changes here; ticket_detail_ux_test.ts covers actual Space presses.
  await fireEvent.click(checkbox);
  expect(checkbox.checked).toBe(false);
  expect(view.queryByRole("button", { name: "Remove Investigation from selection" })).toBeNull();
  expect(view.getByRole("button", { name: "Remove UI from selection" })).toBeTruthy();
  await fireEvent.click(checkbox);
  expect(checkbox.checked).toBe(true);
  await fireEvent.input(search, { target: { value: "no such tag" } });
  expect(view.getByText("No matching tags.")).toBeTruthy();
  expect(view.queryAllByRole("checkbox")).toHaveLength(0);
  expect(view.getByRole("button", { name: "Remove UI from selection" })).toBeTruthy();
  expect(view.getByRole("button", { name: "Remove Investigation from selection" })).toBeTruthy();
  await fireEvent.click(view.getByRole("button", { name: "Save classification" }));
  await waitFor(() => expect(requests).toHaveLength(1));
  expect(JSON.parse(requests[0])).toMatchObject({ expected_tag_ids: [investigation.id], tag_ids: [ui.id, investigation.id] });
});

test("a full catalog page does not masquerade as complete search or mark selected tags on later pages unavailable", async () => {
  const firstPage = Array.from({ length: 200 }, (_, index) => classificationTag(`tag-${String(index).padStart(3, "0")}`, `Routine ${index}`));
  const later = classificationTag("tag-zebra", "Zebra");
  const paths: string[] = [];
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => {
    const path = String(input); paths.push(path);
    return Response.json(path.includes("after=") ? [later] : firstPage);
  }));
  const view = render(TicketTags, { workspaceId: "team", ticket: { ...detail(), tags: [later] }, refresh: vi.fn(async () => {}) });
  await editTags(view);
  await fireEvent.input(view.getByRole("searchbox", { name: "Search tags" }), { target: { value: "Zebra" } });
  expect(view.getByText("No matches in loaded tags.")).toBeTruthy();
  expect(view.queryByText(/no longer available/)).toBeNull();
  expect(view.getByRole("button", { name: "Remove Zebra from selection" })).toBeTruthy();
  await fireEvent.click(view.getByRole("button", { name: "Load more tags" }));
  await waitFor(() => expect(view.getByRole("checkbox", { name: "Zebra" })).toBeTruthy());
  expect((view.getByRole("checkbox", { name: "Zebra" }) as HTMLInputElement).checked).toBe(true);
  expect((view.getByRole("searchbox", { name: "Search tags" }) as HTMLInputElement).value).toBe("Zebra");
  expect(view.queryByRole("button", { name: "Load more tags" })).toBeNull();
  const nextQuery = new URL(paths[1], "http://fixture.invalid").searchParams;
  expect(nextQuery.get("after")).toBe("tag-199");
  expect(nextQuery.get("limit")).toBe("200");
});
