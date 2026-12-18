// @vitest-environment happy-dom
import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import { setImmediate } from "node:timers";
import { fromStore, writable } from "svelte/store";
import type { RuntimeEnrollment } from "#lib/workspace/api/runtime-enrollments.ts";
import PendingRuntimeEnrollments from "./PendingRuntimeEnrollments.svelte";
import { enrollmentReceipts } from "./runtime-enrollment-receipts.svelte.ts";

// Exercise the reactive component and production HTTP/parser/fingerprint path
// with synthetic owner gates and Server responses, not real Runtime E2E.
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});
function pending(workspaceId = "workspace-a"): RuntimeEnrollment {
  return {
    enrollment_id: "enrollment-one",
    intent: {
      requested_at: "2026-12-02T00:00:00Z",
      workspace_id: workspaceId,
      workspace_key_id: "workspace-key",
      public_bundle: {
        identity_id: "runtime-one",
        public_key: `yoi-ed25519-pub:v1:${"A".repeat(43)}`,
      },
      endpoint: "https://runtime.example.test",
      display_name: "Build Runtime",
    },
    state: "pending",
    binding_id: null,
    binding_current: false,
    connection_test: null,
  };
}
function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (cause: Error) => void;
  const promise = new Promise<T>((yes, no) => {
    resolve = yes;
    reject = no;
  });
  return { promise, resolve, reject };
}
function button(name: string) {
  return screen.getByRole("button", { name }) as HTMLButtonElement;
}
function approved(): RuntimeEnrollment {
  return {
    ...pending(),
    state: "approved",
    binding_id: "binding-one",
    binding_current: true,
  };
}

function visitOwner() {
  const access = writable(true);
  const owner = fromStore(access);
  const leave = () => access.set(false);
  return {
    leave,
    props: {
      workspaceId: "workspace-a",
      receipts: enrollmentReceipts(),
      hasAccess: () => owner.current,
      ownsReceipts: () => owner.current,
      onAccessDenied: vi.fn(leave),
      onDecision: vi.fn(),
    },
  };
}

test("owner access lost before the disabled state renders prevents the POST", async () => {
  const fetcher = vi.fn<typeof fetch>().mockImplementation(async () =>
    Response.json({ items: [pending()] })
  );
  vi.stubGlobal("fetch", fetcher);
  const { props, leave } = visitOwner();
  render(PendingRuntimeEnrollments, props);
  await screen.findByText("Build Runtime");
  const approve = button("Approve");
  await act(() => {
    leave();
    approve.click();
  });
  expect(fetcher).toHaveBeenCalledTimes(1);
  expect(screen.queryByText("Build Runtime")).toBeNull();
  expect(props.onDecision).not.toHaveBeenCalled();
});

for (const terminalState of ["approved", "rejected", "expired"] as const) {
  test(`same-visit remount cannot resubmit; delayed ${terminalState} removes the displayed row`, async () => {
    const decision = deferred<Response>();
    const fetcher = vi.fn<typeof fetch>().mockImplementation(async (_input, init) =>
      init?.method === "POST"
        ? decision.promise
        : Response.json({ items: [pending()] })
    );
    vi.stubGlobal("fetch", fetcher);
    const { props } = visitOwner();
    const first = render(PendingRuntimeEnrollments, props);
    await screen.findByText("Build Runtime");
    const approve = button("Approve");
    const reject = button("Reject");
    await act(() => {
      (terminalState === "rejected" ? reject : approve).click();
      // Two handlers in one turn, before the disabled state renders.
      (terminalState === "rejected" ? approve : reject).click();
    });
    expect(fetcher).toHaveBeenCalledTimes(2);
    first.unmount();
    render(PendingRuntimeEnrollments, props);
    await screen.findByText("Build Runtime");
    expect(button("Saving decision…").disabled).toBe(true);
    expect(button("Reject").disabled).toBe(true);
    await fireEvent.click(button("Reject"));
    expect(fetcher).toHaveBeenCalledTimes(3);

    await act(async () => {
      decision.resolve(Response.json(terminalState === "approved" ? approved() : {
        ...pending(),
        state: terminalState,
      }));
    });
    await screen.findByText({
      approved: "Enrollment approved. Binding registered; connection not tested.",
      rejected: "Enrollment rejected. No binding was created.",
      expired: "This enrollment has already expired. This request did not change it.",
    }[terminalState]);
    expect(screen.queryByText("Build Runtime")).toBeNull();
    expect(screen.queryByRole("button", { name: "Approve" })).toBeNull();
    expect(props.receipts.last?.approval).toEqual(terminalState === "approved" ? {
      runtimeId: "runtime-one",
      binding: "binding-one",
      settledAt: expect.any(Number),
    } : null);
    // The detached child records the result but does not run its UI callbacks or reload.
    expect(props.onDecision).not.toHaveBeenCalled();
    expect(fetcher).toHaveBeenCalledTimes(3);
  });
}

