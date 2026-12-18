/// <reference lib="dom" />
import { assertEquals } from "jsr:@std/assert@1.0.19";
import { chromium } from "npm:playwright@1.59.1";
import { identityFixture } from "../../src/lib/workspace/settings/identity.test-fixtures.ts";
import {
  startOwnedProcesses,
  stopOwnedProcesses,
} from "../../../../tools/web-ux/src/processes.ts";
import { sha256File } from "../../../../tools/web-ux/src/artifacts.ts";

Deno.test("Runtime Settings separates a saved change from a lost response and current observations", async () => {
  const before = Deno.args.includes("--before");
  const lateVisitOnly = Deno.args.includes("--late-visit-only");
  // Compare with the #11 reviewed build, not the pre-T-1032 build used by --before.
  const reviewBase = Deno.args.includes("--review-11-base");
  const root = new URL("../../../../", import.meta.url).pathname;
  const output = `${root}target/web-ux/runtime-registration/${
    before ? "before" : reviewBase ? "review-11-base" : "after"
  }`;
  await Deno.mkdir(output, { recursive: true });
  const listener = Deno.listen({ hostname: "127.0.0.1", port: 0 });
  const port = (listener.addr as Deno.NetAddr).port;
  listener.close();
  const origin = `http://127.0.0.1:${port}`;
  const processes = await startOwnedProcesses(
    [{
      id: "runtime-registration-fixture",
      command: Deno.execPath(),
      cwd: root,
      args: [
        "run",
        "-A",
        "tools/web-ux/browser-tests/workspace_home_fixture_server.ts",
        String(port),
        `${root}web/workspace/build`,
      ],
      readyUrl: `${origin}/health`,
    }],
    `${output}/scenario.json`,
    output,
    [],
  );
  let browser: Awaited<ReturnType<typeof chromium.launch>> | undefined;
  const captures: unknown[] = [];
  try {
    browser = await chromium.launch({
      headless: true,
      executablePath: Deno.args.find((arg) => arg.startsWith("--chromium="))
        ?.slice(11),
    });
    for (
      const [scenario, width, theme] of [
        ["registration-late-local", 1440, "light"],
        ["registration-late-digest", 768, "light"],
        ["registration-late-digest-approval", 390, "dark"],
        ["registration-late-conflict", 768, "dark"],
        ["registration-late-lost", 390, "dark"],
        ["registration-late-denied", 768, "light"],
        ["registration-late-new-auth-denied", 390, "dark"],
        ["enrollment-late-denied", 768, "dark"],
        ["registration-saved", 1440, "light"],
        ["registration-receipt-current", 1440, "light"],
        ["registration-receipt-successor", 390, "dark"],
        ["registration-receipt-list-fault", 768, "dark"],
        ["registration-receipt-parent-fault", 768, "light"],
        ["approval-parent-fault", 768, "dark"],
        ["enrollment-test-denied", 768, "light"],
        ["enrollment-test-unavailable", 768, "dark"],
        ["registration-lost", 390, "dark"],
        ["registration-session-lost", 768, "dark"],
        ["registration-denied", 768, "light"],
        ["approval-local", 390, "dark"],
        ["approval-unobserved", 1440, "light"],
        ["approval-lost", 768, "dark"],
        ["approval-session-lost", 768, "light"],
        ["approval-successor", 1440, "dark"],
        ["approval-denied", 768, "light"],
        ["enrollment-list-denied", 1440, "light"],
        ["enrollment-owner-control", 768, "dark"],
        ["approval-fingerprint-conflict", 390, "light"],
        ["approval-stale-conflict", 1440, "dark"],
        ["approval-prior-rejected", 390, "light"],
        ["approval-prior-expired", 1440, "dark"],
        ["rejection-prior-approved", 768, "light"],
        ["rejection-prior-approved-local", 390, "dark"],
        ["rejection-prior-approved-unobserved", 768, "light"],
        ["rejection-prior-approved-successor", 1440, "dark"],
        ["rejection-saved", 768, "dark"],
      ] as const
    ) {
      const lateVisit = scenario.includes("-late-");
      const lateEnrollment = scenario === "enrollment-late-denied";
      const digestApproval = scenario === "registration-late-digest-approval";
      if ((lateVisitOnly && !lateVisit) || (before && lateVisit)) continue;
      let decisionSent = false;
      const reject = scenario.startsWith("rejection-") || lateVisit;
      const decisionDenied = scenario === "approval-denied";
      const listDenied = scenario === "enrollment-list-denied";
      const ownerControl = scenario === "enrollment-owner-control";
      const ownerFence = decisionDenied || listDenied || ownerControl;
      if (reviewBase && !reject && !ownerFence) continue;
      if (
        before && (reject || ownerFence ||
          scenario.endsWith("-denied") || scenario.endsWith("-conflict") ||
          scenario.includes("-prior-"))
      ) continue;
      const registration = scenario.startsWith("registration");
      const registrationReceipt = scenario.startsWith("registration-receipt-");
      const parentFault = scenario.endsWith("-parent-fault");
      const testFault = scenario.startsWith("enrollment-test-");
      if (before && (registrationReceipt || parentFault || testFault)) continue;
      let recovered = false;
      console.log(`Runtime registration/enrollment: ${scenario}`);
      const switching = scenario.endsWith("session-lost");
      const workspace = "home-owner";
      const base = `/api/w/${workspace}`;
      const bundle = {
        identity_id: "synthetic-runtime",
        public_key: `yoi-ed25519-pub:v1:${"AQ".repeat(21)}A`,
      };
      const pending = {
        enrollment_id: "synthetic-enrollment",
        state: "pending",
        binding_current: false,
        intent: {
          workspace_id: workspace,
          workspace_key_id: "fixture-key",
          requested_at: "2026-12-01T00:00:00Z",
          public_bundle: bundle,
          display_name: "Synthetic pending Runtime",
          endpoint: "https://runtime.example.test",
        },
      };
      const registeredRuntime = {
        runtime_id: "visible-runtime",
        label: "Visible Runtime",
        kind: "remote",
        status: "started",
        source: {
          kind: "remote_http",
          status: "active",
          identity_authority: "server_runtime_configuration",
          note: "Fixture registration",
        },
        management: {
          built_in: false,
          config_managed: true,
          removable: true,
          endpoint_configured: true,
          token_ref_configured: false,
          binding: { binding_id: "visible-binding" },
        },
        host_ids: [],
        worker_creation_available: true,
        os: "",
        arch: "",
        diagnostics: [],
      };
      const createdRuntime = {
        ...registeredRuntime,
        runtime_id: bundle.identity_id,
        label: "Registered by this request",
      };
      const enrollmentPath = `${base}/runtime-enrollments`;
      const decisionPath = `${enrollmentPath}/synthetic-enrollment/decision`;
      const testPath = `${base}/runtimes/visible-runtime/connection-tests`;
      const testReply = Promise.withResolvers<void>();
      const oldParentRead = Promise.withResolvers<void>();
      const ownerSnapshots: Record<
        string,
        Awaited<ReturnType<typeof ownerUi>>
      > = {};
      const reviewDenial = "PRIVATE enrollment owner denial";
      let parentRefreshStarted = false;
      let listRefreshRequested = false;
      let lateParentReads = 0;
      let bindingStatus: string | null = null;
      const context = await browser.newContext({
        viewport: { width, height: 900 },
        colorScheme: theme,
      });
      const page = await context.newPage();
      page.setDefaultTimeout(8000);
      const pageErrors: string[] = [];
      page.on("pageerror", (e) => pageErrors.push(e.message));
      const hold = Promise.withResolvers<void>();
      const admitted = Promise.withResolvers<void>();
      const enrollmentReadHeld = Promise.withResolvers<void>();
      const writes: string[] = [];
      const decisions: string[] = [];
      let sent = false;
      let runtimeReadsAfterSend = 0;
      let enrollmentReadsAfterSend = 0;
      let enrollmentReads = 0;
      const registrationTargets: string[] = [];
      await page.route("**/*", async (route) => {
        const req = route.request();
        const url = new URL(req.url());
        if (url.origin !== origin) return route.abort();
        if (req.method() !== "GET") {
          writes.push(`${req.method()} ${url.pathname}`);
          if (lateVisit && url.pathname === decisionPath) {
            if (digestApproval) return route.fulfill({ json: {
              ...pending, state: "approved", binding_current: true, binding_id: "approved-binding",
            } });
            decisionSent = true;
            return route.fulfill({ json: { ...pending, state: "rejected" } });
          }
          if (lateVisit && url.pathname === `${base}/runtimes`) {
            admitted.resolve();
            await hold.promise;
            if (scenario.endsWith("-conflict")) return route.fulfill({
              status: 409, json: { error: "stale_binding", message: "PRIVATE registration conflict", diagnostics: [] },
            });
            if (scenario.endsWith("-lost")) return route.abort("failed");
            if (scenario.endsWith("-denied")) return route.fulfill({ status: 403, body: reviewDenial });
            return route.fulfill({ status: 500, json: { error: "runtime_registration_saved_local_registration_failed", message: "Fixture local registration failed" } });
          }
          if (
            (ownerFence || testFault) && url.pathname === testPath && req.method() === "POST"
          ) {
            if (testFault) return route.fulfill({
              status: scenario === "enrollment-test-denied" ? 403 : 503,
              body: reviewDenial,
            });
            parentRefreshStarted = true;
            if (decisionDenied) await testReply.promise;
            return route.fulfill({
              json: {
                workspace_id: workspace,
                runtime_id: registeredRuntime.runtime_id,
                binding_id: registeredRuntime.management.binding.binding_id,
                status: "compatible",
                checked_at: pending.intent.requested_at,
                failure_kind: null,
                expected_protocol_version: 1,
                actual_protocol_version: 1,
                diagnostics: [],
              },
            });
          }
          if (
            ownerFence && url.pathname === `${base}/runtimes` &&
            req.method() === "POST"
          ) {
            return route.fulfill({
              status: 500,
              json: {
                error: "runtime_registration_saved_observation_unavailable",
                message: "Fixture earlier registration issue",
              },
            });
          }
          if (
            url.pathname !==
              (registration ? `${base}/runtimes` : decisionPath)
          ) return route.abort();
          if (registration) {
            const posted = req.postDataJSON();
            registrationTargets.push(posted.public_bundle.identity_id);
            if (posted.public_bundle.identity_id === "another-runtime") {
              return route.fulfill({
                status: 201,
                json: {
                  runtime_id: "another-runtime",
                  label: "Another Runtime",
                  kind: "remote",
                  status: "started",
                  source: {
                    kind: "remote_http",
                    status: "active",
                    identity_authority: "server_runtime_configuration",
                    note: "Fixture registration",
                  },
                  management: {
                    built_in: false,
                    config_managed: true,
                    removable: true,
                    endpoint_configured: true,
                    token_ref_configured: false,
                    binding: { binding_id: "another-binding" },
                  },
                  host_ids: [],
                  worker_creation_available: true,
                  os: "",
                  arch: "",
                  diagnostics: [],
                },
              });
            }
          }
          if (url.pathname === decisionPath) {
            decisions.push(req.postDataJSON().decision);
          }
          sent = true;
          admitted.resolve();
          await hold.promise;
          if (scenario.endsWith("-lost") && !switching) {
            return route.abort("failed");
          }
          if (scenario === "registration-denied") {
            return route.fulfill({
              status: 403,
              body: "PRIVATE malformed registration denial",
            });
          }
          if (registrationReceipt) return route.fulfill({ status: 201, json: createdRuntime });
          if (registration) {
            return route.fulfill({
              status: 500,
              json: {
                error: "runtime_registration_saved_observation_unavailable",
                message:
                  "Fixture: Runtime registration saved; current details unavailable.",
              },
            });
          }
          if (decisionDenied) {
            return route.fulfill({
              status: 403,
              json: { error: "forbidden", message: reviewDenial },
            });
          }
          if (
            scenario === "approval-prior-rejected" ||
            scenario === "approval-prior-expired" ||
            scenario === "rejection-saved"
          ) {
            return route.fulfill({
              json: {
                ...pending,
                state: scenario.endsWith("expired") ? "expired" : "rejected",
              },
            });
          }
          if (scenario.endsWith("-conflict")) {
            return route.fulfill({
              status: 409,
              json: {
                error: scenario === "approval-fingerprint-conflict"
                  ? "fingerprint_in_use"
                  : "stale_binding",
                message: "PRIVATE fixture conflict",
                diagnostics: [],
              },
            });
          }
          return route.fulfill({
            json: {
              ...pending,
              state: "approved",
              binding_id: "original",
              binding_current: !scenario.endsWith("-successor"),
              ...(scenario.endsWith("-local")
                ? { follow_up: "local_registration_failed" }
                : {}),
              ...(scenario.endsWith("-unobserved")
                ? { follow_up: "binding_observation_unavailable" }
                : {}),
            },
          });
        }
        if (url.pathname === `${base}/workspace` && (parentFault && sent || lateVisit && decisionSent) && !recovered) {
          return route.fulfill({ status: 503, body: "fixture parent unavailable" });
        }
        if (url.pathname === `${base}/runtimes`) {
          if (sent) runtimeReadsAfterSend++;
          if (sent && scenario === "registration-receipt-list-fault") {
            return route.fulfill({ status: 503, body: "fixture list unavailable" });
          }
          const oldParentData = ownerFence && parentRefreshStarted;
          if (oldParentData) {
            lateParentReads++;
            await oldParentRead.promise;
          }
          return route.fulfill({
            json: {
              workspace_id: workspace,
              items: ownerFence || testFault
                ? [{
                  ...registeredRuntime,
                  label: oldParentData
                    ? "Visible Runtime (refreshed)"
                    : registeredRuntime.label,
                }]
                : sent && registrationReceipt
                ? [{
                  ...createdRuntime,
                  management: { ...createdRuntime.management, binding: {
                    binding_id: scenario.endsWith("-successor") ? "successor-binding" : "visible-binding",
                  } },
                }]
                : [],
              limit: 200,
              source: "fixture",
              diagnostics: [],
            },
          });
        }
        if (
          (ownerFence || testFault) && url.pathname === `${base}/settings/signing-identity`
        ) {
          return route.fulfill({ json: identityFixture(workspace) });
        }
        if (url.pathname === enrollmentPath) {
          enrollmentReads++;
          if (lateEnrollment && decisionSent && !recovered) {
            enrollmentReadHeld.resolve();
            await hold.promise;
            return route.fulfill({ status: 401, body: reviewDenial });
          }
          if (listRefreshRequested && listDenied) {
            return route.fulfill({ status: 401, body: reviewDenial });
          }
          if (sent) enrollmentReadsAfterSend++;
          if (sent && scenario.endsWith("-conflict")) {
            return route.fulfill({
              status: 503,
              json: {
                error: "unavailable",
                message: "fixture list read failed",
              },
            });
          }
          return route.fulfill({
            json: {
              items: (registration && !lateVisit && scenario !== "registration-denied") ||
                  (sent && scenario === "approval-lost")
                ? []
                : [pending],
            },
          });
        }
        return route.continue();
      });
      const button = (name: string) =>
        page.getByRole("button", { name, exact: true });
      const pendingRow = page.getByRole("heading", {
        name: pending.intent.display_name,
      });
      const issue = page.getByText(/Runtime registration saved, but current/);
      const connectionResult = page.getByText(
        /Connection test: Signed ping succeeded/,
      );
      const ownerAlert = page.getByRole("alert").filter({
        hasText: /Runtime management access denied/,
      });
      async function ownerUi() {
        return {
          addToggle: await button("Add Runtime").count() +
            await button("Close").count(),
          form: await page.getByRole("heading", {
            name: "Connect a remote Runtime",
          }).count(),
          draftInput: await page.getByLabel("Runtime public bundle").count(),
          signingBundle: await page.getByText(/fixture-workspace-key/).count(),
          previousIssue: await issue.count(),
          pendingSection: await page.getByRole("heading", {
            name: "Pending enrollment",
          }).count(),
          pendingRow: await pendingRow.count(),
          pendingEndpoint: await page.getByText(pending.intent.endpoint, {
            exact: true,
          }).count(),
          enrollmentRefresh: await button("Refresh enrollments").count(),
          runtimeTest: await button("Test").count(),
          connectionResult: await connectionResult.count(),
        };
      }
      async function capture(status: number | undefined) {
        assertEquals(pageErrors, []);
        assertEquals(
          await page.evaluate(() =>
            document.documentElement.scrollWidth > innerWidth
          ),
          false,
        );
        const image = `${output}/${scenario}.png`;
        await page.screenshot({ path: image, fullPage: true });
        captures.push({
          scenario,
          width,
          theme,
          status,
          writes,
          runtimeReadsAfterSend,
          enrollmentReadsAfterSend,
          decisions,
          ...(ownerFence && { ownerSnapshots, lateParentReads }),
          ...(bindingStatus && { bindingStatus }),
          image,
          hash: await sha256File(image),
          accessibility: await page.locator(".runtimes-page").ariaSnapshot(),
        });
      }
      try {
        const documentResponse = await page.goto(
          `${origin}/w/${workspace}/settings/runtimes`,
        );
        if (lateVisit) {
          await pendingRow.waitFor();
          const fill = async () => {
            await button("Add Runtime").click();
            await page.getByLabel("Runtime public bundle").fill(JSON.stringify(bundle));
            await page.getByLabel("Endpoint", { exact: true }).fill(pending.intent.endpoint);
            await button("Preview fingerprint").click();
          };
          const holdRegistrationDigest = async () => {
            await page.evaluate(() => {
              // Pause only the next registration digest, after its preview finished.
              const digest = SubtleCrypto.prototype.digest;
              SubtleCrypto.prototype.digest = async function (...args) {
                SubtleCrypto.prototype.digest = digest;
                await new Promise<void>((resolve) => Object.assign(window, { releaseRegistrationDigest: resolve }));
                return digest.apply(this, args);
              };
            });
            await button("Register Runtime").click();
            await page.waitForFunction(() => Reflect.has(window, "releaseRegistrationDigest"));
          };
          if (digestApproval) {
            await fill();
            await button("Register Runtime").and(page.locator(":enabled")).waitFor();
            await holdRegistrationDigest();
            await button("Approve").click();
            await page.getByText(/Enrollment approved/).waitFor();
            await page.evaluate(() => Reflect.get(window, "releaseRegistrationDigest")());
            await page.getByText(/Check the previous registration result/).waitFor();
            assertEquals(writes, [`POST ${decisionPath}`]);
            await capture(documentResponse?.status());
            continue;
          }
          const response = scenario.endsWith("-lost")
            ? page.waitForEvent("requestfailed", (r) => r.method() === "POST" && r.url().endsWith(`${base}/runtimes`))
            : page.waitForResponse((r) => lateEnrollment
              ? r.request().method() === "GET" && r.url().endsWith(enrollmentPath) && r.status() === 401
              : r.request().method() === "POST" && r.url().endsWith(`${base}/runtimes`));
          void response.catch(() => {});
          if (!lateEnrollment) {
            await fill();
            await button("Register Runtime").click();
            await admitted.promise;
          }
          await button("Reject").click();
          if (lateEnrollment) await enrollmentReadHeld.promise;
          await page.getByText("Workspace details could not be loaded").waitFor();
          const digestRace = scenario === "registration-late-digest";
          if (digestRace) {
            recovered = true;
            await button("Retry").click();
            await fill();
            await button("Register Runtime").and(page.locator(":enabled")).waitFor();
            await holdRegistrationDigest();
          }
          const newAuth = scenario === "registration-late-new-auth-denied";
          if (newAuth) {
            const peer = await context.newPage();
            await peer.goto(`${origin}/health`);
            await peer.evaluate(() => localStorage.setItem("yoi.browser-auth-generation", "late-visit-test-auth-switch"));
            await peer.close();
          }
          hold.resolve();
          const reply = await response;
          if ("finished" in reply && reply.status() !== 401 && reply.status() !== 403) await reply.finished();
          await page.evaluate(() => new Promise<void>((done) => requestAnimationFrame(() => requestAnimationFrame(() => done()))));
          recovered = true;
          if (!digestRace) await button("Retry").click();
          await page.getByText("No Runtimes are visible.").waitFor();
          if (digestRace) {
            await page.getByText(/saved, but local registration/i).waitFor();
            await page.evaluate(() => Reflect.get(window, "releaseRegistrationDigest")());
            await page.getByText(/Check the previous registration result/).waitFor();
          } else if (scenario.endsWith("-conflict")) {
            await page.getByText(/Registration was rejected.*binding changed/i).waitFor();
            assertEquals(await page.getByText(/PRIVATE registration conflict/).count(), 0);
          } else if (newAuth) {
            await button("Add Runtime").waitFor();
            assertEquals(await page.getByText(/registration outcome is unknown|registration saved/i).count(), 0);
          } else if (scenario.endsWith("-denied")) {
            assertEquals(await button("Add Runtime").count(), 0);
            assertEquals(await pendingRow.count(), 0);
          } else {
            await page.getByText(scenario.endsWith("-lost") ? /registration outcome is unknown/i : /saved, but local registration/i).waitFor();
            await fill();
            await button("Register Runtime").click();
            await page.getByText(/Check the previous registration result/).waitFor();
          }
          assertEquals(await page.getByText(reviewDenial).count(), 0);
          assertEquals(writes, [...(lateEnrollment ? [] : [`POST ${base}/runtimes`]), `POST ${decisionPath}`]);
          await capture(documentResponse?.status());
          continue;
        }
        if (testFault) {
          await pendingRow.waitFor();
          await button("Add Runtime").click();
          await button("Copy Workspace public bundle").waitFor();
          const draft = page.getByLabel("Runtime public bundle");
          await draft.fill(JSON.stringify(bundle));
          const tested = page.waitForResponse((response) => response.url().endsWith(testPath));
          await button("Test").click();
          assertEquals((await tested).status(), scenario.endsWith("-denied") ? 403 : 503);
          if (scenario.endsWith("-denied")) {
            await ownerAlert.waitFor();
            assertEquals(Object.values(await ownerUi()).every((count) => count === 0), true);
          } else {
            await button("Test").and(page.locator(":enabled")).waitFor();
            assertEquals(await ownerAlert.count(), 0);
            await pendingRow.waitFor();
            assertEquals(await draft.inputValue(), JSON.stringify(bundle));
          }
          assertEquals(writes, ["POST " + testPath]);
          assertEquals(lateParentReads, 0);
          await capture(documentResponse?.status());
          continue;
        }
        if (ownerFence) {
          const runtimeLink = page.getByRole("link", {
            name: registeredRuntime.label,
            exact: true,
          });
          await runtimeLink.waitFor();
          await pendingRow.waitFor();
          const draftInput = page.getByLabel("Runtime public bundle");
          const fillDraft = async () => {
            await button("Add Runtime").click();
            await draftInput.fill(JSON.stringify(bundle));
            await page.getByLabel("Endpoint", { exact: true }).fill(
              pending.intent.endpoint,
            );
          };
          await fillDraft();
          await button("Preview fingerprint").click();
          await button("Register Runtime").click();
          await issue.waitFor();
          await fillDraft();
          await button("Copy Workspace public bundle").waitFor();

          const testRequest = page.waitForRequest((r) =>
            r.url().endsWith(testPath) && r.method() === "POST"
          );
          const lateTest = page.waitForResponse((r) =>
            r.url().endsWith(testPath) && r.request().method() === "POST"
          );
          // The decision and connection response have independent release points.
          void lateTest.catch(() => {});
          const parentRead = !decisionDenied
            ? page.waitForRequest((r) =>
              r.url().endsWith(`${base}/runtimes`) && r.method() === "GET"
            )
            : null;
          await button("Test").click();
          await testRequest;
          if (parentRead) {
            await parentRead;
            await connectionResult.waitFor();
          }
          const ownerBefore = await ownerUi();
          ownerSnapshots.beforeResponse = ownerBefore;
          assertEquals(
            Object.entries(ownerBefore).every(([element, count]) =>
              count ===
                (element === "connectionResult" && decisionDenied ? 0 : 1)
            ),
            true,
          );
          assertEquals(await draftInput.inputValue(), JSON.stringify(bundle));

          if (decisionDenied) {
            const response = page.waitForResponse((r) =>
              r.url().endsWith(decisionPath)
            );
            hold.resolve();
            await button("Approve").click();
            assertEquals((await response).status(), 403);
          } else {
            listRefreshRequested = true;
            const response = page.waitForResponse((r) =>
              r.url().endsWith(enrollmentPath)
            );
            await button("Refresh enrollments").click();
            assertEquals((await response).status(), listDenied ? 401 : 200);
          }
          if (!ownerControl) {
            if (reviewBase) {
              await page.getByRole("alert").filter({
                hasText: /Runtime enrollment access denied/,
              }).waitFor();
            } else await ownerAlert.waitFor();
            await runtimeLink.waitFor();
            assertEquals(
              await page.getByText(reviewDenial, { exact: false }).count(),
              0,
            );
          }
          ownerSnapshots.afterResponse = await ownerUi();

          testReply.resolve();
          oldParentRead.resolve();
          await (await lateTest).finished();
          if (!decisionDenied || reviewBase) {
            // The late parent payload is accepted as current for the visible Runtime list.
            // Its stale positive owner projection must not restore owner-only UI.
            await page.getByRole("link", {
              name: "Visible Runtime (refreshed)",
              exact: true,
            }).waitFor();
          } else {
            // Flush rendering after the held response before sampling forbidden effects.
            await page.evaluate(() =>
              new Promise<void>((resolve) => {
                requestAnimationFrame(() =>
                  requestAnimationFrame(() => resolve())
                );
              })
            );
            await runtimeLink.waitFor();
          }

          const ownerAfter = await ownerUi();
          ownerSnapshots.afterLateCompletion = ownerAfter;
          if (ownerControl) {
            assertEquals(ownerAfter, ownerBefore);
            assertEquals(await draftInput.inputValue(), JSON.stringify(bundle));
            assertEquals(lateParentReads, 1);
          } else if (reviewBase) {
            // The comparison build only withheld child row data.
            assertEquals(ownerAfter, {
              ...ownerBefore,
              pendingRow: 0,
              pendingEndpoint: 0,
              connectionResult: 1,
            });
            assertEquals(await draftInput.inputValue(), JSON.stringify(bundle));
            assertEquals(lateParentReads, 1);
          } else {
            for (
              const snapshot of [
                ownerSnapshots.afterResponse,
                ownerAfter,
              ]
            ) {
              assertEquals(
                Object.values(snapshot).every((count) => count === 0),
                true,
                JSON.stringify(snapshot),
              );
            }
            assertEquals(lateParentReads, listDenied ? 1 : 0);
            await ownerAlert.waitFor();
          }
          assertEquals(writes, [
            `POST ${base}/runtimes`,
            `POST ${testPath}`,
            ...(decisionDenied ? [`POST ${decisionPath}`] : []),
          ]);
          assertEquals(decisions, decisionDenied ? ["approve"] : []);
          assertEquals(enrollmentReadsAfterSend, 0);
          assertEquals(
            await page.getByText(reviewDenial, { exact: false }).count(),
            0,
          );
          assertEquals(enrollmentReads, decisionDenied ? 1 : 2);
          await capture(documentResponse?.status());
          continue;
        }
        await page.getByText("No Runtimes are visible.", { exact: true })
          .waitFor();
        if (registration) {
          await button("Add Runtime").click();
          await page.getByLabel("Runtime public bundle").fill(
            JSON.stringify(bundle),
          );
          await page.getByLabel("Endpoint", { exact: true }).fill(
            pending.intent.endpoint,
          );
          await button("Preview fingerprint").click();
        }
        const action = button(
          registration ? "Register Runtime" : reject ? "Reject" : "Approve",
        );
        const result = scenario.endsWith("-lost") && !switching
          ? page.waitForEvent(
            "requestfailed",
            (req) => req.method() === "POST",
          )
          : page.waitForResponse((r) => r.request().method() === "POST");
        const savedRejectionRead = scenario === "rejection-saved"
          ? page.waitForResponse((r) =>
            r.url().endsWith(enrollmentPath) && r.request().method() === "GET"
          )
          : null;
        const savedRejectionParentRead = savedRejectionRead
          ? page.waitForRequest((r) =>
            r.url().endsWith(`${base}/runtimes`) && r.method() === "GET"
          )
          : null;
        await action.click();
        await admitted.promise;
        if (switching) {
          const peer = await context.newPage();
          await peer.goto(`${origin}/health`);
          await peer.evaluate(() =>
            localStorage.setItem(
              "yoi.browser-auth-generation",
              JSON.stringify({
                id: "switch-fixture",
                reason: "authentication",
              }),
            )
          );
          await peer.close();
        }
        hold.resolve();
        await result;
        if (registrationReceipt || parentFault) {
          const receipt = page.getByText(registrationReceipt ? /Runtime registered for this Workspace/ : /Enrollment approved/);
          if (parentFault) {
            await page.getByText("Workspace details could not be loaded").waitFor();
            assertEquals(await receipt.count(), 0);
            assertEquals(await button("Add Runtime").count(), 0);
            recovered = true;
            await button("Retry").click();
          }
          await receipt.waitFor();
          if (registrationReceipt) {
            if (scenario.endsWith("-current") || parentFault) {
              await page.getByText(/Run Test to observe a signed ping/).waitFor();
              await button("Test").waitFor();
            } else {
              await page.getByText(scenario.endsWith("-successor")
                ? /The list shows a different binding/ : /could not be verified in the current list/).waitFor();
              assertEquals(await button("Test").count(), 0);
              assertEquals(await page.getByText(/Run Test to observe a signed ping/).count(), 0);
            }
            await button("Add Runtime").click();
            await page.getByLabel("Runtime public bundle").fill(JSON.stringify(bundle));
            await page.getByLabel("Endpoint", { exact: true }).fill(pending.intent.endpoint);
            await button("Preview fingerprint").click();
            await action.click();
            await page.getByText(/Check the previous registration result/).waitFor();
          } else {
            await page.waitForFunction(() => document.querySelector(".enrollments")?.getAttribute("aria-busy") === "false");
            assertEquals(await button("Approve").count(), 0);
          }
          assertEquals(writes.length, 1);
          assertEquals(runtimeReadsAfterSend, parentFault ? 2 : 1);
          await capture(documentResponse?.status());
          continue;
        }
        if (switching) {
          if (!before) {
            await button("Add Runtime").waitFor({ state: "hidden" });
            await page.getByRole("heading", { name: "Pending enrollment" })
              .waitFor({ state: "hidden" });
            assertEquals(
              await page.getByText(
                /Enrollment approved|Runtime registration saved/,
              ).count(),
              0,
            );
          }
        } else if (scenario === "registration-denied") {
          await page.getByText("Runtime management access denied.", {
            exact: false,
          }).waitFor();
          await button("Add Runtime").waitFor({ state: "hidden" });
          await page.getByText("Synthetic pending Runtime", { exact: true })
            .waitFor({ state: "hidden" });
          assertEquals(
            await page.getByLabel("Runtime public bundle").count(),
            0,
          );
          assertEquals(await page.getByText(/PRIVATE malformed/).count(), 0);
          assertEquals(runtimeReadsAfterSend, 0);
        } else if (registration) {
          await page.getByText(
            scenario === "registration-lost"
              ? (before ? /Failed to fetch/ : /Registration outcome is unknown/)
              : (before
                ? /Fixture: Runtime registration saved/
                : /Runtime registration saved, but current/),
          ).waitFor();
          assertEquals(await action.count(), before ? 1 : 0);
          assertEquals(runtimeReadsAfterSend, 0);
          if (!before) {
            await button("Add Runtime").click();
            const bundleInput = page.getByLabel("Runtime public bundle");
            await bundleInput.fill(
              JSON.stringify({
                ...bundle,
                identity_id: "\u0085" + bundle.identity_id,
              }),
            );
            await button("Preview fingerprint").click();
            await page.getByText(/Enter a Runtime identity of 1–96 ASCII/)
              .waitFor();
            assertEquals(registrationTargets, [bundle.identity_id]);
            await bundleInput.fill(JSON.stringify(bundle));
            await page.getByLabel("Endpoint", { exact: true }).fill(
              pending.intent.endpoint,
            );
            await button("Preview fingerprint").click();
            await action.click();
            await page.getByText(
              /Check the previous registration result for this Runtime/,
            ).waitFor();
            assertEquals(registrationTargets, [bundle.identity_id]);

            await bundleInput.fill(
              JSON.stringify({ ...bundle, identity_id: "another-runtime" }),
            );
            await button("Preview fingerprint").click();
            await action.click();
            await page.getByText(/Runtime registered for this Workspace/)
              .waitFor();
            assertEquals(registrationTargets, [
              bundle.identity_id,
              "another-runtime",
            ]);
          }
        } else if (scenario.endsWith("-conflict")) {
          const conflict = page.getByText(
            scenario === "approval-fingerprint-conflict"
              ? /this Runtime key fingerprint is already in use/
              : /(?:Runtime|binding).*changed/i,
          ).first();
          await conflict.waitFor();
          assertEquals(
            await page.getByText(
              /PRIVATE fixture|not confirmed|not proof it was not saved/,
            ).count(),
            0,
          );
          if (enrollmentReadsAfterSend === 0) {
            const read = page.waitForResponse((r) =>
              r.url().endsWith("/runtime-enrollments") &&
              r.request().method() === "GET"
            );
            await button("Refresh enrollments").click();
            assertEquals((await read).status(), 503);
          }
          await conflict.waitFor();
          await page.getByText(
            "Pending Runtime enrollments could not be refreshed.",
          ).waitFor();
          assertEquals(await action.count(), 0);
        } else if (scenario.includes("-prior-")) {
          const earlierState = scenario.split("-prior-")[1].split("-")[0];
          await page.getByText(
            new RegExp(
              "already[^.]*" + earlierState + "|" + earlierState +
                "[^.]*already",
              "i",
            ),
          ).first().waitFor();
          await page.waitForFunction(() =>
            document.querySelector(".enrollments")?.getAttribute(
              "aria-busy",
            ) === "false"
          );
          assertEquals(await action.count(), 0);
          assertEquals(await page.getByText(/outcome is unknown/).count(), 0);
          assertEquals(runtimeReadsAfterSend, 0);
          assertEquals(enrollmentReadsAfterSend, 0);
          if (reject) {
            assertEquals(decisions, ["reject"]);
            const notices = page.locator(".enrollments").getByRole("status");
            const requestedState = notices.filter({
              hasText: /already approved\. This request did not change it\./,
            });
            await requestedState.waitFor();
            bindingStatus = await requestedState.textContent();
            const expectedConcern = scenario.endsWith("-local")
              ? "local registration did not finish"
              : scenario.endsWith("-unobserved")
              ? "the current Runtime binding could not be confirmed"
              : scenario.endsWith("-successor")
              ? "its binding is no longer current"
              : null;
            const concern = notices.filter({
              hasText: /For the earlier approval/,
            });
            if (reviewBase || expectedConcern === null) {
              assertEquals(await concern.count(), 0);
            } else {await concern.filter({ hasText: expectedConcern })
                .waitFor();}
          }
        } else if (savedRejectionRead) {
          await page.getByText(
            "Enrollment rejected. No binding was created.",
            { exact: true },
          ).waitFor();
          await savedRejectionRead;
          await savedRejectionParentRead;
          assertEquals(await action.count(), 0);
          assertEquals(decisions, ["reject"]);
          assertEquals(enrollmentReadsAfterSend, 1);
          assertEquals(runtimeReadsAfterSend, 1);
        } else if (scenario === "approval-lost") {
          await page.getByText(/Refresh enrollments before another decision/)
            .waitFor();
          assertEquals(await action.isDisabled(), true);
          await button("Refresh enrollments").click();
          await page.getByText(
            /The previous decision outcome was not confirmed/,
          ).waitFor();
          assertEquals(await action.count(), 0);
        } else {
          await page.getByText(
            scenario === "approval-local"
              ? /Enrollment approved, but local registration/
              : scenario === "approval-unobserved"
              ? /Enrollment approved, but the current Runtime/
              : /Enrollment approved, but its binding is no longer current/,
          ).waitFor();
          // A delayed/stale pending list must not restore the settled action.
          const refresh = button("Refresh enrollments");
          await refresh.waitFor();
          await page.waitForFunction(() =>
            document.querySelector(".enrollments")?.getAttribute(
              "aria-busy",
            ) === "false"
          );
          assertEquals(await action.count(), before ? 1 : 0);
        }
        assertEquals(
          writes.length,
          registration && !switching && !before &&
            scenario !== "registration-denied"
            ? 2
            : 1,
        );
        await capture(documentResponse?.status());
      } finally {
        hold.resolve();
        testReply.resolve();
        oldParentRead.resolve();
        await context.close();
      }
    }
  } finally {
    await Deno.writeTextFile(
      `${output}/review-context.json`,
      JSON.stringify(captures, null, 2),
    );
    await browser?.close();
    await stopOwnedProcesses(processes);
  }
});
