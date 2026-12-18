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
import type { RuntimeEnrollment } from "#lib/workspace/api/runtime-enrollments.ts";
import PendingRuntimeEnrollments from "./PendingRuntimeEnrollments.svelte";

// Exercise the reactive component and production HTTP/parser/fingerprint path;
// only Server responses are synthetic, not owner authorization or real Runtime E2E.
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
