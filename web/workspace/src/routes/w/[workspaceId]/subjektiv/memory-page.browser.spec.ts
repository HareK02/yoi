// @vitest-environment happy-dom

import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import type { WorkspaceResponse } from "#lib/generated/legacy-server-api.ts";
import { subjectDeleteStorageKey } from "#lib/workspace/memory/subject-delete.ts";

// SubjectPage inherits this validated projection from the Workspace layout.
// No deletion grant is implied by these behavior/Memory read fixtures.
function memoryWorkspace(workspaceId = "workspace-1"): WorkspaceResponse {
  const extension = { status: "ready", note: "fixture", diagnostics: [] };
  return {
    workspace_id: workspaceId,
    display_name: "Memory fixture",
    record_authority: "fixture",
    schema_version: 1,
    auth: {
      Passkey: {
        public_urls: ["http://127.0.0.1"],
        cookie_name: "fixture",
      },
    },
    permissions: {
      manage_repositories: false,
      manage_secrets: false,
      manage_runtimes: false,
      delete_workspace: false,
      delete_subjects: false,
    },
    extension_points: {
      store: "fixture",
      event_stream: extension,
      host_worker_bridge: extension,
      companion_console: extension,
    },
  };
}

const { gotoMock } = vi.hoisted(() => ({
  gotoMock: vi.fn(async () => {}),
}));

vi.mock("$app/navigation", () => ({ goto: gotoMock }));

import SubjectIndexPage from "./PageContent.svelte";
import SubjectPage from "./[subjectId]/PageContent.svelte";
import MemoryDetailPage from "./[subjectId]/memories/[memoryId]/PageContent.svelte";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.clearAllMocks();
});

const result = <T>(data: T | null, error: string | null = null) => ({
  data,
  error,
});

function subject() {
  return {
    id: "subject-1",
    role: "Release coordinator",
    behavior_md: "Prefer explicit evidence.",
    state: "active" as const,
    memory_fingerprint: "fingerprint-9",
    created_at: "2026-01-01T00:00:00Z",
    updated_at: "2026-01-02T03:04:05Z",
  };
}

function subjectIndexData(items = [subject()]) {
  return {
    workspace: { permissions: { delete_subjects: false } },
    workspaceId: "workspace-1",
    cursor: null,
    subjects: result({
      limit: 100,
      items,
      has_more: false,
    }),
  };
}

test("renders the subject index as the Memory product entry", () => {
  render(SubjectIndexPage, {
    data: {
      workspace: { permissions: { delete_subjects: false } },
      workspaceId: "workspace-1",
      cursor: "subject-current",
      subjects: result({
        limit: 100,
        items: [subject()],
        next_cursor: "subject-next",
        has_more: true,
      }),
    },
  } as never);

  expect(screen.getByRole("heading", { name: "Subjects", level: 1 })).not
    .toBeNull();
  expect(screen.getByRole("button", { name: "New Subject" })).not.toBeNull();
  expect(screen.getByRole("link", { name: /Release coordinator/ })).not
    .toBeNull();
  expect(screen.getByText("subject-1")).not.toBeNull();
  expect(screen.getByText("No current body")).not.toBeNull();
  expect(screen.queryByText("Memory fingerprint", { exact: true })).toBeNull();
  expect(screen.getByText("1 shown · more available")).not.toBeNull();
  expect(screen.getByRole("link", { name: "First page" }).getAttribute("href"))
    .toBe("/w/workspace-1/subjektiv");
  expect(screen.getByRole("link", { name: /Next page/ }).getAttribute("href"))
    .toContain("cursor=subject-next");
  expect(screen.queryByText("Staging")).toBeNull();
});

test("creates one Subject with the exact role and navigates to its generated detail", async () => {
  let resolveRequest!: (response: Response) => void;
  const response = new Promise<Response>((resolve) => {
    resolveRequest = resolve;
  });
  const fetchMock = vi.fn(() => response);
  vi.stubGlobal("fetch", fetchMock);
  render(SubjectIndexPage, { data: subjectIndexData() } as never);

  const trigger = screen.getByRole("button", { name: "New Subject" });
  await fireEvent.click(trigger);
  const roleInput = screen.getByRole("textbox", {
    name: "Role",
  }) as HTMLInputElement;
  await waitFor(() => expect(document.activeElement).toBe(roleInput));
  await fireEvent.input(roleInput, { target: { value: "  Review lead  " } });
  const behaviorInput = screen.getByRole("textbox", {
    name: /Behavior/,
  }) as HTMLTextAreaElement;
  await fireEvent.input(behaviorInput, {
    target: { value: "Challenge unsupported assumptions." },
  });

  const submit = screen.getByRole("button", { name: "Create Subject" });
  await fireEvent.click(submit);
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));
  expect(
    screen.getByRole("button", { name: "Creating…" }).hasAttribute("disabled"),
  )
    .toBe(true);
  await fireEvent.click(screen.getByRole("button", { name: "Creating…" }));
  expect(fetchMock).toHaveBeenCalledTimes(1);

  resolveRequest(Response.json({
    id: "generated-subject-1",
    role: "  Review lead  ",
    behavior_md: "Challenge unsupported assumptions.",

    state: "active",
    memory_fingerprint: "fingerprint-0",
    created_at: "2026-01-03T00:00:00Z",
    updated_at: "2026-01-03T00:00:00Z",
  }, { status: 201 }));
  await waitFor(() => {
    expect(gotoMock).toHaveBeenCalledWith(
      "/w/workspace-1/subjektiv/generated-subject-1",
    );
  });

  const [path, init] = fetchMock.mock.calls[0] as unknown as [
    string,
    RequestInit,
  ];
  expect(path).toBe("/api/w/workspace-1/subjektiv/subjects");
  expect(init.method).toBe("POST");
  const request = JSON.parse(init.body as string);
  expect(request).toEqual({
    operation_id: expect.any(String),
    role: "  Review lead  ",
    behavior_md: "Challenge unsupported assumptions.",
  });
  expect(request.operation_id).not.toBe("");
});