for (const outcome of ["lost-pending", "lost-removed", "conflict"] as const) {
  test(`same-visit ${outcome} survives a list started before the response`, async () => {
    const decision = deferred<Response>();
    const earlyList = deferred<Response>();
    const laterList = deferred<Response>();
    let reads = 0;
    let writes = 0;
    const list = () => Response.json({ items: [pending()] });
    const fetcher = vi.fn<typeof fetch>().mockImplementation(async (_input, init) => {
      if (init?.method === "POST") {
        writes += 1;
        return decision.promise;
      }
      switch (++reads) {
        case 1: return list();
        case 2: return earlyList.promise;
        case 3: return laterList.promise;
        default: throw new Error("Unexpected enrollment refresh");
      }
    });
    vi.stubGlobal("fetch", fetcher);
    const { props } = visitOwner();
    const first = render(PendingRuntimeEnrollments, props);
    await screen.findByText("Build Runtime");
    await fireEvent.click(button("Approve"));
    expect(writes).toBe(1);
    first.unmount();
    render(PendingRuntimeEnrollments, props);
    await waitFor(() => expect(reads).toBe(2));
    if (outcome === "lost-pending") {
      await act(async () => { earlyList.resolve(list()); });
      await screen.findByText("Build Runtime");
      expect(button("Saving decision…").disabled).toBe(true);
    }

    await act(async () => {
      if (outcome === "conflict") {
        decision.resolve(Response.json({
          error: "stale_binding",
          message: "Do not display this legacy body.",
          diagnostics: [],
        }, { status: 409 }));
      } else decision.reject(new TypeError("response lost"));
    });
    const alert = await screen.findByRole("alert");
    const issue = outcome === "conflict"
      ? "Enrollment decision rejected: the Runtime binding has changed."
      : "Enrollment decision outcome is unknown.";
    expect(alert.textContent).toContain(issue);
    expect(alert.textContent).not.toContain("legacy body");

    if (outcome !== "lost-pending") {
      await act(async () => { earlyList.resolve(list()); });
      await screen.findByText("Build Runtime");
    }
    expect(button("Approve").disabled).toBe(true);
    expect(button("Reject").disabled).toBe(true);
    expect(screen.getByRole("alert").textContent).toContain(issue);
    await fireEvent.click(button("Approve"));
    expect(writes).toBe(1);
    expect(reads).toBe(2);

    await fireEvent.click(button("Refresh enrollments"));
    expect(reads).toBe(3);
    expect(button("Approve").disabled).toBe(true);
    await act(async () => {
      laterList.resolve(outcome === "lost-removed" ? Response.json({ items: [] }) : list());
    });
    if (outcome === "lost-removed") {
      await screen.findByText(/current Runtime binding does not prove the earlier decision/);
      expect(screen.queryByRole("button", { name: "Approve" })).toBeNull();
    } else {
      await waitFor(() => expect(button("Approve").disabled).toBe(false));
      if (outcome === "lost-pending") {
        expect(screen.getByText("Pending list refreshed. Review the enrollment before deciding again."))
          .toBeTruthy();
      }
    }
    expect(screen.queryByRole("alert")).toBeNull();
    expect(props.onDecision).not.toHaveBeenCalled();
    expect(props.receipts.last).toBeNull();
    expect(writes).toBe(1);
  });
}

