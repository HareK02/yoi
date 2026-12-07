declare const Deno: {
  test(name: string, fn: () => void | Promise<void>): void;
};

import {
  fetchWorkingDirectoryFilesystemCapacity,
  parseWorkingDirectoryFilesystemCapacityResponse,
} from "./workdirs.ts";
import { receiveProblem } from "../failure/receive.ts";
import { decodeDomainFailureDetails } from "../failure/domains.ts";
import { failureNotice } from "../failure/model.ts";

function equal(actual: unknown, expected: unknown): void {
  if (JSON.stringify(actual) !== JSON.stringify(expected)) {
    throw new Error(
      `Expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`,
    );
  }
}

function rejects(value: unknown): void {
  try {
    parseWorkingDirectoryFilesystemCapacityResponse(
      value,
      "workspace-a",
      "workdir-a",
    );
  } catch {
    return;
  }
  throw new Error(`Accepted invalid capacity: ${JSON.stringify(value)}`);
}

function capacityResponse() {
  return {
    workspace_id: "workspace-a",
    working_directory_id: "workdir-a",
    capacity: {
      path: "",
      observed_at_epoch_millis: 1780000000123,
      total_bytes: "18446744073709551615",
      free_bytes: "9007199254740993",
      available_bytes: "0",
      inodes: { total: "9007199254740993", free: "0" },
    },
  };
}

const fetchResponse = (response: Response): typeof fetch => () =>
  Promise.resolve(response);

function problem(
  classification: string,
  category: string,
  reason = classification,
  details: Record<string, unknown> = {},
  status = 503,
) {
  return {
    type: "urn:yoi:problem:workdir",
    title: "Workdir observation failed",
    status,
    detail: "The provider could not report filesystem capacity.",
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
        ...details,
      } as Record<string, unknown>,
      explanation: "The provider could not report filesystem capacity.",
      context: {
        operations: [{ operation: "filesystem_capacity", stage: "observe" }],
        causes: [],
        diagnostics: [],
        correlation: "capacity-observation-a",
        supplementary_omitted: false,
      },
    },
  };
}

const problemResponse = (body: unknown, status = 503) =>
  new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/problem+json" },
  });

Deno.test("capacity HTTP caller binds encoded identities and browser credentials without rounding counts", async () => {
  const body = {
    ...capacityResponse(),
    workspace_id: "workspace /?#",
    working_directory_id: "workdir /?#",
  };
  let calls = 0;
  const fetchFn: typeof fetch = (input, init) => {
    calls++;
    equal(
      input,
      "/api/w/workspace%20%2F%3F%23/working-directories/workdir%20%2F%3F%23/filesystem-capacity",
    );
    equal(init, { method: "GET", credentials: "same-origin" });
    return Promise.resolve(Response.json(body));
  };
  const result = await fetchWorkingDirectoryFilesystemCapacity(
    body.workspace_id,
    body.working_directory_id,
    fetchFn,
  );
  equal(calls, 1);
  equal(result, { data: body, error: null });
});

Deno.test("capacity parser preserves canonical u64 boundary strings and null versus zero inode observations", () => {
  const body = capacityResponse();
  equal(
    parseWorkingDirectoryFilesystemCapacityResponse(
      body,
      "workspace-a",
      "workdir-a",
    ),
    body,
  );
  for (const inodes of [null, { total: "0", free: "0" }]) {
    const value = { ...body, capacity: { ...body.capacity, inodes } };
    equal(
      parseWorkingDirectoryFilesystemCapacityResponse(
        value,
        "workspace-a",
        "workdir-a",
      ).capacity.inodes,
      inodes,
    );
  }
  for (const observed_at_epoch_millis of [0, Number.MAX_SAFE_INTEGER]) {
    const value = {
      ...body,
      capacity: { ...body.capacity, observed_at_epoch_millis },
    };
    equal(
      parseWorkingDirectoryFilesystemCapacityResponse(
        value,
        "workspace-a",
        "workdir-a",
      ).capacity.observed_at_epoch_millis,
      observed_at_epoch_millis,
    );
  }
});