test("keeps creation available for an empty list and restores focus on cancel", async () => {
  vi.stubGlobal("fetch", vi.fn());
  render(SubjectIndexPage, { data: subjectIndexData([]) } as never);

  expect(screen.getByText("No Memory subjects.")).not.toBeNull();
  const trigger = screen.getByRole("button", { name: "New Subject" });
  await fireEvent.click(trigger);
  const input = screen.getByRole("textbox", {
    name: "Role",
  }) as HTMLInputElement;
  await fireEvent.input(input, { target: { value: "Draft role" } });
  await fireEvent.keyDown(input, { key: "Escape" });
  await waitFor(() => expect(document.activeElement).toBe(trigger));
  expect(screen.queryByRole("textbox", { name: "Role" })).toBeNull();
});

test("preserves invalid and rejected Subject drafts with accessible field errors", async () => {
  const fetchMock = vi.fn(() =>
    Promise.resolve(Response.json(
      {
        error: "Forbidden",
        message: "workspace permission denied",
        diagnostics: [],
      },
      { status: 403 },
    ))
  );
  vi.stubGlobal("fetch", fetchMock);
  render(SubjectIndexPage, { data: subjectIndexData() } as never);

  await fireEvent.click(screen.getByRole("button", { name: "New Subject" }));
  const input = screen.getByRole("textbox", {
    name: "Role",
  }) as HTMLInputElement;
  await fireEvent.input(input, { target: { value: "   " } });
  await fireEvent.click(screen.getByRole("button", { name: "Create Subject" }));
  expect(screen.getByRole("alert").textContent).toContain("must not be empty");
  expect(input.getAttribute("aria-invalid")).toBe("true");
  expect(input.value).toBe("   ");
  expect(fetchMock).not.toHaveBeenCalled();

  await fireEvent.input(input, { target: { value: "Release reviewer" } });
  const behaviorInput = screen.getByRole("textbox", {
    name: /Behavior/,
  }) as HTMLTextAreaElement;
  await fireEvent.input(behaviorInput, { target: { value: "   " } });
  await fireEvent.click(screen.getByRole("button", { name: "Create Subject" }));
  expect(screen.getByRole("alert").textContent).toContain(
    "empty or contain non-whitespace",
  );
  expect(behaviorInput.getAttribute("aria-invalid")).toBe("true");
  expect(fetchMock).not.toHaveBeenCalled();

  await fireEvent.input(behaviorInput, {
    target: { value: "Challenge unsupported assumptions." },
  });
  await fireEvent.click(screen.getByRole("button", { name: "Create Subject" }));
  await waitFor(() => {
    expect(screen.getByRole("alert").textContent).toContain(
      "do not have permission",
    );
  });
  expect(input.value).toBe("Release reviewer");
  expect(input.getAttribute("aria-invalid")).toBeNull();
  expect(fetchMock).toHaveBeenCalledTimes(1);
});

test("warns about an unknown create outcome without replaying the POST", async () => {
  const fetchMock = vi.fn(() =>
    Promise.reject(new TypeError("connection reset"))
  );
  vi.stubGlobal("fetch", fetchMock);
  render(SubjectIndexPage, { data: subjectIndexData() } as never);

  await fireEvent.click(screen.getByRole("button", { name: "New Subject" }));
  const input = screen.getByRole("textbox", {
    name: "Role",
  }) as HTMLInputElement;
  await fireEvent.input(input, { target: { value: "Incident coordinator" } });
  await fireEvent.click(screen.getByRole("button", { name: "Create Subject" }));
  await waitFor(() => {
    expect(screen.getByRole("alert").textContent).toContain(
      "may have been created",
    );
  });
  expect(screen.getByRole("link", { name: /Check the first Subjects page/ }))
    .not.toBeNull();
  expect(input.value).toBe("Incident coordinator");
  expect(fetchMock).toHaveBeenCalledTimes(1);
  expect(gotoMock).not.toHaveBeenCalled();
});