for (const sameVisit of [true, false]) {
  test(`late access denial ${sameVisit ? "withdraws the same visit" : "does not affect a new visit"}`, async () => {
    const decision = deferred<Response>();
    const fetcher = vi.fn<typeof fetch>().mockImplementation(async (_input, init) =>
      init?.method === "POST"
        ? decision.promise
        : Response.json({ items: [pending()] })
    );
    vi.stubGlobal("fetch", fetcher);
    const old = visitOwner();
    const first = render(PendingRuntimeEnrollments, old.props);
    await screen.findByText("Build Runtime");
    await fireEvent.click(button("Approve"));
    expect(fetcher).toHaveBeenCalledTimes(2);
    first.unmount();
    if (!sameVisit) old.leave();
    const current = sameVisit ? old : visitOwner();
    render(PendingRuntimeEnrollments, current.props);
    await screen.findByText("Build Runtime");

    await act(async () => {
      decision.resolve(Response.json({ message: "Do not display this denial body." }, { status: 403 }));
      await new Promise<void>((resolve) => setImmediate(resolve));
    });
    if (sameVisit) {
      expect(current.props.onAccessDenied).toHaveBeenCalledTimes(1);
      expect(screen.queryByText("Build Runtime")).toBeNull();
      expect(screen.queryByRole("button", { name: "Approve" })).toBeNull();
    } else {
      expect(old.props.onAccessDenied).not.toHaveBeenCalled();
      expect(current.props.onAccessDenied).not.toHaveBeenCalled();
      expect(button("Approve").disabled).toBe(false);
    }
    expect(screen.queryByRole("alert")).toBeNull();
    expect(current.props.receipts.last).toBeNull();
    expect(current.props.onDecision).not.toHaveBeenCalled();
    expect(fetcher).toHaveBeenCalledTimes(3);
  });
}

for (const oldOutcome of ["approved", "lost-response"] as const) {
  test(`old ${oldOutcome} completion after Workspace A→B→A cannot unlock a newer decision`, async () => {
    const first = deferred<Response>();
    const second = deferred<Response>();
    let decisions = 0;
    let showNext = false;
    const fetcher = vi.fn<typeof fetch>().mockImplementation(
      async (input, init) => {
        if (init?.method === "POST") {
          return ++decisions === 1 ? first.promise : second.promise;
        }
        const workspace = String(input).includes("/workspace-b/")
          ? "workspace-b"
          : "workspace-a";
        return Response.json({
          items: showNext
            ? [pending(workspace), {
              ...pending(workspace),
              enrollment_id: "enrollment-next",
              intent: {
                ...pending(workspace).intent,
                display_name: "Next Runtime",
              },
            }]
            : [pending(workspace)],
        });
      },
    );
    vi.stubGlobal("fetch", fetcher);
    const onDecision = vi.fn();
    const owner = {
      hasAccess: () => true,
      onAccessDenied: vi.fn(),
      onDecision,
    };
    const view = render(PendingRuntimeEnrollments, {
      workspaceId: "workspace-a",
      ...owner,
    });
    await screen.findByText("Build Runtime");
    await fireEvent.click(button("Approve"));
    await waitFor(() => expect(decisions).toBe(1));
    await view.rerender({ workspaceId: "workspace-b", ...owner });
    await waitFor(() => expect(button("Approve").disabled).toBe(false));
    await view.rerender({ workspaceId: "workspace-a", ...owner });
    await waitFor(() => expect(button("Approve").disabled).toBe(false));
    await fireEvent.click(button("Approve"));
    await waitFor(() => expect(decisions).toBe(2));
    await act(async () => {
      if (oldOutcome === "approved") first.resolve(Response.json(approved()));
      else first.reject(new TypeError("lost old response"));
      // Drain the delivered response's stream/promise work through an event-loop
      // turn before checking a deliberately ignored completion (no timed sleep).
      await new Promise<void>((resolve) => setImmediate(resolve));
    });
    expect(button("Saving decision…").disabled).toBe(true);
    expect(button("Reject").disabled).toBe(true);
    expect(button("Refresh enrollments").disabled).toBe(true);
    expect(onDecision).not.toHaveBeenCalled();
    expect(screen.queryByRole("alert")).toBeNull();
    // Successful completion refreshes the list (advancing its generation), but
    // must still release its own busy state and never infer a successful ping.
    showNext = true;
    await act(async () => {
      second.resolve(Response.json(approved()));
    });
    await screen.findByText("Next Runtime");
    expect(screen.queryByText("Build Runtime")).toBeNull();
    await waitFor(() => expect(button("Approve").disabled).toBe(false));
    expect(onDecision).toHaveBeenCalledTimes(1);
    expect(
      screen.getByText(
        "Enrollment approved. Binding registered; connection not tested.",
      ),
    ).toBeTruthy();
    expect(decisions).toBe(2);
  });
}

