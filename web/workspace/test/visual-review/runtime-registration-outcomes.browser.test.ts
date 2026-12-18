/// <reference lib="dom" />
import { assertEquals } from "jsr:@std/assert@1.0.19";
import { chromium } from "npm:playwright@1.59.1";
import {
  startOwnedProcesses,
  stopOwnedProcesses,
} from "../../../../tools/web-ux/src/processes.ts";
import { sha256File } from "../../../../tools/web-ux/src/artifacts.ts";

Deno.test("Runtime Settings separates a saved change from a lost response and current observations", async () => {
  const before = Deno.args.includes("--before");
  const root = new URL("../../../../", import.meta.url).pathname;
  const output = `${root}target/web-ux/runtime-registration/${
    before ? "before" : "after"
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
        ["registration-saved", 1440, "light"],
        ["registration-lost", 390, "dark"],
        ["registration-session-lost", 768, "dark"],
        ["registration-denied", 768, "light"],
        ["approval-local", 390, "dark"],
        ["approval-unobserved", 1440, "light"],
        ["approval-lost", 768, "dark"],
        ["approval-session-lost", 768, "light"],
        ["approval-successor", 1440, "dark"],
        ["approval-denied", 768, "light"],
        ["approval-fingerprint-conflict", 390, "light"],
        ["approval-stale-conflict", 1440, "dark"],
        ["approval-prior-rejected", 390, "light"],
        ["approval-prior-expired", 1440, "dark"],
        ["rejection-prior-approved", 768, "light"],
      ] as const
    ) {
      if (
        before &&
        (scenario.endsWith("-denied") || scenario.endsWith("-conflict") ||
          scenario.includes("-prior-"))
      ) continue;
      const registration = scenario.startsWith("registration");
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
      const writes: string[] = [];
      let sent = false;
      let runtimeReadsAfterSend = 0;
      let enrollmentReadsAfterSend = 0;
      const registrationTargets: string[] = [];
      await page.route("**/*", async (route) => {
        const req = route.request();
        const url = new URL(req.url());
        if (url.origin !== origin) return route.abort();
        if (req.method() !== "GET") {
          writes.push(`${req.method()} ${url.pathname}`);
          if (
            url.pathname !==
              (registration
                ? `${base}/runtimes`
                : `${base}/runtime-enrollments/synthetic-enrollment/decision`)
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
          if (scenario === "approval-denied") {
            return route.fulfill({
              status: 403,
              json: { error: "forbidden", message: "PRIVATE fixture denial" },
            });
          }
          if (
            scenario === "approval-prior-rejected" ||
            scenario === "approval-prior-expired"
          ) {
            return route.fulfill({
              json: {
                ...pending,
                state: scenario.endsWith("rejected") ? "rejected" : "expired",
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
              binding_current: scenario !== "approval-successor",
              ...(scenario === "approval-local"
                ? { follow_up: "local_registration_failed" }
                : {}),
              ...(scenario === "approval-unobserved"
                ? { follow_up: "binding_observation_unavailable" }
                : {}),
            },
          });
        }
        if (url.pathname === `${base}/runtimes`) {
          if (sent) runtimeReadsAfterSend++;
          return route.fulfill({
            json: {
              workspace_id: workspace,
              items: [],
              limit: 200,
              source: "fixture",
              diagnostics: [],
            },
          });
        }
        if (url.pathname === `${base}/runtime-enrollments`) {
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
              items: (registration && scenario !== "registration-denied") ||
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
      try {
        const documentResponse = await page.goto(
          `${origin}/w/${workspace}/settings/runtimes`,
        );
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
          registration
            ? "Register Runtime"
            : scenario === "rejection-prior-approved"
            ? "Reject"
            : "Approve",
        );
        const result = scenario.endsWith("-lost") && !switching
          ? page.waitForEvent("requestfailed", (req) => req.method() === "POST")
          : page.waitForResponse((r) => r.request().method() === "POST");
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
                identity_id: " " + bundle.identity_id + " ",
              }),
            );
            await button("Preview fingerprint").click();
            await page.getByText(/without leading or trailing whitespace/)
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
        } else if (scenario === "approval-denied") {
          await page.getByText(
            /Runtime enrollment access denied/,
          ).first().waitFor();
          assertEquals(
            await page.getByText("Synthetic pending Runtime", { exact: true })
              .count(),
            0,
          );
          assertEquals(
            await page.getByText(pending.intent.endpoint, { exact: true })
              .count(),
            0,
          );
          assertEquals(await action.count(), 0);
          assertEquals(await page.getByText(/PRIVATE fixture/).count(), 0);
          assertEquals(enrollmentReadsAfterSend, 0);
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
          const earlierState = scenario.split("-prior-")[1];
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
          status: documentResponse?.status(),
          writes,
          runtimeReadsAfterSend,
          image,
          hash: await sha256File(image),
          accessibility: await page.locator(".runtimes-page").ariaSnapshot(),
        });
      } finally {
        hold.resolve();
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