test("renders a ready resident surface and committed Memory lifecycle states", async () => {
  render(SubjectPage, {
    data: {
      workspaceId: "workspace-1",
      workspace: memoryWorkspace(),
      subjectId: "subject-1",
      cursor: "memory-current",
      subject: result({
        ...subject(),
        current_worker: { display_name: "Release Worker" },
      }),
      surface: result({
        subject_id: "subject-1",
        availability: "ready" as const,
        snapshot: {
          snapshot_id: "snapshot-1",
          body_md:
            "# Resident context\n\nUse the **current** committed record.",
          memory_refs: [{ memory_id: "memory-1", change_id: "change-current" }],
          built_from_memory_fingerprint: "fingerprint-9",
          created_at: "2026-01-02T03:04:05Z",
        },
      }),
      memories: result({
        items: [
          {
            id: "memory-1",
            change_id: "change-current",
            kind: "decision" as const,
            state: "active" as const,
            claim: "Current decision",
            excerpt: "Current excerpt",
            updated_at: "2026-01-02T03:04:05Z",
          },
          {
            id: "memory-2",
            change_id: "change-earlier",
            kind: "lesson" as const,
            state: "resolved" as const,
            claim: "Resolved lesson",
            excerpt: "Resolved excerpt",
            updated_at: "2026-01-02T03:04:05Z",
          },
          {
            id: "memory-3",
            change_id: "change-original",
            kind: "constraint" as const,
            state: "retracted" as const,
            claim: "Retracted constraint",
            excerpt: "Retracted excerpt",
            updated_at: "2026-01-02T03:04:05Z",
          },
        ],
        next_cursor: "memory-next",
        has_more: true,
      }),
    },
  } as never);

  await waitFor(() => {
    expect(screen.getByRole("heading", { name: "Resident context", level: 1 }))
      .not.toBeNull();
  });
  expect(
    screen.getByRole("article", { name: "User-managed Subject behavior" })
      .textContent,
  )
    .toContain("Prefer explicit evidence.");
  expect(screen.getByRole("article", { name: "Resident context" })).not
    .toBeNull();
  // Legacy connection fields cannot authorize or infer the current singleton body.
  expect(screen.queryByText("Connected", { exact: true })).toBeNull();
  expect(screen.queryByText("Release Worker", { exact: true })).toBeNull();
  expect(
    screen.getByText(
      "Confirming account identity before loading body controls…",
    ),
  ).toBeTruthy();
  expect(screen.getByText("3 on this page", { exact: true })).not.toBeNull();
  expect(screen.getByText("Memory fingerprint", { exact: true })).not
    .toBeNull();
  expect(screen.getByText(/not a Memory count/)).not.toBeNull();
  expect(screen.getAllByText("Active", { exact: true }).length).toBeGreaterThan(
    0,
  );
  expect(screen.getByText("Resolved", { exact: true })).not.toBeNull();
  expect(screen.getByText("Retracted", { exact: true })).not.toBeNull();
  expect(screen.getByRole("navigation", { name: "Current Memory pages" }))
    .not.toBeNull();
  expect(screen.getByRole("link", { name: /Next page/ }).getAttribute("href"))
    .toContain("cursor=memory-next");
});

test("edits and clears user-managed behavior with CAS while distinguishing save from Worker application", async () => {
  const fetchMock = vi.fn(async (_path: string, init?: RequestInit) => {
    const request = JSON.parse(String(init?.body));
    return Response.json({
      ...subject(),
      behavior_md: request.behavior_md,
    });
  });
  vi.stubGlobal("fetch", fetchMock);
  render(SubjectPage, {
    data: {
      workspaceId: "workspace-1",
      workspace: memoryWorkspace(),
      subjectId: "subject-1",
      subject: result(subject()),
      surface: result({
        subject_id: "subject-1",
        availability: "ungenerated" as const,
      }),
      memories: result({ items: [], has_more: false }),
    },
  } as never);

  await fireEvent.click(screen.getByRole("button", { name: "Edit" }));
  const textarea = screen.getByRole("textbox", { name: "Subject behavior" });
  await fireEvent.input(textarea, {
    target: { value: "Ask before irreversible actions." },
  });
  await fireEvent.click(screen.getByRole("button", { name: "Save behavior" }));
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));
  const [path, init] = fetchMock.mock.calls[0] as unknown as [
    string,
    RequestInit,
  ];
  expect(path).toBe("/api/w/workspace-1/subjektiv/subjects/subject-1/behavior");
  expect(init.method).toBe("PATCH");
  expect(init.body).toBe(
    '{"expected_behavior_md":"Prefer explicit evidence.","behavior_md":"Ask before irreversible actions."}',
  );
  await waitFor(() => {
    expect(
      screen.getByText(/Behavior storage confirmed/).textContent,
    )
      .toContain("does not confirm application");
  });
  expect(
    screen.getByRole("article", { name: "User-managed Subject behavior" })
      .textContent,
  )
    .toContain("Ask before irreversible actions.");

  await fireEvent.click(screen.getByRole("button", { name: "Edit" }));
  await fireEvent.click(screen.getByRole("button", { name: "Clear" }));
  await fireEvent.click(screen.getByRole("button", { name: "Save behavior" }));
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2));
  const secondBody =
    (fetchMock.mock.calls[1] as unknown as [string, RequestInit])[1].body;
  expect(secondBody).toBe(
    '{"expected_behavior_md":"Ask before irreversible actions.","behavior_md":""}',
  );
  await waitFor(() =>
    expect(screen.getByText("No behavior is set.")).not.toBeNull()
  );
});

