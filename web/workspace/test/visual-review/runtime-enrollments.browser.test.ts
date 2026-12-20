/// <reference lib="dom" />
import { assert, assertEquals } from "jsr:@std/assert@1.0.19";
import { chromium } from "npm:playwright@1.59.1";
import {
  startOwnedProcesses,
  stopOwnedProcesses,
} from "../../../../tools/web-ux/src/processes.ts";
import { sha256File } from "../../../../tools/web-ux/src/artifacts.ts";

// 本番buildと合成HTTPを接続する。Backendの認証・所有証明・永続化の検証ではない。
// --before は変更前buildの目視証拠だけを採取し、新機能の成功とは扱わない。
Deno.test("Runtime enrollment review preserves exact decisions, failure recovery and owner boundaries", async () => {
  const before = Deno.args.includes("--before");
  const root = new URL("../../../../", import.meta.url).pathname;
  const output = `${root}web/workspace/.tmp-t899.local/visual/${
    before ? "before" : "after"
  }`;
  await Deno.mkdir(output, { recursive: true });
  const listener = Deno.listen({ hostname: "127.0.0.1", port: 0 });
  const port = (listener.addr as Deno.NetAddr).port;
  listener.close();
  const origin = `http://127.0.0.1:${port}`;
  const processes = await startOwnedProcesses(
    [{
      id: "runtime-enrollment-fixture",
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
  const captures: unknown[] = [];
  let browser: Awaited<ReturnType<typeof chromium.launch>> | undefined;
  try {
    browser = await chromium.launch({
      headless: true,
      executablePath: Deno.args.find((arg) => arg.startsWith("--chromium="))
        ?.slice("--chromium=".length),
    });
    for (const theme of ["light", "dark"] as const) {
      for (const width of [1440, 768, 390]) {
        for (
          const state of [
            "pending",
            "empty",
            "error",
            "long-key",
            "member",
            "loading",
            "forbidden",
          ] as const
        ) {
          const workspaceId = state === "member" ? "home-member" : "home-owner";
          const page = await browser.newPage({
            viewport: { width, height: 1000 },
            colorScheme: theme,
            reducedMotion: "reduce",
          });
          page.setDefaultTimeout(10000);
          const errors: {
            kind: string;
            message?: string;
            status?: number;
            url?: string;
          }[] = [];
          const semanticEvidence: unknown[] = [];
          const additionalCaptures: {
            stage: string;
            image: string;
            sha256: string;
          }[] = [];
          page.on(
            "pageerror",
            (error) => errors.push({ kind: "page", message: error.message }),
          );
          page.on("console", (message) => {
            if (message.type() === "error") {
              errors.push({ kind: "console", message: message.text() });
            }
          });
          page.on(
            "requestfailed",
            (request) =>
              errors.push({
                kind: "request",
                url: request.url(),
                message: request.failure()?.errorText,
              }),
          );
          page.on("response", (response) => {
            if (response.status() >= 400) {
              errors.push({
                kind: "http",
                status: response.status(),
                url: response.url(),
              });
            }
          });
          let failLoad = state === "error";
          let releaseLoad: (() => void) | undefined;
          const loadingGate = new Promise<void>((resolve) => {
            releaseLoad = resolve;
          });
          const keyboardDecisions = state === "pending" && width === 1440 &&
            theme === "light";
          const movedFocusDecision = state === "pending" && theme === "dark" &&
            (width === 390 || width === 768);
          let releaseDecision: () => void = () => {};
          const decisionGate = new Promise<void>((resolve) => {
            releaseDecision = resolve;
          });
          let firstApproved = false;
          let decided = false;
          let failDecision = true;
          const decisions: unknown[] = [];
          const enrollmentRequests: string[] = [];
          const enrollment = {
            enrollment_id: "enrollment/immutable ?#1",
            intent: {
              requested_at: "2026-09-01T12:00:00Z",
              workspace_id: workspaceId,
              workspace_key_id: "fixture-workspace-key",
              public_bundle: {
                identity_id: state === "long-key"
                  ? `runtime-${"long-identity-".repeat(15)}`
                  : "build-runtime",
                public_key: `yoi-ed25519-pub:v1:${"AQ".repeat(21)}A`,
              },
              endpoint: state === "long-key"
                ? `https://runtime.example.test/${
                  "endpoint-segment-".repeat(30)
                }`
                : "https://runtime.example.test",
              display_name: state === "long-key"
                ? `Build Runtime ${"long-name-".repeat(20)}`
                : "Build Runtime",
            },
            state: "pending",
            binding_current: false,
          };
          const nextEnrollment = {
            ...enrollment,
            enrollment_id: "enrollment/second ?#2",
            intent: {
              ...enrollment.intent,
              display_name: "Deploy Runtime",
              public_bundle: { ...enrollment.intent.public_bundle, identity_id: "deploy-runtime" },
            },
          };
          await page.route(
            "**/api/w/*/runtimes",
            (route) =>
              route.fulfill({
                json: {
                  workspace_id: workspaceId,
                  items: [],
                  limit: 200,
                  source: "fixture",
                  diagnostics: [],
                },
              }),
          );
          await page.route(
            "**/api/w/*/runtime-enrollments**",
            async (route) => {
              enrollmentRequests.push(route.request().method());
              if (route.request().method() === "GET") {
                if (state === "loading") await loadingGate;
                if (state === "forbidden") {
                  return await route.fulfill({
                    status: 403,
                    json: { message: "Owner permission required" },
                  });
                }
                if (failLoad) {
                  return await route.fulfill({
                    status: 503,
                    json: { message: "Enrollment service unavailable" },
                  });
                }
                return await route.fulfill({
                  json: {
                    items: state === "empty" || decided
                      ? []
                      : [keyboardDecisions && firstApproved ? nextEnrollment : enrollment],
                  },
                });
              }
              const body = route.request().postDataJSON();
              decisions.push({
                path: new URL(route.request().url()).pathname,
                body,
              });
              if (movedFocusDecision) await decisionGate;
              if (keyboardDecisions && !firstApproved) {
                firstApproved = true;
                return await route.fulfill({
                  json: {
                    ...enrollment,
                    state: "approved",
                    binding_id: "fixture-first-binding",
                    binding_current: true,
                  },
                });
              }
              if (failDecision) {
                failDecision = false;
                return await route.fulfill({
                  status: 409,
                  json: {
                    error: "stale_binding",
                    message: "PRIVATE decision diagnostic",
                    diagnostics: [],
                  },
                });
              }
              decided = true;
              if (state === "pending" && width === 768 && theme === "dark") {
                return await route.abort("failed");
              }
              await route.fulfill({
                json: {
                  ...(keyboardDecisions ? nextEnrollment : enrollment),
                  state: body.decision === "approve" ? "approved" : "rejected",
                  ...(body.decision === "approve"
                    ? { binding_id: "fixture-binding", binding_current: true }
                    : {}),
                },
              });
            },
          );
          // Keep a real browser input outside the refreshed subtree so focus
          // assertions don't depend on a particular settings form staying mounted.
          async function moveFocusBeforeReply() {
            const unrelated = page.locator("#enrollment-unrelated-input");
            await page.evaluate(() => {
              const input = document.createElement("input");
              input.id = "enrollment-unrelated-input";
              input.setAttribute("aria-label", "Unrelated input");
              document.body.append(input);
            });
            const approve = page.getByRole("button", { name: "Approve", exact: true });
            await Promise.all([
              page.waitForRequest((request) => request.method() === "POST" && request.url().endsWith("/decision")),
              approve.press("Enter"),
            ]);
            await page.getByRole("button", { name: "Saving decision…", exact: true }).waitFor();
            await unrelated.focus();
            assert(await unrelated.evaluate((element) => element === document.activeElement));
            releaseDecision();
            return unrelated;
          }
          try {
            const documentResponse = await page.goto(
              `${origin}/w/${workspaceId}/settings/runtimes`,
            );
            await page.getByRole("heading", { name: "Runtimes", exact: true })
              .waitFor();
            await page.getByText("No Runtimes are visible.", { exact: true })
              .waitFor();
            if (!before && state !== "member") {
              const section = page.getByRole("heading", {
                name: "Pending enrollment",
                exact: true,
              });
              if (state !== "forbidden") await section.waitFor();
              if (state === "error") {
                await page.getByRole("alert").filter({
                  hasText: "Pending Runtime enrollments could not be refreshed.",
                }).waitFor();
                assertEquals(await page.getByText("Enrollment service unavailable").count(), 0);
              } else if (state === "forbidden") {
                await page.getByRole("alert").filter({
                  hasText: "Runtime management access denied.",
                }).waitFor();
                assertEquals(await section.count(), 0);
                assertEquals(await page.getByText("Owner permission required").count(), 0);
                assertEquals(
                  await page.getByRole("button", {
                    name: "Approve",
                    exact: true,
                  }).count(),
                  0,
                );
              } else if (state === "loading") {
                await page.getByRole("status").filter({
                  hasText: "Reading pending Runtime enrollments",
                }).waitFor();
              } else if (state === "empty") {
                await page.getByText("No pending Runtime enrollments.", {
                  exact: true,
                }).waitFor();
              } else {await page.getByRole("button", {
                  name: "Approve",
                  exact: true,
                }).waitFor();}
            }
            if (!before && state === "member") {
              assertEquals(
                await page.getByRole("button", { name: "Approve", exact: true })
                  .count(),
                0,
              );
              assertEquals(enrollmentRequests, []);
            }
            if (!before && state !== "member" && state !== "forbidden") {
              const busy = await page.locator(".enrollments").getAttribute(
                "aria-busy",
              );
              assertEquals(busy, state === "loading" ? "true" : "false");
              semanticEvidence.push({
                stage: "initial",
                busy,
                alerts: await page.getByRole("alert").allTextContents(),
                statuses: await page.getByRole("status").allTextContents(),
              });
            }
            const image = `${output}/${state}-${theme}-${width}.png`;
            await page.screenshot({ path: image, fullPage: true });
            captures.push({
              state,
              theme,
              width,
              documentStatus: documentResponse?.status(),
              image,
              sha256: await sha256File(image),
              errors,
              decisions,
              additionalCaptures,
              semanticEvidence,
              accessibility: await page.locator("body").ariaSnapshot(),
              overflow: await page.evaluate(() =>
                document.documentElement.scrollWidth > innerWidth
              ),
            });
            assertEquals(
              await page.evaluate(() =>
                document.documentElement.scrollWidth > innerWidth
              ),
              false,
            );
            if (!before && state === "loading") {
              if (width === 1440 && theme === "light") {
                await page.goto(`${origin}/w/home-member/settings/runtimes`);
                releaseLoad?.();
                await page.getByRole("heading", {
                  name: "Runtimes",
                  exact: true,
                }).waitFor();
                assertEquals(
                  await page.getByRole("button", {
                    name: "Approve",
                    exact: true,
                  }).count(),
                  0,
                );
              } else {
                releaseLoad?.();
                await page.getByRole("button", { name: "Approve", exact: true })
                  .waitFor();
              }
            }
            if (!before && state === "error") {
              failLoad = false;
              await page.getByRole("button", {
                name: "Refresh enrollments",
                exact: true,
              }).click();
              await page.getByRole("button", { name: "Approve", exact: true })
                .waitFor();
            }
            if (!before && keyboardDecisions) {
              const enrollments = page.locator(".enrollments");
              const approve = enrollments.getByRole("button", {
                name: "Approve",
                exact: true,
              });
              const approvalText = "Enrollment approved. Binding registered; connection not tested.";
              const conflictText = "Enrollment decision rejected: the Runtime binding has changed.";
              const targetedResult = (text: string, role: "status" | "alert" = "status") =>
                enrollments.getByRole(role).filter({ hasText: text });
              await approve.focus();
              const focusStyle = await approve.evaluate((element) => ({
                width: getComputedStyle(element).outlineWidth,
                style: getComputedStyle(element).outlineStyle,
              }));
              assertEquals(focusStyle, { width: "2px", style: "solid" });
              semanticEvidence.push({ stage: "keyboard-focus", focusStyle });
              await page.keyboard.press("Tab");
              assertEquals(
                await page.locator(":focus").textContent(),
                "Reject",
              );
              await page.keyboard.press("Shift+Tab");
              assertEquals(
                await approve.evaluate((element) =>
                  element === document.activeElement
                ),
                true,
              );
              await page.keyboard.press("Enter");
              const firstResult = targetedResult(approvalText);
              await firstResult.waitFor();
              assert((await firstResult.textContent())?.includes(
                `Runtime build-runtime · Enrollment ${enrollment.enrollment_id}:`,
              ));
              await page.waitForFunction(() =>
                document.querySelector(".enrollments")?.getAttribute("aria-busy") === "false" &&
                document.activeElement?.id === "enrollments-heading"
              );
              await enrollments.getByRole("heading", { name: "Deploy Runtime" }).waitFor();
              await approve.focus();
              await page.keyboard.press("Enter");
              const blockedResult = targetedResult(conflictText, "alert");
              await blockedResult.waitFor();
              const blockedText = await blockedResult.textContent();
              assert(blockedText?.includes(`Runtime deploy-runtime · Enrollment ${nextEnrollment.enrollment_id}:`));
              assert(blockedText?.includes("Refresh enrollments before another decision"));
              assertEquals(await firstResult.count(), 0);
              assertEquals(await page.getByText("PRIVATE decision diagnostic").count(), 0);
              assertEquals(decisions.length, 2);
              assertEquals(await approve.isDisabled(), true);
              await page.waitForFunction(() =>
                document.activeElement?.textContent?.trim() ===
                  "Refresh enrollments"
              );
              semanticEvidence.push({
                stage: "decision-error",
                focus: await page.locator(":focus").textContent(),
                alert: await blockedResult.textContent(),
                actionsDisabled: true,
              });
              await page.keyboard.press("Enter");
              const refreshedResult = targetedResult(conflictText);
              await refreshedResult.waitFor();
              const refreshedText = await refreshedResult.textContent();
              assert(refreshedText?.includes(`Runtime deploy-runtime · Enrollment ${nextEnrollment.enrollment_id}:`));
              assert(!refreshedText?.includes("Refresh enrollments before another decision"));
              assertEquals(await blockedResult.count(), 0);
              assertEquals(await firstResult.count(), 0);
              assertEquals(await approve.isEnabled(), true);
              assertEquals(decisions.length, 2);
              await page.getByRole("button", { name: "Reject", exact: true })
                .click();
              const rejectedResult = targetedResult("Enrollment rejected. No binding was created.");
              await rejectedResult.waitFor();
              assert((await rejectedResult.textContent())?.includes(
                `Runtime deploy-runtime · Enrollment ${nextEnrollment.enrollment_id}:`,
              ));
              assertEquals(await refreshedResult.count(), 0);
              await page.waitForFunction(() =>
                document.querySelector(".enrollments")?.getAttribute("aria-busy") === "false" &&
                document.activeElement?.id === "enrollments-heading"
              );
              semanticEvidence.push({
                stage: "decision-success",
                focus: await page.locator(":focus").textContent(),
                status: await page.getByRole("status").allTextContents(),
              });
              assertEquals(decisions, [
                {
                  path: `/api/w/${workspaceId}/runtime-enrollments/${
                    encodeURIComponent(enrollment.enrollment_id)
                  }/decision`,
                  body: { decision: "approve" },
                },
                {
                  path: `/api/w/${workspaceId}/runtime-enrollments/${
                    encodeURIComponent(nextEnrollment.enrollment_id)
                  }/decision`,
                  body: { decision: "approve" },
                },
                {
                  path: `/api/w/${workspaceId}/runtime-enrollments/${
                    encodeURIComponent(nextEnrollment.enrollment_id)
                  }/decision`,
                  body: { decision: "reject" },
                },
              ]);
            }
            if (
              !before && state === "pending" && width === 390 &&
              theme === "dark"
            ) {
              failDecision = false;
              const unrelated = await moveFocusBeforeReply();
              await page.getByText(
                "Enrollment approved. Binding registered; connection not tested.",
                { exact: true },
              ).waitFor();
              await page.locator('.enrollments[aria-busy="false"]').waitFor();
              assert(await unrelated.evaluate((element) => element === document.activeElement));
              semanticEvidence.push({ stage: "approval-preserved-focus", focus: await unrelated.getAttribute("id") });
              await unrelated.evaluate((element) => element.remove());
              assertEquals(
                await page.getByRole("button", { name: "Approve", exact: true })
                  .count(),
                0,
              );
            }
            if (
              !before && state === "pending" && width === 768 &&
              theme === "dark"
            ) {
              failDecision = false;
              const unrelated = await moveFocusBeforeReply();
              await page.getByRole("alert").filter({
                hasText: "Refresh enrollments before another decision",
              }).waitFor();
              await page.locator('.enrollments[aria-busy="false"]').waitFor();
              assert(await unrelated.evaluate((element) => element === document.activeElement));
              semanticEvidence.push({ stage: "lost-response-preserved-focus", focus: await unrelated.getAttribute("id") });
              await unrelated.evaluate((element) => element.remove());
              assertEquals(
                await page.getByRole("button", { name: "Approve", exact: true })
                  .isDisabled(),
                true,
              );
              await page.getByRole("button", {
                name: "Refresh enrollments",
                exact: true,
              }).click();
              await page.getByRole("status").filter({
                hasText: "The previous decision outcome was not confirmed",
              }).waitFor();
              assertEquals(
                await page.getByRole("button", { name: "Approve", exact: true })
                  .count(),
                0,
              );
            }
            if (
              !before &&
              (state === "long-key" ||
                (state === "pending" &&
                  ((width === 1440 && theme === "light") ||
                    (width === 390 && theme === "dark") ||
                    (width === 768 && theme === "dark"))))
            ) {
              if (state === "long-key") {
                await page.getByText("Submission details", { exact: true })
                  .focus();
                await page.keyboard.press("Enter");
                assertEquals(
                  await page.locator(".enrollment-list details").getAttribute(
                    "open",
                  ),
                  "",
                );
                semanticEvidence.push({
                  stage: "keyboard-disclosure",
                  open: true,
                  focus: await page.locator(":focus").textContent(),
                });
                await page.getByRole("button", { name: "Approve", exact: true })
                  .scrollIntoViewIfNeeded();
                assertEquals(
                  (await page.locator(".enrollment-list dd").allTextContents())
                    .slice(0, 3),
                  [
                    enrollment.intent.public_bundle.identity_id,
                    enrollment.intent.endpoint,
                    enrollment.intent.public_bundle.public_key,
                  ],
                );
              }
              const additionalImage =
                `${output}/${state}-${theme}-${width}-result.png`;
              await page.screenshot({ path: additionalImage, fullPage: true });
              additionalCaptures.push({
                stage: state === "long-key"
                  ? "complete-identity-and-actions"
                  : "decision-result",
                image: additionalImage,
                sha256: await sha256File(additionalImage),
              });
            }
            const expectedStatus = state === "error"
              ? 503
              : state === "forbidden"
              ? 403
              : keyboardDecisions
              ? 409
              : null;
            assertEquals(
              errors.filter((entry) => {
                if (
                  expectedStatus && entry.kind === "http" &&
                  entry.status === expectedStatus &&
                  entry.url?.includes("/runtime-enrollments")
                ) return false;
                if (
                  expectedStatus && entry.kind === "console" &&
                  entry.message?.includes(`status of ${expectedStatus}`)
                ) return false;
                // The client discards the synthetic non-public 403/503 bodies.
                if (
                  (state === "loading" || expectedStatus === 403 || expectedStatus === 503) &&
                  entry.kind === "request" &&
                  entry.message === "net::ERR_ABORTED" &&
                  entry.url?.endsWith("/runtime-enrollments")
                ) return false;
                if (state === "pending" && width === 768 && theme === "dark") {
                  if (
                    entry.kind === "request" &&
                    entry.message === "net::ERR_FAILED" &&
                    entry.url?.endsWith("/decision")
                  ) return false;
                  if (
                    entry.kind === "console" &&
                    entry.message?.includes("net::ERR_FAILED")
                  ) return false;
                }
                return true;
              }),
              [],
            );
          } catch (error) {
            await page.screenshot({
              path: `${output}/failure.png`,
              fullPage: true,
            });
            await Deno.writeTextFile(
              `${output}/failure.json`,
              JSON.stringify(
                {
                  error: String(error),
                  decisions,
                  enrollmentRequests,
                  errors,
                  accessibility: await page.locator("body").ariaSnapshot(),
                },
                null,
                2,
              ),
            );
            throw error;
          } finally {
            releaseLoad?.();
            releaseDecision();
            await page.close();
          }
        }
      }
    }
  } finally {
    await Deno.writeTextFile(
      `${output}/review-context.json`,
      JSON.stringify({ before, syntheticHttp: true, captures }, null, 2),
    );
    await browser?.close();
    await stopOwnedProcesses(processes);
  }
  assert(captures.length === 42);
});