test("lost decision response preserves exact intent and blocks mutation until a fresh list", async () => {
  let posts = 0;
  const fetcher = vi.fn<typeof fetch>().mockImplementation(
    async (_input, init) => {
      if (init?.method !== "POST") return Response.json({ items: [pending()] });
      if (++posts === 1) throw new TypeError("response lost");
      expect(JSON.parse(String(init.body))).toEqual({ decision: "reject" });
      return Response.json({ ...pending(), state: "rejected" });
    },
  );
  vi.stubGlobal("fetch", fetcher);
  const onDecision = vi.fn();
  render(PendingRuntimeEnrollments, {
    workspaceId: "workspace-a",
    hasAccess: () => true,
    onAccessDenied: vi.fn(),
    onDecision,
  });
  await screen.findByText("Build Runtime");
  expect(screen.getByText(pending().intent.endpoint)).toBeTruthy();
  expect(screen.getByText(pending().intent.public_bundle.public_key))
    .toBeTruthy();
  await fireEvent.click(button("Approve"));
  expect((await screen.findByRole("alert")).textContent).toContain(
    "does not prove the decision was not saved",
  );
  expect(button("Approve").disabled).toBe(true);
  expect(button("Reject").disabled).toBe(true);
  expect(screen.getByText("Pending · Not connected")).toBeTruthy();
  expect(onDecision).not.toHaveBeenCalled();
  await fireEvent.click(button("Refresh enrollments"));
  await waitFor(() => expect(button("Reject").disabled).toBe(false));
  await fireEvent.click(button("Reject"));
  await screen.findByText("Enrollment rejected. No binding was created.");
  expect(onDecision).toHaveBeenCalledTimes(1);
  expect(posts).toBe(2);
  const mutation = fetcher.mock.calls.find(([, init]) =>
    init?.method === "POST"
  );
  expect(mutation?.[0]).toBe(
    "/api/w/workspace-a/runtime-enrollments/enrollment-one/decision",
  );
});

test("late list from a previous Workspace cannot expose controls after a forbidden list", async () => {
  const oldList = deferred<Response>();
  const fetcher = vi.fn<typeof fetch>().mockImplementation(async (input) =>
    String(input).includes("/workspace-a/")
      ? oldList.promise
      : Response.json({ message: "Forbidden" }, { status: 403 })
  );
  vi.stubGlobal("fetch", fetcher);
  const onDecision = vi.fn();
  const onAccessDenied = vi.fn();
  const owner = { hasAccess: () => true, onAccessDenied, onDecision };
  const view = render(PendingRuntimeEnrollments, {
    workspaceId: "workspace-a",
    ...owner,
  });
  await waitFor(() => expect(fetcher).toHaveBeenCalledTimes(1));
  await view.rerender({ workspaceId: "workspace-b", ...owner });
  await waitFor(() => expect(onAccessDenied).toHaveBeenCalledTimes(1));
  await act(async () => {
    oldList.resolve(Response.json({ items: [pending()] }));
  });
  expect(screen.queryByText("Build Runtime")).toBeNull();
  expect(screen.queryByRole("button", { name: "Approve" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Reject" })).toBeNull();
  expect(onDecision).not.toHaveBeenCalled();
});