test.each([false, true])(
  "Subject deletion visibility follows the inherited explicit grant: %s",
  (allowed) => {
    const data = subjectPageData();
    data.workspace.permissions.delete_subjects = allowed;
    render(SubjectPage, { data } as never);
    expect(
      screen.queryByRole("heading", { name: "Delete Subject" }) !==
        null,
    ).toBe(allowed);
    // Behavior editability is not deletion authority.
    expect(screen.getByRole("button", { name: "Edit" })).not
      .toBeNull();
  },
);

function subjectPageData(record = subject(), workspaceId = "workspace-1") {
  return {
    workspaceId,
    workspace: memoryWorkspace(workspaceId),
    subjectId: record.id,
    subject: result(record),
    surface: result({
      subject_id: record.id,
      availability: "ungenerated" as const,
    }),
    memories: result({ items: [], has_more: false }),
  };
}

test("Worker lookup stays on the authorized pending Subject fence; unknown and re-entry replay only its request", async () => {
  const data = subjectPageData();
  data.workspace.permissions.delete_subjects = true;
  const key = subjectDeleteStorageKey(data.workspaceId, data.subjectId);
  const lookup = {
    stage: "target_lookup",
    cause: "invalid_response",
    correlation: "019b0012-9cab-7fff-9d33-9a33bd103abb",
  };
  const requests: [string, RequestInit][] = [];
  const fetchMock = vi.fn(async (path: string, init: RequestInit) => {
    requests.push([path, init]);
    const { operation_id } = JSON.parse(String(init.body));
    const fence = {
      subject_id: data.subjectId,
      operation_id,
      completed: false,
    };
    switch (requests.length) {
      case 1:
        return Response.json({ ...fence, removal_lookup: lookup });
      case 2:
        return Response.json({
          ...fence,
          removal_lookup: { ...lookup, message: "private body" },
        });
      default:
        return Response.json({ ...fence, completed: true });
    }
  });
  vi.stubGlobal("fetch", fetchMock);
  const retry = () =>
    screen.getByRole("button", { name: "Retry same deletion request" });
  try {
    const view = render(SubjectPage, { data } as never);
    await fireEvent.click(
      screen.getByRole("button", { name: "Delete Subject…" }),
    );
    await fireEvent.click(screen.getByRole("checkbox"));
    await fireEvent.click(
      screen.getByRole("button", { name: "Permanently delete Subject" }),
    );
    await screen.findByText("Deletion started; completion unconfirmed.");
    const status = screen.getByRole("status").textContent;
    for (const value of Object.values(lookup)) expect(status).toContain(value);
    expect(screen.queryByRole("alert")).toBeNull();
    expect(requests).toHaveLength(1);
    const [path, init] = requests[0];
    expect(path).toBe("/api/w/workspace-1/subjektiv/subjects/subject-1");
    expect(init.method).toBe("DELETE");
    const { operation_id } = JSON.parse(String(init.body));
    expect(JSON.parse(sessionStorage.getItem(key)!)).toEqual({
      subjectId: data.subjectId,
      operationId: operation_id,
    });

    await view.rerender({ data: subjectPageData() } as never);
    expect(screen.queryByText(lookup.correlation)).toBeNull();
    expect(screen.queryByRole("heading", { name: "Delete Subject" }))
      .toBeNull();
    const other = subjectPageData({ ...subject(), id: "subject-2" });
    other.workspace.permissions.delete_subjects = true;
    await view.rerender({ data: other } as never);
    expect(screen.queryByText(lookup.correlation)).toBeNull();
    expect(screen.queryByText(operation_id)).toBeNull();
    await view.rerender({ data: { ...data, subject: result(null) } } as never);
    await screen.findByText("Deletion outcome unknown.");
    expect(screen.queryByText(lookup.correlation)).toBeNull();
    expect(requests).toHaveLength(1);

    await fireEvent.click(retry());
    await screen.findByRole("alert");
    expect(screen.getByText("Deletion outcome unknown.")).not.toBeNull();
    expect(screen.queryByText(lookup.correlation)).toBeNull();
    expect(document.body.textContent).not.toContain("private body");
    await fireEvent.click(retry());
    await screen.findByText("Subject deletion completed.");
    expect(requests).toEqual([requests[0], requests[0], requests[0]]);
    expect(sessionStorage.getItem(key)).toBeNull();
  } finally {
    sessionStorage.removeItem(key);
  }
});