Deno.test("capacity parser rejects numeric, noncanonical and overflowing counts in every count field", () => {
  const body = capacityResponse();
  const invalid = [
    0,
    9007199254740992,
    null,
    undefined,
    "",
    "00",
    "01",
    "+1",
    "-1",
    "1.0",
    "1e3",
    " 1",
    "1 ",
    "1\n",
    "١",
    "18446744073709551616",
    "999999999999999999999",
  ];
  for (const value of invalid) {
    for (const key of ["total_bytes", "free_bytes", "available_bytes"]) {
      rejects({ ...body, capacity: { ...body.capacity, [key]: value } });
    }
    for (const key of ["total", "free"]) {
      rejects({
        ...body,
        capacity: {
          ...body.capacity,
          inodes: { ...body.capacity.inodes, [key]: value },
        },
      });
    }
  }
});

Deno.test("capacity parser rejects unsafe timestamps and non-root provider paths", () => {
  const body = capacityResponse();
  for (
    const observed_at_epoch_millis of [
      -1,
      0.5,
      Number.MAX_SAFE_INTEGER + 1,
      NaN,
      Infinity,
      "1",
      null,
      undefined,
    ]
  ) {
    rejects({
      ...body,
      capacity: { ...body.capacity, observed_at_epoch_millis },
    });
  }
  for (
    const path of [
      ".",
      "/",
      "./",
      "nested",
      "../",
      "/host/private",
      null,
      undefined,
    ]
  ) {
    rejects({ ...body, capacity: { ...body.capacity, path } });
  }
});

Deno.test("capacity parser requires exact response, capacity and inode keys with requested identities", () => {
  const body = capacityResponse();
  for (const value of [null, [], "capacity", 0]) rejects(value);
  for (const value of [null, [], "capacity", 0]) {
    rejects({ ...body, capacity: value });
  }
  for (const value of [undefined, [], "unsupported", 0, {}]) {
    rejects({ ...body, capacity: { ...body.capacity, inodes: value } });
  }
  rejects({ ...body, workspace_id: "other-workspace" });
  rejects({ ...body, working_directory_id: "other-workdir" });
  rejects({ ...body, workspace_id: "" });
  rejects({ ...body, working_directory_id: 1 });
  for (
    const [record, wrap] of [
      [body, (value: unknown) => value],
      [body.capacity, (value: unknown) => ({ ...body, capacity: value })],
      [
        body.capacity.inodes,
        (value: unknown) => ({
          ...body,
          capacity: { ...body.capacity, inodes: value },
        }),
      ],
    ] as const
  ) {
    rejects(wrap({ ...record, host_path: "/host/private" }));
    for (const key of Object.keys(record)) {
      const value: Record<string, unknown> = { ...record };
      delete value[key];
      rejects(wrap(value));
    }
  }
});

Deno.test("capacity HTTP workdir failures preserve unsupported, denied, unavailable and transport receipts", async () => {
  for (
    const [classification, category, reason, details, status] of [
      ["unsupported", "invalid_input", "unsupported", {}, 400],
      ["denied", "authorization", "path_out_of_scope", {
        denial_reason: "path_out_of_scope",
      }, 403],
      ["unavailable", "dependency", "provider_unavailable", {
        failure_reason: "provider_unavailable",
      }, 503],
      ["transport", "dependency", "http_transfer", {
        failure_reason: "http_transfer",
      }, 502],
    ] as const
  ) {
    const body = problem(classification, category, reason, details, status);
    const result = await fetchWorkingDirectoryFilesystemCapacity(
      "workspace-a",
      "workdir-a",
      fetchResponse(problemResponse(body, status)),
    );
    equal(result.data, null);
    equal(result.status, status);
    equal(
      result.receipt,
      await receiveProblem(
        problemResponse(body, status),
        decodeDomainFailureDetails,
      ),
    );
    equal(result.error, body.yoi_failure.explanation);
  }
});

