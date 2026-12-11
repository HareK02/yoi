// @vitest-environment happy-dom
import { cleanup, fireEvent, render, waitFor } from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import { fixtureDetail } from "#lib/workspace/home/dashboard.test-fixtures.ts";
import TicketRelatedWorkers from "./TicketRelatedWorkers.svelte";

afterEach(() => { cleanup(); vi.restoreAllMocks(); vi.unstubAllGlobals(); });
function ticket(): import("#lib/generated/ticket-api.ts").TicketDetail {
  const detail: import("#lib/generated/ticket-api.ts").TicketDetail = fixtureDetail();
  detail.related_workers.items.push({ ...detail.related_workers.items[0], record_id: "retained-2", worker_id: "hidden-worker-2", worker_resource_key: null, provenance: { kind: "legacy_assignment", assignment_id: "hidden-assignment", role: "worker" } });
  return detail;
}

test("involvement has a concise heading and canonical Worker links without management controls or a permanent disclaimer", async () => {
  const fetcher = vi.fn(); vi.stubGlobal("fetch", fetcher);
  const view = render(TicketRelatedWorkers, { workspaceId: "team", ticket: ticket() });
  await fireEvent.click(view.getByText("Involved Workers"));
  expect(view.getByRole("link", { name: "W-7" }).getAttribute("href")).toBe("/w/team/workers/W-7");
  expect(view.getByText("Retained Worker identity — management link unavailable")).toBeTruthy();
  expect(view.getByText(/Legacy assignment record/)).toBeTruthy();
  expect(view.queryByText(/Involvement records only/)).toBeNull();
  expect(view.queryByText(/Manage each Worker on its own page/)).toBeNull();
  expect(view.queryByRole("link", { name: /^Manage / })).toBeNull();
  for (const raw of ["internal-runtime", "internal-worker", "hidden-worker-2", "hidden-assignment", "record-1"]) expect(view.container.textContent).not.toContain(raw);
  expect(view.queryByRole("button")).toBeNull();
  expect(fetcher).not.toHaveBeenCalled();
});

test("paging uses only the Ticket relation query and retains records on failure for retry", async () => {
  const detail = ticket(); detail.related_workers.next_cursor = "next-record";
  let attempts = 0;
  const fetcher = vi.fn(async (input, init) => {
    expect(String(input)).toBe("/api/w/team/tickets/T-101/related-workers/query");
    expect(init.method).toBe("POST");
    expect(JSON.parse(init.body)).toEqual({ cursor: "next-record", limit: 20 });
    if (attempts++ === 0) return new Response(null, { status: 503 });
    return Response.json({ ...detail.related_workers, next_cursor: null, items: [{ ...detail.related_workers.items[0], record_id: "third-record", worker_resource_key: "W-8" }] });
  });
  vi.stubGlobal("fetch", fetcher);
  const view = render(TicketRelatedWorkers, { workspaceId: "team", ticket: detail });
  await fireEvent.click(view.getByText("Involved Workers"));
  await fireEvent.click(view.getByRole("button", { name: "More related Worker records" }));
  await waitFor(() => expect(view.getByRole("alert")).toBeTruthy());
  expect(view.getByRole("link", { name: "W-7" })).toBeTruthy();
  await fireEvent.click(view.getByRole("button", { name: "Retry more records" }));
  await waitFor(() => expect(view.getByRole("link", { name: "W-8" })).toBeTruthy());
  expect(view.queryByRole("alert")).toBeNull();
  expect(view.queryByRole("button")).toBeNull();
  expect(fetcher).toHaveBeenCalledTimes(2);
});

test("empty involvement is not a fake availability or assignment state", async () => {
  const fetcher = vi.fn(); vi.stubGlobal("fetch", fetcher);
  const view = render(TicketRelatedWorkers, { workspaceId: "team", ticket: fixtureDetail("T-2") });
  await fireEvent.click(view.getByText("Involved Workers"));
  expect(view.getByText("No related Worker records.")).toBeTruthy();
  expect(view.queryByRole("link")).toBeNull();
  expect(fetcher).not.toHaveBeenCalled();
});

test("paging response from the previous Ticket cannot replace the new route's records", async () => {
  const detail = ticket(); detail.related_workers.next_cursor = "old-cursor";
  let resolve!: (response: Response) => void;
  const pending = new Promise<Response>((done) => { resolve = done; });
  vi.stubGlobal("fetch", vi.fn(() => pending));
  const view = render(TicketRelatedWorkers, { workspaceId: "team", ticket: detail });
  await fireEvent.click(view.getByText("Involved Workers"));
  await fireEvent.click(view.getByRole("button", { name: "More related Worker records" }));
  await view.rerender({ workspaceId: "other", ticket: fixtureDetail("T-2") });
  resolve(Response.json({ ...detail.related_workers, items: [{ ...detail.related_workers.items[0], record_id: "late-record", worker_resource_key: "W-99" }], next_cursor: null }));
  await waitFor(() => expect(view.getByText("No related Worker records.")).toBeTruthy());
  expect(view.queryByRole("link")).toBeNull();
  expect(view.queryByRole("alert")).toBeNull();
});

test("foreign Ticket relation page is rejected without hiding retained records", async () => {
  const detail = ticket(); detail.related_workers.next_cursor = "cursor";
  vi.stubGlobal("fetch", vi.fn(async () => Response.json({ ...detail.related_workers, ticket_id: "foreign-ticket", items: [], next_cursor: null })));
  const view = render(TicketRelatedWorkers, { workspaceId: "team", ticket: detail });
  await fireEvent.click(view.getByText("Involved Workers"));
  await fireEvent.click(view.getByRole("button", { name: "More related Worker records" }));
  await waitFor(() => expect(view.getByRole("alert").textContent).toContain("does not match this Ticket"));
  expect(view.getByRole("link", { name: "W-7" })).toBeTruthy();
});