test("same-identity refresh updates Subject projection without rebasing an active behavior draft", async () => {
  const fetchMock = vi.fn(async (_path: string, _init?: RequestInit) =>
    Response.json({ message: "save rejected" }, { status: 409 })
  );
  vi.stubGlobal("fetch", fetchMock);
  const view = render(SubjectPage, { data: subjectPageData() } as never);
  await fireEvent.click(screen.getByRole("button", { name: "Edit" }));
  const textarea = screen.getByRole("textbox", { name: "Subject behavior" });
  await fireEvent.input(textarea, {
    target: { value: "Unsaved behavior draft" },
  });

  const refreshed = {
    ...subject(),
    role: "Refreshed role",
    behavior_md: "Changed on server.",
  };
  await view.rerender({ data: subjectPageData(refreshed) } as never);
  expect(screen.getByRole("heading", { name: "Refreshed role", level: 1 })).not
    .toBeNull();
  expect(screen.getByRole("textbox", { name: "Subject behavior" }))
    .toHaveProperty("value", "Unsaved behavior draft");
  await fireEvent.click(screen.getByRole("button", { name: "Save behavior" }));
  await waitFor(() => expect(screen.getByRole("alert")).not.toBeNull());
  expect(JSON.parse(String(fetchMock.mock.calls[0]?.[1]?.body))).toEqual({
    expected_behavior_md: "Prefer explicit evidence.",
    behavior_md: "Unsaved behavior draft",
  });

  await view.rerender(
    {
      data: subjectPageData({ ...refreshed, behavior_md: "Changed again." }),
    } as never,
  );
  expect(screen.getByRole("alert")).not.toBeNull();
  expect(textarea).toHaveProperty("value", "Unsaved behavior draft");
  await fireEvent.click(screen.getByRole("button", { name: "Save behavior" }));
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2));
  expect(
    JSON.parse(String(fetchMock.mock.calls[1]?.[1]?.body)).expected_behavior_md,
  ).toBe("Prefer explicit evidence.");
  await waitFor(() =>
    expect(screen.getByRole("button", { name: "Cancel" })).toHaveProperty(
      "disabled",
      false,
    )
  );
  await fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
  expect(
    screen.getByRole("article", { name: "User-managed Subject behavior" })
      .textContent,
  ).toContain("Changed again.");
  await fireEvent.click(screen.getByRole("button", { name: "Edit" }));
  expect(screen.getByRole("textbox", { name: "Subject behavior" }))
    .toHaveProperty("value", "Changed again.");
});

test("same-identity refresh keeps an in-flight behavior save fenced and accepts its result", async () => {
  let resolveRequest!: (response: Response) => void;
  const fetchMock = vi.fn(() =>
    new Promise<Response>((resolve) => {
      resolveRequest = resolve;
    })
  );
  vi.stubGlobal("fetch", fetchMock);
  const view = render(SubjectPage, { data: subjectPageData() } as never);
  await fireEvent.click(screen.getByRole("button", { name: "Edit" }));
  await fireEvent.input(
    screen.getByRole("textbox", { name: "Subject behavior" }),
    {
      target: { value: "Saved draft" },
    },
  );
  await fireEvent.click(screen.getByRole("button", { name: "Save behavior" }));
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));
  await view.rerender(
    {
      data: subjectPageData({ ...subject(), behavior_md: "Refreshed text" }),
    } as never,
  );
  expect(screen.getByRole("button", { name: "Saving…" })).toHaveProperty(
    "disabled",
    true,
  );
  expect(screen.getByRole("textbox", { name: "Subject behavior" }))
    .toHaveProperty("value", "Saved draft");
  resolveRequest(Response.json({ ...subject(), behavior_md: "Saved draft" }));
  await waitFor(() =>
    expect(screen.getByText(/storage confirmed/)).not.toBeNull()
  );
  expect(
    screen.getByRole("article", { name: "User-managed Subject behavior" })
      .textContent,
  ).toContain("Saved draft");
});

test.each([
  ["subject-2", "workspace-1"],
  ["subject-1", "workspace-2"],
])(
  "resets reused Subject editor for %s in %s and saves only its own behavior",
  async (id, workspaceId) => {
    const nextSubject = { ...subject(), id, behavior_md: "Only B behavior." };
    const fetchMock = vi.fn(async (_path: string, init?: RequestInit) => {
      const request = JSON.parse(String(init?.body));
      return Response.json({
        ...nextSubject,
        behavior_md: request.behavior_md,
      });
    });
    vi.stubGlobal("fetch", fetchMock);
    const view = render(SubjectPage, { data: subjectPageData() } as never);
    await fireEvent.click(screen.getByRole("button", { name: "Edit" }));
    await fireEvent.input(
      screen.getByRole("textbox", { name: "Subject behavior" }),
      {
        target: { value: "Unsaved A draft" },
      },
    );

    await view.rerender(
      { data: subjectPageData(nextSubject, workspaceId) } as never,
    );
    expect(screen.queryByRole("textbox", { name: "Subject behavior" }))
      .toBeNull();
    expect(
      screen.getByRole("article", { name: "User-managed Subject behavior" })
        .textContent,
    )
      .toContain("Only B behavior.");
    await fireEvent.click(screen.getByRole("button", { name: "Edit" }));
    expect(
      (screen.getByRole("textbox", {
        name: "Subject behavior",
      }) as HTMLTextAreaElement).value,
    )
      .toBe("Only B behavior.");
    await fireEvent.click(
      screen.getByRole("button", { name: "Save behavior" }),
    );
    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));
    const [path, init] = fetchMock.mock.calls[0] as unknown as [
      string,
      RequestInit,
    ];
    expect(path).toBe(
      `/api/w/${workspaceId}/subjektiv/subjects/${id}/behavior`,
    );
    expect(JSON.parse(String(init.body))).toEqual({
      expected_behavior_md: "Only B behavior.",
      behavior_md: "Only B behavior.",
    });
    await waitFor(() =>
      expect(screen.getByText(/storage confirmed/)).not.toBeNull()
    );
  },
);