Deno.test("capacity HTTP rejects unrelated workdir operations and workdir-management failures", async () => {
  const unrelated = problem("unavailable", "dependency");
  unrelated.yoi_failure.details.operation = "read";
  const management = problem("unavailable", "dependency");
  management.yoi_failure.domain = "workdir_management";
  management.yoi_failure.reason = "working_directory_not_found";
  management.yoi_failure.category = "invalid_input";
  management.yoi_failure.details = {
    operation: "detail",
    reason: "working_directory_not_found",
  };
  for (const body of [unrelated, management]) {
    const result = await fetchWorkingDirectoryFilesystemCapacity(
      "workspace-a",
      "workdir-a",
      fetchResponse(problemResponse(body)),
    );
    equal(result.receipt, { kind: "unsupported" });
    equal(result.error, failureNotice({ kind: "unsupported" }).explanation);
  }
});

Deno.test("capacity HTTP retains authentication status without disclosing unsupported HTML responses", async () => {
  for (const status of [401, 403]) {
    const result = await fetchWorkingDirectoryFilesystemCapacity(
      "workspace-a",
      "workdir-a",
      fetchResponse(new Response("<html>secret login page</html>", { status })),
    );
    equal(result.data, null);
    equal(result.status, status);
    equal(result.receipt, { kind: "http", status });
    equal(result.error, failureNotice({ kind: "http", status }).explanation);
  }
});

Deno.test("capacity HTTP handles malformed, unknown-version and oversized Problem receipts", async () => {
  const unknownVersion = problem("unavailable", "dependency");
  unknownVersion.yoi_failure.version = 2;
  const malformed = problem("unavailable", "dependency");
  malformed.yoi_failure.context.correlation = "";
  for (
    const [response, kind] of [
      [problemResponse(unknownVersion), "unsupported"],
      [problemResponse(malformed), "invalid"],
      [
        new Response("{".repeat(100_000), {
          status: 503,
          headers: { "content-type": "application/problem+json" },
        }),
        "too_large",
      ],
    ] as const
  ) {
    const result = await fetchWorkingDirectoryFilesystemCapacity(
      "workspace-a",
      "workdir-a",
      fetchResponse(response),
    );
    equal(result.data, null);
    equal(result.status, 503);
    equal(result.receipt, { kind });
  }
});

Deno.test("capacity HTTP rejects malformed success and identity mismatch rather than returning observations", async () => {
  const body = capacityResponse();
  for (
    const response of [
      Response.json({ ...body, workspace_id: "other-workspace" }),
      Response.json({ ...body, working_directory_id: "other-workdir" }),
      Response.json({
        ...body,
        capacity: { ...body.capacity, path: "/host/private" },
      }),
      new Response("<html>secret login redirect</html>"),
      new Response(new Uint8Array([255])),
    ]
  ) {
    const result = await fetchWorkingDirectoryFilesystemCapacity(
      "workspace-a",
      "workdir-a",
      fetchResponse(response),
    );
    equal(result.data, null);
    equal(result.receipt, { kind: "invalid" });
    equal(result.error, failureNotice({ kind: "invalid" }).explanation);
  }
  const oversized = await fetchWorkingDirectoryFilesystemCapacity(
    "workspace-a",
    "workdir-a",
    fetchResponse(new Response(" ".repeat(16 * 1024 + 1))),
  );
  equal(oversized.receipt, { kind: "too_large" });
});

Deno.test("capacity HTTP transport rejection and interrupted response retain transport without leaking exceptions", async () => {
  const fetchFn: typeof fetch = () =>
    Promise.reject(new Error("secret provider endpoint"));
  const broken = () =>
    new ReadableStream<Uint8Array>({
      start(controller) {
        controller.error(new Error("secret response endpoint"));
      },
    });
  for (
    const load of [
      fetchFn,
      fetchResponse(new Response(broken())),
      fetchResponse(
        new Response(broken(), {
          status: 502,
          headers: { "content-type": "application/problem+json" },
        }),
      ),
    ]
  ) {
    const result = await fetchWorkingDirectoryFilesystemCapacity(
      "workspace-a",
      "workdir-a",
      load,
    );
    equal(result.data, null);
    equal(result.receipt, { kind: "transport" });
    equal(result.error, failureNotice({ kind: "transport" }).explanation);
  }
});
