// @vitest-environment happy-dom
import { cleanup, fireEvent, render, waitFor } from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import type { TicketAssignmentTrackingProjection } from "#lib/generated/ticket-api.ts";
import { fixtureDetail } from "#lib/workspace/home/dashboard.test-fixtures.ts";
import TicketHandling from "./TicketHandling.svelte";
afterEach(() => { cleanup(); vi.unstubAllGlobals(); });
const row: TicketAssignmentTrackingProjection = {
  assignment_id: "legacy-1", role: "orchestrator", ticket_id: "internal-T-1", workspace_id: "team",
  assigned_at: "2026-10-13T09:00:00Z", assigned_by: "Mika", current: true,
  principal: { kind: "subject", subject_id: "subject-a" }, last_event_id: "handling-1",
  tracking: { status: "waiting", waiting_reason: "Choose policy", progress: "Compared options", next_action: "Read conversation", result: "Options retained" },
};
function mount(principal = row.principal) {
  const ticket = { ...fixtureDetail("T-1"), assignment_tracking: [{ ...row, principal }], action_eligibility: { ...fixtureDetail("T-1").action_eligibility, can_assign_orchestrator: true, can_unassign_orchestrator: true } };
  const fetcher = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    expect(init?.method ?? "GET").toBe("GET");
    const path = String(input);
    if (path.includes("/assignments?")) return Response.json({ items: [{ ...row, principal }], next_assignment_id: null });
    if (path.includes("/history?")) return Response.json({ items: [{ at: row.assigned_at, event_id: "handling-1", operation_key: "legacy-key", tracking: row.tracking }], next_event_id: null });
    if (path.includes("/assignment-tracking?")) return Response.json([{ ...row, principal }]);
    throw new Error(`Unexpected request ${path}`);
  });
  vi.stubGlobal("fetch", fetcher);
  return { ...render(TicketHandling, { workspaceId: "team", ticket }), fetcher };
}
test("even with legacy mutation eligibility, handling is read-only and folded; ongoing self-reports remain readable", async () => {
  const view = mount();
  await waitFor(() => expect(view.fetcher).toHaveBeenCalledTimes(1));
  expect(view.container.querySelector<HTMLDetailsElement>(".ticket-handling")?.open).toBe(false);
  expect(view.getByText("Self-reported handling: waiting")).toBeTruthy();
  expect(view.getByText("Compared options")).toBeTruthy();
  expect(view.queryByRole("textbox", { name: "Comment to Subject" })).toBeNull();
  expect(view.queryByRole("button", { name: /^(Assign Subject|Change responsible Subject|Request again.*|Release assignment)$/i })).toBeNull();
  expect(view.fetcher.mock.calls.every(([path]) => !String(path).includes("subjektiv/subjects"))).toBe(true);
  await fireEvent.click(view.getByRole("button", { name: "View handling history" }));
  await waitFor(() => expect(view.fetcher).toHaveBeenCalledTimes(3));
  expect(view.getByText("Previous result: Options retained")).toBeTruthy();
  await waitFor(() => expect(view.getByText("Progress: Compared options")).toBeTruthy());
});
test("legacy non-Subject principals remain audit records with no inferred Subject or new request", async () => {
  const view = mount({ kind: "workspace_agent", agent_key: "old-agent" });
  await waitFor(() => expect(view.fetcher).toHaveBeenCalledTimes(1));
  expect(view.queryByRole("link", { name: "Open Subject and current Worker" })).toBeNull();
  expect(view.queryByRole("button", { name: /^(Assign Subject|Change responsible Subject|Request again.*|Release assignment)$/i })).toBeNull();
});