test.each(["success", "failure"])(
  "fences late %s from a previous Subject without clearing the new save state",
  async (outcome) => {
    const pending: Array<(response: Response) => void> = [];
    const fetchMock = vi.fn(() =>
      new Promise<Response>((resolve) => pending.push(resolve))
    );
    vi.stubGlobal("fetch", fetchMock);
    const view = render(SubjectPage, { data: subjectPageData() } as never);
    await fireEvent.click(screen.getByRole("button", { name: "Edit" }));
    await fireEvent.click(
      screen.getByRole("button", { name: "Save behavior" }),
    );
    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));

    const nextSubject = {
      ...subject(),
      id: "subject-2",
      behavior_md: "Only B behavior.",
    };
    await view.rerender({ data: subjectPageData(nextSubject) } as never);
    await fireEvent.click(screen.getByRole("button", { name: "Edit" }));
    await fireEvent.input(
      screen.getByRole("textbox", { name: "Subject behavior" }),
      {
        target: { value: "Updated B behavior." },
      },
    );
    await fireEvent.click(
      screen.getByRole("button", { name: "Save behavior" }),
    );
    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2));
    pending[0](
      outcome === "success"
        ? Response.json({
          ...subject(),
          behavior_md: "Prefer explicit evidence.",
        })
        : Response.json({
          error: "Forbidden",
          message: "A denied",
          diagnostics: [],
        }, { status: 403 }),
    );
    // Drain the previous response through its success/catch/finally branches.
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(
      screen.getByRole("button", { name: "Saving…" }).hasAttribute("disabled"),
    ).toBe(true);
    expect(
      (screen.getByRole("textbox", {
        name: "Subject behavior",
      }) as HTMLTextAreaElement).value,
    )
      .toBe("Updated B behavior.");
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.queryByText(/storage confirmed/)).toBeNull();
    pending[1](
      Response.json({
        ...nextSubject,
        behavior_md: "Updated B behavior.",
      }),
    );
    await waitFor(() =>
      expect(screen.getByText(/storage confirmed/)).not.toBeNull()
    );
    expect(
      screen.getByRole("article", { name: "User-managed Subject behavior" })
        .textContent,
    )
      .toContain("Updated B behavior.");
  },
);

test("a refreshed loader snapshot fences old saves even after returning to the same Subject", async () => {
  let resolveRequest!: (response: Response) => void;
  vi.stubGlobal(
    "fetch",
    vi.fn(() =>
      new Promise<Response>((resolve) => {
        resolveRequest = resolve;
      })
    ),
  );
  const view = render(SubjectPage, { data: subjectPageData() } as never);
  await fireEvent.click(screen.getByRole("button", { name: "Edit" }));
  await fireEvent.click(screen.getByRole("button", { name: "Save behavior" }));
  await view.rerender(
    { data: subjectPageData({ ...subject(), id: "subject-2" }) } as never,
  );
  const fresh = {
    ...subject(),
    behavior_md: "Fresh A loader",
  };
  await view.rerender({ data: subjectPageData(fresh) } as never);
  resolveRequest(
    Response.json({
      ...subject(),
      behavior_md: "Prefer explicit evidence.",
    }),
  );
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(
    screen.getByRole("article", { name: "User-managed Subject behavior" })
      .textContent,
  )
    .toContain("Fresh A loader");
  expect(screen.queryByText(/storage confirmed/)).toBeNull();

  await view.rerender(
    {
      data: {
        ...subjectPageData(),
        subject: result(null, "Subject unavailable"),
      },
    } as never,
  );
  expect(screen.queryByRole("button", { name: "Edit" })).toBeNull();
  expect(
    screen.queryByRole("article", { name: "User-managed Subject behavior" }),
  ).toBeNull();
});

test.each([409, 503])(
  "behavior save rejection %s preserves the draft and observed CAS text",
  async (status) => {
    const fetchMock = vi.fn(async () =>
      Response.json({ message: "save rejected" }, { status })
    );
    vi.stubGlobal("fetch", fetchMock);
    render(SubjectPage, { data: subjectPageData() } as never);
    await fireEvent.click(screen.getByRole("button", { name: "Edit" }));
    const textarea = screen.getByRole("textbox", { name: "Subject behavior" });
    await fireEvent.input(textarea, {
      target: { value: "  Unsaved\nbehavior.\n" },
    });
    await fireEvent.click(
      screen.getByRole("button", { name: "Save behavior" }),
    );
    await waitFor(() => expect(screen.getByRole("alert")).not.toBeNull());
    expect(textarea).toHaveProperty("value", "  Unsaved\nbehavior.\n");
    expect(screen.queryByText(/storage confirmed/)).toBeNull();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(fetchMock.mock.calls[0]).toEqual([
      "/api/w/workspace-1/subjektiv/subjects/subject-1/behavior",
      {
        method: "PATCH",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          expected_behavior_md: "Prefer explicit evidence.",
          behavior_md: "  Unsaved\nbehavior.\n",
        }),
      },
    ]);
  },
);

