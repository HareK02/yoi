// @vitest-environment happy-dom
import { cleanup, fireEvent, render, waitFor } from "@testing-library/svelte";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import RepositoryUnregister from "./RepositoryUnregister.svelte";

const item = {
  repository_key: "unused",
  kind: "git",
  provider: "git",
  source: { kind: "local_path", uri: "/srv/fixture" },
  source_fingerprint: "fixture",
  observed_status: "unverified",
  record_authority: "fixture",
};
const detail = {
  workspace_id: "workspace-a",
  registration_id: "registration-old",
  item,
  source: "fixture",
};
const props = () => ({
  workspaceId: "workspace-a",
  canManage: true,
  selectedKey: "unused",
  locked: false,
  onUnregistered: vi.fn(async () => {}),
  onClose: vi.fn(),
});
const receipt = (
  request: { expected_registration_id: string; operation_key: string },
  outcome = "unregistered",
  blockers: string[] = [],
) => ({
  workspace_id: "workspace-a",
  repository_key: "unused",
  registration_id: request.expected_registration_id,
  operation_key: request.operation_key,
  outcome,
  blockers,
});

beforeEach(() => {
  sessionStorage.clear();
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

test("unknown result survives remount and retries exactly the saved registration/key even after same-key replacement", async () => {
  const posted: string[] = [];
  const fetcher = vi.fn(async (_path: string, init?: RequestInit) => {
    if (!init?.method) return Response.json(detail);
    posted.push(String(init.body));
    if (posted.length === 1) throw new Error("disconnected after commit");
    return Response.json(receipt(JSON.parse(String(init.body))));
  });
  vi.stubGlobal("fetch", fetcher);
  const first = render(RepositoryUnregister, props());
  await fireEvent.click(
    await first.findByRole("button", {
      name: "Unregister Repository",
    }),
  );
  await first.findByRole("button", { name: "Retry same request" });
  expect(posted).toHaveLength(1);
  expect(sessionStorage.length).toBe(1);
  cleanup();
  const nextProps = { ...props(), selectedKey: null };
  const second = render(RepositoryUnregister, nextProps);
  const retry = await second.findByRole("button", {
    name: "Retry same request",
  });
  expect(
    second.queryByRole("button", {
      name: "Unregister Repository",
    }),
  ).toBeNull();
  await fireEvent.click(retry);
  await waitFor(() =>
    expect(nextProps.onUnregistered).toHaveBeenCalledWith("unused")
  );
  expect(posted).toHaveLength(2);
  expect(posted[1]).toBe(posted[0]);
  expect(JSON.parse(posted[1]).expected_registration_id).toBe(
    "registration-old",
  );
  expect(sessionStorage.length).toBe(0);
});

for (const outcome of ["blocked", "conflict"] as const) {
  test(`${outcome} preserves registration, gives recovery, and needs explicit refresh before another confirmation`, async () => {
    const p = props();
    vi.stubGlobal(
      "fetch",
      vi.fn(async (_path, init) =>
        !init?.method ? Response.json(detail) : Response.json(
          receipt(
            JSON.parse(String(init.body)),
            outcome,
            outcome === "blocked" ? ["workdir", "ticket_target"] : [],
          ),
        )
      ),
    );
    const ui = render(RepositoryUnregister, p);
    await fireEvent.click(
      await ui.findByRole("button", {
        name: "Unregister Repository",
      }),
    );
    await ui.findByRole("button", { name: "Refresh registration" });
    expect(p.onUnregistered).not.toHaveBeenCalled();
    expect(ui.queryByRole("button", { name: "Retry same request" })).toBeNull();
    expect(
      ui.queryByRole("button", { name: "Unregister Repository" }),
    ).toBeNull();
    expect(sessionStorage.length).toBe(0);
    if (outcome === "blocked") {
      expect(ui.getByText(/Workdirs reference/).textContent).toContain(
        "no Workdir is deleted here",
      );
    }
    await fireEvent.click(
      ui.getByRole("button", { name: "Refresh registration" }),
    );
    await ui.findByRole("button", {
      name: "Unregister Repository",
    });
  });
}

test("denied is not unknown/success and permission projection hides mutation, without hiding explanation", async () => {
  const p = props();
  const fetcher = vi.fn(async (_path: string, init?: RequestInit) =>
    !init?.method
      ? Response.json(detail)
      : Response.json({ error: "forbidden", message: "Permission denied" }, {
        status: 403,
      })
  );
  vi.stubGlobal("fetch", fetcher);
  const ui = render(RepositoryUnregister, p);
  await fireEvent.click(
    await ui.findByRole("button", {
      name: "Unregister Repository",
    }),
  );
  await ui.findByText(/Permission denied\. Nothing is shown/);
  expect(p.onUnregistered).not.toHaveBeenCalled();
  expect(ui.queryByRole("button", { name: "Retry same request" })).toBeNull();
  await ui.rerender({ ...p, canManage: false });
  expect(
    ui.queryByRole("button", { name: "Unregister Repository" }),
  ).toBeNull();
});

test("mismatched success is unknown and no auto replay or replacement key is created", async () => {
  const p = props();
  const fetcher = vi.fn(async (_path: string, init?: RequestInit) =>
    !init?.method ? Response.json(detail) : Response.json({
      ...receipt(JSON.parse(String(init.body))),
      registration_id: "registration-new",
    })
  );
  vi.stubGlobal("fetch", fetcher);
  const ui = render(RepositoryUnregister, p);
  await fireEvent.click(
    await ui.findByRole("button", {
      name: "Unregister Repository",
    }),
  );
  await ui.findByRole("button", { name: "Retry same request" });
  expect(p.onUnregistered).not.toHaveBeenCalled();
  expect(fetcher).toHaveBeenCalledTimes(2);
  expect(sessionStorage.length).toBe(1);
});

for (const status of [403, 400]) {
  test(`prior unknown followed by HTTP ${status} retains exact intent across another revisit; access recovery never creates a new key`, async () => {
    const posted: string[] = [];
    const p = props();
    vi.stubGlobal(
      "fetch",
      vi.fn(async (_path: string, init?: RequestInit) => {
        if (!init?.method) return Response.json(detail);
        posted.push(String(init.body));
        if (posted.length === 1) throw new Error("first outcome unknown");
        if (posted.length === 2) {
          return Response.json(
            { error: "rejected", message: "Retry rejected" },
            { status },
          );
        }
        return Response.json(receipt(JSON.parse(String(init.body))));
      }),
    );
    const first = render(RepositoryUnregister, p);
    await fireEvent.click(
      await first.findByRole("button", {
        name: "Unregister Repository",
      }),
    );
    await fireEvent.click(
      await first.findByRole("button", { name: "Retry same request" }),
    );
    await first.findByText(
      status === 403
        ? /Permission denied for this retry/
        : /This retry was rejected, but the earlier request/,
    );
    expect(sessionStorage.length).toBe(1);
    expect(posted[1]).toBe(posted[0]);
    expect(first.queryByRole("button", { name: "Refresh registration" }))
      .toBeNull();
    expect(first.queryByRole("button", { name: "Cancel" })).toBeNull();
    expect(
      first.queryByRole("button", {
        name: "Unregister Repository",
      }),
    ).toBeNull();
    cleanup();
    const reopened = render(RepositoryUnregister, { ...p, selectedKey: null });
    await fireEvent.click(
      await reopened.findByRole("button", { name: "Retry same request" }),
    );
    await waitFor(() =>
      expect(p.onUnregistered).toHaveBeenCalledWith("unused")
    );
    expect(posted[2]).toBe(posted[0]);
    expect(sessionStorage.length).toBe(0);
  });
}
