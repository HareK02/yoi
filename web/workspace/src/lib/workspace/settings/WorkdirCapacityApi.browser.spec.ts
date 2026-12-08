// @vitest-environment happy-dom
import { cleanup, fireEvent, render, waitFor } from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import WorkdirCapacitySection from "./WorkdirCapacitySection.svelte";
import { readWorkdirCapacity } from "./capacity-client.ts";

// Production selector→adapter→shared HTTP decoder→generated DTO→display; only HTTP responses are fixtures.
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});
const body = {
  workspace_id: "w",
  working_directory_id: "a",
  capacity: {
    path: "",
    observed_at_epoch_millis: 1796529600000,
    total_bytes: "18446744073709551615",
    free_bytes: "9007199254740993",
    available_bytes: "0",
    inodes: { total: "99", free: "0" },
  },
};
const props = {
  workspaceId: "w",
  runtimeId: "r",
  workdirs: [{
    working_directory_id: "a",
    source: { kind: "repository" as const, repository_key: "main" },
    status: "active" as const,
    materializer_kind: "runtime_git_clone" as const,
  }],
  readCapacity: readWorkdirCapacity,
};
function problem(
  classification: string,
  category: string,
  failure_reason?: string,
) {
  const reason = failure_reason ?? classification;
  return new Response(
    JSON.stringify({
      type: "urn:yoi:problem:workdir",
      title: "Workdir observation failed",
      status: 503,
      detail: "Safe public capacity failure.",
      instance: "",
      yoi_failure: {
        version: 1,
        required_extensions: [],
        domain: "workdir",
        reason,
        category,
        details_version: 1,
        details: {
          operation: "filesystem_capacity",
          classification,
          ...(failure_reason ? { failure_reason } : {}),
        },
        explanation: "Safe public capacity failure.",
        context: {
          operations: [{ operation: "filesystem_capacity", stage: "observe" }],
          causes: [],
          diagnostics: [],
          supplementary_omitted: false,
        },
      },
    }),
    { status: 503, headers: { "content-type": "application/problem+json" } },
  );
}

test("real shared caller preserves u64/inodes, root display, credentials and stale refresh failure", async () => {
  const fetcher = vi.fn().mockResolvedValueOnce(Response.json(body))
    .mockResolvedValueOnce(
      problem("unavailable", "dependency", "provider_unavailable"),
    );
  vi.stubGlobal("fetch", fetcher);
  const ui = render(WorkdirCapacitySection, props);
  expect(fetcher).not.toHaveBeenCalled();
  await fireEvent.change(ui.getByRole("combobox"), { target: { value: "a" } });
  await ui.findByText("16 EiB");
  expect(fetcher).toHaveBeenCalledWith(
    "/api/w/w/working-directories/a/filesystem-capacity",
    { method: "GET", credentials: "same-origin" },
  );
  expect(ui.getByText("Logical directory").nextElementSibling?.textContent)
    .toBe(".");
  expect(ui.getByText("0 B")).toBeTruthy();
  expect(ui.getByText("18446744073709551615")).toBeTruthy();
  expect(ui.getByText("Free inodes").nextElementSibling?.textContent).toContain(
    "No free inodes",
  );
  await fireEvent.click(ui.getByRole("button", { name: "Refresh capacity" }));
  await ui.findByRole("alert");
  expect(ui.getByRole("status").textContent).toContain("not a current reading");
  expect(ui.getByText("16 EiB")).toBeTruthy();
  expect(ui.getByRole("alert").textContent).toContain(
    "Safe public capacity failure.",
  );
  expect(fetcher).toHaveBeenCalledTimes(2);
});

for (
  const [classification, category, reason, label] of [
    ["unsupported", "invalid_input", undefined, "not supported"],
    ["denied", "authorization", undefined, "Permission denied"],
    [
      "unavailable",
      "dependency",
      "provider_unavailable",
      "provider disconnected",
    ],
    ["io", "internal", undefined, "could not be observed"],
  ] as const
) {
  test(`shared typed ${classification}/${reason ?? "no reason"} selects safe availability state`, async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => problem(classification, category, reason)),
    );
    const ui = render(WorkdirCapacitySection, props);
    await fireEvent.change(ui.getByRole("combobox"), {
      target: { value: "a" },
    });
    await ui.findByRole("alert");
    expect(ui.getByRole("status").textContent).toContain(label);
    expect(ui.queryByText("0 B")).toBeNull();
  });
}

test("mismatched identity, malformed response and MAX_SAFE timestamp cannot crash or present wrong-target data", async () => {
  const fetcher = vi.fn().mockResolvedValueOnce(
    Response.json({ ...body, working_directory_id: "other" }),
  ).mockResolvedValueOnce(
    Response.json({
      ...body,
      capacity: {
        ...body.capacity,
        observed_at_epoch_millis: Number.MAX_SAFE_INTEGER,
        inodes: null,
      },
    }),
  );
  vi.stubGlobal("fetch", fetcher);
  const ui = render(WorkdirCapacitySection, props);
  await fireEvent.change(ui.getByRole("combobox"), { target: { value: "a" } });
  await ui.findByRole("alert");
  expect(ui.queryByText("16 EiB")).toBeNull();
  await fireEvent.click(ui.getByRole("button", { name: "Refresh capacity" }));
  await ui.findByText("16 EiB");
  expect(ui.getByText(/outside calendar range/).textContent).toContain(
    "9007199254740991",
  );
  await waitFor(() => expect(ui.queryByRole("alert")).toBeNull());
});