test("candidate-only Subjects show no committed Memories, not an inferred candidate count", () => {
  // The store regression candidate_decisions_reject_conflicts_and_roll_back_partial_writes
  // stages a candidate without committing a Memory. Its public read projection is
  // the same empty committed list as a new Subject; candidates are not a page input.
  render(SubjectPage, {
    data: {
      workspaceId: "workspace-1",
      workspace: memoryWorkspace(),
      subjectId: "subject-1",
      cursor: null,
      subject: result({ ...subject(), memory_fingerprint: "fingerprint-0" }),
      surface: result({ subject_id: "subject-1", availability: "ungenerated" }),
      memories: result({ limit: 100, items: [], has_more: false }),
    },
  } as never);

  expect(screen.getByText("None", { exact: true })).not.toBeNull();
  expect(screen.getByText("No committed Memories yet.")).not.toBeNull();
  expect(
    screen.getByText(
      "Confirming account identity before loading body controls…",
      { exact: true },
    ),
  ).not.toBeNull();
  expect(screen.getAllByText("Not generated", { exact: true })).toHaveLength(2);
  expect(screen.queryByRole("article", { name: "Resident context" }))
    .toBeNull();
  expect(
    screen.queryByText(
      /candidate count|all Memories lost|automatically updating/i,
    ),
  ).toBeNull();
});

test.each(["ready", "ungenerated", "stale", "failed"] as const)(
  "user behavior and diagnostic disclosures stay independent of %s generated Memory",
  async (availability) => {
    const record = { ...subject(), memory_fingerprint: "fingerprint-0" };
    const view = render(SubjectPage, {
      data: {
        ...subjectPageData(record),
        surface: result({
          subject_id: record.id,
          availability,
          ...(availability === "ready"
            ? {
              snapshot: {
                snapshot_id: "empty-snapshot",
                body_md: "",
                memory_refs: [],
                built_from_memory_fingerprint: "fingerprint-0",
                created_at: "2026-01-02T03:04:05Z",
              },
            }
            : {}),
        }),
      },
    } as never);
    expect(
      screen.getByRole("article", { name: "User-managed Subject behavior" })
        .textContent,
    )
      .toContain(record.behavior_md);
    expect(screen.getByText("Generated Memory context", { exact: true })).not
      .toBeNull();
    expect(screen.getByText("No committed Memories yet.")).not.toBeNull();
    expect(
      screen.getByText(
        "Confirming account identity before loading body controls…",
        { exact: true },
      ),
    ).not.toBeNull();
    const technical = view.container.querySelector(
      "details.subject-technical-details",
    ) as HTMLDetailsElement;
    expect(technical.open).toBe(false);
    expect(technical.textContent).toContain("Memory fingerprint");
    if (availability === "ready") {
      expect(screen.getByText("Resident context is current but empty.")).not
        .toBeNull();
      expect(screen.getByText(/no generated Memory context to show/)).not
        .toBeNull();
      expect(
        view.container.querySelector("details.surface-details")?.textContent,
      )
        .toContain("Generated from Memory fingerprint");
    }
    await fireEvent.click(screen.getByRole("button", { name: "Edit" }));
    await fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(
      screen.getByRole("article", { name: "User-managed Subject behavior" })
        .textContent,
    )
      .toContain(record.behavior_md);
    expect(technical.open).toBe(false);
  },
);

test("distinguishes ready-empty, stale, failed, unavailable, and request error surfaces", async () => {
  const base = {
    workspaceId: "workspace-1",
    workspace: memoryWorkspace(),
    subjectId: "subject-1",
    subject: result(subject()),
    memories: result({ items: [], has_more: false }),
  };
  const view = render(SubjectPage, {
    data: {
      ...base,
      surface: result({
        subject_id: "subject-1",
        availability: "ready" as const,
        snapshot: {
          snapshot_id: "snapshot-empty",
          body_md: "",
          memory_refs: [],
          built_from_memory_fingerprint: "fingerprint-9",
          created_at: "2026-01-02T03:04:05Z",
        },
      }),
    },
  } as never);
  expect(screen.getByText("Resident context is current but empty.")).not
    .toBeNull();
  expect(screen.getByText(/current empty surface exists/)).not.toBeNull();
  expect(screen.getByText("No committed Memories yet.")).not.toBeNull();

  await view.rerender(
    {
      data: {
        ...base,
        surface: result({
          subject_id: "subject-1",
          availability: "ungenerated" as const,
        }),
      },
    } as never,
  );
  expect(screen.getByText("Resident context has not been generated.")).not
    .toBeNull();
  expect(screen.getAllByText("Not generated", { exact: true })).toHaveLength(2);

  await view.rerender(
    {
      data: {
        ...base,
        surface: result({
          subject_id: "subject-1",
          availability: "stale" as const,
        }),
      },
    } as never,
  );
  expect(screen.getByText("Resident context needs to be refreshed.")).not
    .toBeNull();

  await view.rerender(
    {
      data: {
        ...base,
        surface: result({
          subject_id: "subject-1",
          availability: "failed" as const,
        }),
      },
    } as never,
  );
  expect(screen.getByRole("alert").textContent).toContain("generation failed");

  await view.rerender({ data: { ...base, surface: result(null) } } as never);
  expect(screen.getByText("Resident context status is unavailable.")).not
    .toBeNull();

  await view.rerender(
    {
      data: { ...base, surface: result(null, "Memory API request failed") },
    } as never,
  );
  expect(screen.getByRole("alert").textContent).toContain(
    "Resident context status unavailable",
  );
});

test("renders committed Memory detail, provenance, derivation, and immutable changes", async () => {
  render(MemoryDetailPage, {
    data: {
      workspaceId: "workspace-1",
      workspace: memoryWorkspace(),
      subjectId: "subject-1",
      memoryId: "memory-1",
      changeCursor: "a/current",
      subject: result(subject()),
      memory: result({
        memory_id: "memory-1",
        change_id: "z/earlier & context",
        current_change_id: "a/current",
        kind: "decision" as const,
        state: "resolved" as const,
        claim: "Keep provenance typed",
        body_md: "# Committed detail\n\nRead-only body.",
        why_useful: "Prevents origin loss.",
        change_reason: "Resolved after implementation.",
        created_at: "2026-01-01T00:00:00Z",
        updated_at: "2026-01-02T03:04:05Z",
        body_offset: 0,
        body_byte_offset: 0,
        body_truncated: true,
        body_next_offset: 2,
        body_next_byte_offset: 0,
        source_candidate_ids: ["candidate-1"],
        source_candidates: [{
          candidate_id: "candidate-1",
          evidence: [{
            id: "evidence-1",
            kind: "message",
            summary: "Explicit decision.",
          }],
          evidence_total: 1,
          evidence_truncated: false,
          source_refs: [{
            session_id: "session-1",
            segment_id: "segment-1",
            evidence_id: "evidence-1",
            label: "Decision discussion",
          }],
          source_refs_total: 1,
          source_refs_truncated: false,
        }],
        derived_from: [{
          memory_id: "memory-parent",
          change_id: "parent/source & context",
        }],
        evidence_has_more: true,
        evidence_next_cursor: "evidence/next",
      }),
      changes: result({
        memory_id: "memory-1",
        current_change_id: "a/current",
        items: [{
          change_id: "a/current",
          kind: "decision" as const,
          state: "active" as const,
          claim: "Current claim",
          change_reason: "Clarified",
          updated_at: "2026-01-03T00:00:00Z",
        }, {
          change_id: "z/earlier & context",
          kind: "decision" as const,
          state: "resolved" as const,
          claim: "Earlier claim",
          change_reason: "Resolved",
          updated_at: "2026-01-02T00:00:00Z",
        }],
        next_cursor: "change-next",
        has_more: true,
      }),
    },
  } as never);

  await waitFor(() => {
    expect(screen.getByRole("heading", { name: "Committed detail", level: 1 }))
      .not.toBeNull();
  });
  expect(screen.getByText("candidate-1")).not.toBeNull();
  expect(screen.getByText("Decision discussion")).not.toBeNull();
  expect(screen.getByText("memory-parent")).not.toBeNull();
  expect(screen.getByRole("heading", { name: "Change history" })).not
    .toBeNull();
  expect(screen.getByText("Historical change")).not.toBeNull();
  expect(screen.getByRole("navigation", { name: "Change history pages" }))
    .not.toBeNull();
  const historicalLink = screen.getByRole("link", {
    name: /Memory change z\/earlier/,
  });
  expect(historicalLink.getAttribute("aria-current")).toBe("page");
  expect(historicalLink.getAttribute("href")).toBe(
    "/w/workspace-1/subjektiv/subject-1/memories/memory-1?change_id=z%2Fearlier%20%26%20context",
  );
  const currentLink = screen.getByRole("link", {
    name: /Memory change a\/current/,
  });
  expect(currentLink.getAttribute("aria-current")).toBeNull();
  expect(currentLink.textContent).toContain("Current");
  expect(
    screen.getByRole("link", { name: /memory-parent/ }).getAttribute("href"),
  ).toBe(
    "/w/workspace-1/subjektiv/subject-1/memories/memory-parent?change_id=parent%2Fsource%20%26%20context",
  );
  const bodyHref = screen.getByRole("link", { name: "View next body segment" })
    .getAttribute("href");
  const bodyQuery = new URL(bodyHref!, "https://example.com").searchParams;
  expect(bodyQuery.get("change_id")).toBe("z/earlier & context");
  expect(bodyQuery.get("offset")).toBe("2");
  expect(bodyQuery.get("byte_offset")).toBe("0");
  const evidenceHref = screen.getByRole("link", {
    name: "View next evidence page",
  }).getAttribute("href");
  const evidenceQuery =
    new URL(evidenceHref!, "https://example.com").searchParams;
  expect(evidenceQuery.get("change_id")).toBe("z/earlier & context");
  expect(evidenceQuery.get("evidence_cursor")).toBe("evidence/next");
  const nextHref = screen.getByRole("link", { name: /Next page/ }).getAttribute(
    "href",
  );
  const nextQuery = new URL(nextHref!, "https://example.com").searchParams;
  expect(nextQuery.get("change_cursor")).toBe("change-next");
  expect(nextQuery.get("change_id")).toBe("z/earlier & context");
});
