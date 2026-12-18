/// <reference lib="dom" />
import { assertEquals } from "jsr:@std/assert@1.0.19";
import {
  chromium,
  expect,
  type WebSocketRoute,
} from "npm:playwright@1.59.1/test";
import {
  identityFixture,
  metadataFixture,
} from "../../src/lib/workspace/settings/identity.test-fixtures.ts";
import { authenticatedFixtureResponse } from "../../../../tools/web-ux/browser-tests/authenticated_fixture.ts";

const output = new URL("../../../../target/t1088/", import.meta.url).pathname;
const build = Deno.env.get("T1088_BUILD") ??
  new URL("../../build/", import.meta.url).pathname;
const unknown = "The provisioning result is unknown.";
const denied =
  "Provisioning was denied. This action requires Workspace owner permission.";
const confirmed = "Provisioning confirmed.";
const marker = "SYNTHETIC_PRIVATE_DIAGNOSTIC";

async function waitFor<T>(signal: Promise<T>, label: string): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([
      signal,
      new Promise<never>((_resolve, reject) => {
        timer = setTimeout(
          () => reject(new Error("Timed out waiting for " + label)),
          4000,
        );
      }),
    ]);
  } finally {
    clearTimeout(timer);
  }
}

Deno.test("Workspace Identity signing through the production settings page and synthetic HTTP", async (t) => {
  const before = Deno.args.includes("--before");
  await Deno.mkdir(output, { recursive: true });
  const server = Deno.serve(
    { hostname: "127.0.0.1", port: 0, onListen() {} },
    async (request) => {
      const path = new URL(request.url).pathname;
      if (
        request.method !== "GET" || path.startsWith("/api/")
      ) return new Response(null, { status: 404 });
      const asset = /^\/_app\/[a-z0-9_./-]+$/i.test(path) &&
        !path.includes("..");
      const type = path.endsWith(".js")
        ? "text/javascript"
        : path.endsWith(".css")
        ? "text/css"
        : "text/html";
      return new Response(
        await Deno.readFile(`${build}${asset ? path.slice(1) : "index.html"}`),
        {
          headers: { "content-type": type },
        },
      );
    },
  );
  const origin = `http://127.0.0.1:${server.addr.port}`;
  let browser: Awaited<ReturnType<typeof chromium.launch>> | undefined;
  try {
    browser = await chromium.launch({
      executablePath: Deno.env.get("CHROME"),
      timeout: 5000,
    });
    for (
      const scenario of [
        "normal",
        "denied",
        "lost",
        "malformed",
        "wrong-target",
        "revoked",
        "read-recovery",
        "pending-after-loss",
        "late-read",
        "late-post",
        "non-owner",
        "reconnect-denied-get",
        "reconnect-denied-post",
        "reconnect-owner-demoted",
        "reconnect-runtime-only-demoted",
        "reconnect-unavailable",
        "layout-owner-demoted",
        "preflight-owner-denied",
        "preflight-unavailable",
        "preflight-blocked",
        "deletion-start-denied",
        "deletion-start-conflict",
        "deletion-start-unavailable",
        "deletion-status-denied",
        "deletion-replay-denied",
        "auth-changed-get",
        "auth-changed-post",
        "auth-changed-visible",
        "auth-changed-metadata",
        "metadata-get-denied",
        "metadata-put-denied",
        "metadata-put-unavailable",
        "metadata-put-conflict",
      ] as const
    ) {
      if (before && scenario !== "lost" && scenario !== "normal") continue;
      await t.step(scenario, async () => {
        const mobile = scenario === "lost" || scenario === "read-recovery";
        const reconnect = scenario.startsWith("reconnect-");
        const reconnectPost = scenario === "reconnect-denied-post";
        const reconnectDenial = scenario === "reconnect-denied-get" ||
          reconnectPost;
        const layoutDemotion = scenario === "layout-owner-demoted";
        const preflight = scenario.startsWith("preflight-");
        const deletionStart = scenario.startsWith("deletion-");
        const preflightDenied = scenario === "preflight-owner-denied";
        const deletionOwnerDenied = preflightDenied ||
          scenario === "deletion-start-denied";
        const deletionResources = {
          workers: 0,
          workdirs: 0,
          repositories: 0,
          runtime_bindings: 0,
          secrets: 0,
          artifacts: 0,
        };
        const deletionPosts: string[] = [];
        let deletionReads = 0;
        let deletionStatusReads = 0;
        let deletionOperationId: string | undefined;
        const authChanged = scenario.startsWith("auth-changed-");
        const authChangedPost = scenario === "auth-changed-post";
        const authChangedGet = scenario === "auth-changed-get";
        const authChangedMetadata = scenario === "auth-changed-metadata";
        const metadataCheck = scenario.startsWith("metadata-");
        const metadataGetDenied = scenario === "metadata-get-denied";
        const ownerDenied = deletionOwnerDenied || metadataGetDenied ||
          scenario === "metadata-put-denied";
        let metadataReads = 0;
        const ownerDemoted = scenario === "reconnect-owner-demoted" ||
          layoutDemotion;
        const context = await browser!.newContext({
          viewport: {
            width: mobile
              ? 390
              : reconnect || scenario === "normal"
              ? 1440
              : 768,
            height: 900,
          },
          colorScheme: mobile ? "dark" : "light",
          serviceWorkers: "block",
        });
        const late = Promise.withResolvers<void>();
        const delayedRequest = Promise.withResolvers<void>();
        const metadataStarted = Promise.withResolvers<void>();
        const repositoryStarted = Promise.withResolvers<void>();
        const releaseRepository = Promise.withResolvers<void>();
        const socket = Promise.withResolvers<WebSocketRoute>();
        const reconnected = Promise.withResolvers<void>();
        let rechecking = false;
        const page = await context.newPage();
        page.setDefaultTimeout(4000);
        const checks = expect.configure({ timeout: 4000 });
        const writes: string[] = [];
        const reads: string[] = [];
        const pageErrors: string[] = [];
        page.on("pageerror", (error) => pageErrors.push(error.name));
        let active = false;
        let posted = false;
        let recoveringReads = 0;
        let whoamiReads = 0;
        try {
          await page.routeWebSocket("**/api/w/**/protocol/ws", (route) => {
            if (rechecking) reconnected.resolve();
            else socket.resolve(route);
          });
          await page.route("**/*", async (route) => {
            const request = route.request();
            const url = new URL(request.url());
            if (url.origin !== origin) return route.abort();
            const pathname = url.pathname;
            if (!pathname.startsWith("/api/")) return route.continue();
            const [, id, path] = pathname.match(
              /^\/api\/w\/(fixture-[ab]|fixture-member)(\/.*)$/,
            ) ?? [];
            const method = request.method();
            if (
              deletionStart &&
              pathname === "/api/workspaces/fixture-a/deletion" &&
              method === "POST"
            ) {
              const body = request.postData() ?? "";
              deletionPosts.push(body);
              deletionOperationId = request.postDataJSON().operation_id;
              if (scenario === "deletion-status-denied") {
                return route.fulfill({
                  json: {
                    operation_id: deletionOperationId,
                    workspace_id: "fixture-a",
                    display_name: "fixture-a",
                    state: "queued",
                    resources: deletionResources,
                    child_operation_ids: [],
                    blockers: [],
                    failure_category: null,
                    created_at: "2026-01-01T00:00:00Z",
                    updated_at: "2026-01-01T00:00:00Z",
                    completed_at: null,
                  },
                });
              }
              const status = scenario === "deletion-start-denied" ||
                  deletionPosts.length === 2
                ? 403
                : scenario === "deletion-start-unavailable"
                ? 503
                : 409;
              return route.fulfill({
                status,
                json: {
                  error: status === 403
                    ? "Forbidden"
                    : status === 409
                    ? "Conflict"
                    : "Service Unavailable",
                  message: marker,
                  diagnostics: [],
                },
              });
            }
            if (
              deletionStart && deletionOperationId &&
              pathname === "/api/workspace-deletions/" + deletionOperationId &&
              method === "GET"
            ) {
              deletionStatusReads++;
              return route.fulfill({
                status: 403,
                json: { error: "Forbidden", message: marker, diagnostics: [] },
              });
            }
            if (
              pathname === "/api/workspaces/fixture-a/deletion" &&
              method === "GET" && (preflight || deletionStart)
            ) {
              deletionReads++;
              if (preflight && scenario !== "preflight-blocked") {
                return route.fulfill({
                  status: preflightDenied ? 403 : 503,
                  json: {
                    error: preflightDenied
                      ? "Forbidden"
                      : "Service Unavailable",
                    message: marker,
                    diagnostics: [],
                  },
                });
              }
              return route.fulfill({
                json: {
                  workspace_id: "fixture-a",
                  display_name: "fixture-a",
                  expected_workspace_updated_at: "2026-01-01T00:00:00Z",
                  can_delete: deletionStart,
                  resources: deletionResources,
                  blockers: deletionStart ? [] : [{
                    kind: "last_accessible_workspace",
                    resource_kind: null,
                    resource_key: null,
                    message: "This is the last accessible Workspace.",
                  }],
                },
              });
            }
            if (
              method === "PUT" && layoutDemotion && id === "fixture-a" &&
              path === "/settings"
            ) {
              writes.push("PUT fixture-a/settings");
              rechecking = true;
              return route.fulfill({
                json: {
                  workspace: {
                    ...metadataFixture(id),
                    display_name: "Renamed fixture",
                  },
                  diagnostics: [],
                },
              });
            }
            if (
              id === "fixture-a" && path === "/settings" && method === "PUT" &&
              (metadataCheck || authChangedMetadata)
            ) {
              writes.push("PUT fixture-a/settings");
              if (authChangedMetadata) {
                metadataStarted.resolve();
                await late.promise;
              }
              const status = scenario === "metadata-put-unavailable"
                ? 503
                : scenario === "metadata-put-conflict"
                ? 409
                : 403;
              return route.fulfill({
                status,
                json: {
                  error: status === 503
                    ? "Service Unavailable"
                    : status === 409
                    ? "Conflict"
                    : "Forbidden",
                  message: marker,
                  diagnostics: [],
                },
              });
            }
            if (method !== "GET") {
              writes.push(`${method} ${id}${path}`);
              if (
                method !== "POST" ||
                path !== "/settings/signing-identity/provision" ||
                id !== (scenario === "late-read" ? "fixture-b" : "fixture-a") ||
                posted || request.postData() !== null
              ) {
                return route.abort();
              }
              posted = true;
              if (
                scenario === "late-post" || reconnectPost || authChangedPost
              ) {
                delayedRequest.resolve();
                await late.promise;
              }
              if (scenario === "denied") {
                return route.fulfill({
                  status: 403,
                  json: {
                    error: "Forbidden",
                    message: marker,
                    diagnostics: [],
                  },
                });
              }
              active = scenario !== "pending-after-loss";
              if (
                (reconnect && !reconnectPost) || layoutDemotion ||
                authChangedGet || preflight || deletionStart || metadataCheck ||
                ["lost", "revoked", "read-recovery", "pending-after-loss"]
                  .includes(scenario)
              ) return route.abort();
              if (scenario === "malformed") {
                return route.fulfill({
                  contentType: "application/json",
                  body: `{"${marker}":`,
                });
              }
              return route.fulfill({
                json: identityFixture(
                  scenario === "wrong-target" ? "fixture-foreign" : id,
                ),
              });
            }
            const auth = authenticatedFixtureResponse(
              new Request(request.url()),
            );
            if (auth) {
              if (pathname === "/api/auth/whoami") whoamiReads++;
              return route.fulfill({ json: await auth.json() });
            }
            if (pathname === "/api/workspaces") {
              return route.fulfill({ json: [] });
            }
            if (path === "/workspace") {
              if (
                rechecking &&
                (reconnectDenial || scenario === "reconnect-unavailable")
              ) {
                return route.fulfill({
                  status: reconnectDenial ? 403 : 503,
                  body: marker,
                });
              }
              return route.fulfill({
                json: {
                  workspace_id: id,
                  display_name: id,
                  record_authority: "fixture",
                  schema_version: 1,
                  auth: {
                    Passkey: { public_urls: [origin], cookie_name: "fixture" },
                  },
                  permissions: {
                    manage_runtimes: !rechecking ||
                      scenario !== "reconnect-runtime-only-demoted",
                    manage_repositories: false,
                    manage_secrets: false,
                    delete_workspace: id !== "fixture-member" &&
                      !(rechecking && ownerDemoted),
                    delete_subjects: false,
                  },
                  extension_points: {
                    store: "fixture",
                    ...Object.fromEntries(
                      [
                        "event_stream",
                        "host_worker_bridge",
                        "companion_console",
                      ].map(
                        (
                          key,
                        ) => [key, {
                          status: "ready",
                          note: "fixture",
                          diagnostics: [],
                        }],
                      ),
                    ),
                  },
                },
              });
            }
            if (path === "/repositories") {
              if (rechecking && layoutDemotion) {
                repositoryStarted.resolve();
                await releaseRepository.promise;
              }
              return route.fulfill({
                json: {
                  workspace_id: id,
                  items: [],
                  source: "fixture",
                  diagnostics: [],
                },
              });
            }
            if (path === "/settings") {
              metadataReads++;
              if (metadataGetDenied && id === "fixture-a") {
                return route.fulfill({
                  status: metadataReads === 1 ? 503 : 403,
                  json: {
                    error: metadataReads === 1
                      ? "Service Unavailable"
                      : "Forbidden",
                    message: marker,
                    diagnostics: [],
                  },
                });
              }
              return route.fulfill({
                json: { ...metadataFixture(id), display_name: id },
              });
            }
            if (path === "/settings/signing-identity") {
              reads.push(id);
              if (scenario === "late-read" && id === "fixture-a") {
                delayedRequest.resolve();
                await late.promise;
                return route.fulfill({ json: identityFixture(id, true) });
              }
              if (
                posted &&
                (reconnect || layoutDemotion || authChangedGet || preflight ||
                  deletionStart || metadataCheck)
              ) {
                delayedRequest.resolve();
                await late.promise;
              }
              if (posted && scenario === "revoked") {
                return route.fulfill({ status: 403, body: marker });
              }
              if (
                posted && scenario === "read-recovery" &&
                recoveringReads++ === 0
              ) {
                return route.fulfill({ status: 503, body: marker });
              }
              return route.fulfill({
                json: identityFixture(id, !active || scenario === "late-post"),
              });
            }
            return route.fulfill({ status: 404 });
          });
          const section = page.getByRole("region", { name: "Public identity" });
          const provision = section.getByRole("button", {
            name: "Provision identity",
            exact: true,
          });
          const retry = section.getByRole("button", {
            name: "Retry identity",
            exact: true,
          });
          const pending = section.getByText("Not provisioned", { exact: true });
          const activeText = section.getByText("Active", { exact: true });
          const outcome = section.getByText(unknown, { exact: true });
          const copy = section.getByRole("button", { name: "Copy bundle" });
          const initial = scenario === "non-owner"
            ? "fixture-member"
            : "fixture-a";
          await page.goto(`${origin}/w/${initial}/settings`);
          await checks(
            page.getByRole("heading", { name: "Workspace Identity" }),
          ).toBeVisible();
          async function switchTo(id: string) {
            await page.evaluate((href) => {
              document.body.dataset.testSpa = "same-document";
              const link = document.createElement("a");
              link.href = href;
              link.textContent = "Switch fixture Workspace";
              document.querySelector("main")!.prepend(link);
            }, `/w/${id}/settings`);
            await page.getByRole("link", { name: "Switch fixture Workspace" })
              .click();
            await checks(page.locator(".saved-name")).toHaveText(id);
            await checks(page.locator("body")).toHaveAttribute(
              "data-test-spa",
              "same-document",
            );
          }
          if (scenario === "non-owner") {
            await checks(page.locator(".saved-name")).toHaveText(initial);
            await checks(section).toHaveCount(0);
            assertEquals(reads, []);
            assertEquals(writes, []);
            return;
          }
          if (scenario === "late-read") {
            await waitFor(delayedRequest.promise, scenario + " request start");
            await checks(provision).toHaveCount(0);
            await switchTo("fixture-b");
          }
          await checks(pending).toBeVisible();
          const storageKeys = () =>
            page.evaluate(
              () => [
                Object.keys(sessionStorage),
                Object.keys(localStorage).filter((key) =>
                  key !== "yoi.browser-auth-generation"
                ),
              ],
            );
          const priorStorage = await storageKeys();
          await provision.click();
          if (authChanged) {
            if (authChangedGet) {
              await checks(outcome).toBeVisible();
              await retry.click();
            }
            if (authChangedGet || authChangedPost) {
              await waitFor(
                delayedRequest.promise,
                scenario + " request start",
              );
            } else {
              await checks(activeText).toBeVisible();
              await checks(copy).toBeFocused();
            }
            if (authChangedMetadata) {
              await page.getByRole("button", { name: "Edit name" }).click();
              await page.getByLabel("New display name").fill("Renamed fixture");
              await page.getByRole("button", { name: "Save name" }).click();
              await waitFor(
                metadataStarted.promise,
                "old authentication metadata PUT",
              );
            }
            const priorWhoamiReads = whoamiReads;
            await page.evaluate(() => {
              window.addEventListener("yoi:clear-auth-return", () => {
                document.body.dataset.observedLogout = "yes";
              }, { once: true });
            });
            const tab = await context.newPage();
            try {
              // Same-origin blank document so this test emits a notification, not a logout request.
              await tab.route(
                origin + "/fixture-tab",
                (route) =>
                  route.fulfill({
                    contentType: "text/html",
                    body: "<!doctype html>",
                  }),
              );
              await tab.goto(origin + "/fixture-tab", { timeout: 4000 });
              await tab.evaluate(() =>
                localStorage.setItem(
                  "yoi.browser-auth-generation",
                  JSON.stringify({ id: "fixture", reason: "logout" }),
                )
              );
              await checks(page.locator("body")).toHaveAttribute(
                "data-observed-logout",
                "yes",
              );
            } finally {
              await tab.close();
            }
            const unverified = section.getByText(
              "Workspace owner access is not verified.",
              { exact: true },
            );
            await checks(unverified).toBeVisible();
            if (authChangedGet || authChangedPost) {
              const reply = page.waitForResponse((r) =>
                r.url().endsWith(
                  authChangedGet
                    ? "/signing-identity"
                    : "/signing-identity/provision",
                )
              );
              late.resolve();
              await (await reply).finished();
              await waitFor(
                page.evaluate(() =>
                  new Promise<void>((resolve) =>
                    requestAnimationFrame(() =>
                      requestAnimationFrame(() => resolve())
                    )
                  )
                ),
                "late session reply render",
              );
            }
            if (authChangedMetadata) {
              late.resolve();
              await checks(
                page.getByRole("region", { name: "Display name" }).getByRole(
                  "alert",
                ),
              ).toBeVisible();
              await checks(section.getByRole("alert")).toHaveCount(0);
            }
            await checks(unverified).toBeVisible();
            for (
              const element of [
                activeText,
                copy,
                provision,
                retry,
                outcome,
                section.getByText(confirmed, { exact: true }),
              ]
            ) {
              await checks(element).toHaveCount(0);
            }
            assertEquals(whoamiReads, priorWhoamiReads);
            if (authChangedGet) {
              await page.screenshot({ path: output + "auth-unverified.png" });
            }
          } else if (preflight || deletionStart || metadataCheck) {
            await checks(outcome).toBeVisible();
            await retry.click();
            await waitFor(
              delayedRequest.promise,
              "held Identity recovery read",
            );
            if (metadataCheck) {
              const name = page.getByRole("region", { name: "Display name" });
              if (metadataGetDenied) {
                await name.getByRole("button", { name: "Retry name" }).click();
                await checks(name.getByRole("alert")).toContainText("403");
              } else {
                await name.getByRole("button", { name: "Edit name" }).click();
                await name.getByLabel("New display name").fill(
                  "Renamed fixture",
                );
                await name.getByRole("button", { name: "Save name" }).click();
                await checks(name.getByRole("alert")).toContainText(
                  scenario === "metadata-put-denied"
                    ? "403"
                    : scenario === "metadata-put-unavailable"
                    ? "503"
                    : "409",
                );
              }
              assertEquals(metadataReads, metadataGetDenied ? 2 : 1);
            } else {
              await page.getByText("Delete Workspace", { exact: true }).click();
              await page.getByRole("button", { name: "Review deletion impact" })
                .click();
            }
            if (deletionStart) {
              await page.getByLabel("Type fixture-a to confirm").fill(
                "fixture-a",
              );
              await page.getByRole("button", {
                name: "Delete Workspace",
                exact: true,
              }).click();
              const retryDeletion = page.getByRole("button", {
                name: "Retry deletion",
                exact: true,
              });
              await checks(retryDeletion).toBeEnabled();
              if (scenario === "deletion-replay-denied") {
                await retryDeletion.click();
                await checks(retryDeletion).toBeEnabled();
                assertEquals(deletionPosts[1], deletionPosts[0]);
              }
              assertEquals(
                deletionPosts.length,
                scenario === "deletion-replay-denied" ? 2 : 1,
              );
              assertEquals(
                deletionStatusReads,
                scenario === "deletion-status-denied" ? 1 : 0,
              );
              const request = JSON.parse(deletionPosts[0]);
              assertEquals(request.confirmation, "fixture-a");
              assertEquals(
                request.expected_workspace_updated_at,
                "2026-01-01T00:00:00Z",
              );
            } else if (preflight) {
              const deletionResult = scenario === "preflight-blocked"
                ? page.getByText("This is the last accessible Workspace.", {
                  exact: true,
                })
                : page.getByRole("button", { name: "Retry deletion check" });
              await checks(deletionResult).toBeVisible();
            }
            assertEquals(deletionReads, metadataCheck ? 0 : 1);
            const inaccessible = section.getByText(
              "Public identity is not accessible.",
              { exact: true },
            );
            const response = page.waitForResponse((reply) =>
              reply.url().endsWith("/signing-identity")
            );
            late.resolve();
            await (await response).finished();
            if (ownerDenied) {
              // Let the held response reach the render/focus boundary before
              // asserting absence; a check against a still-pending read can pass.
              await waitFor(
                page.evaluate(() =>
                  new Promise<void>((resolve) =>
                    requestAnimationFrame(() =>
                      requestAnimationFrame(() => resolve())
                    )
                  )
                ),
                "render after owner denial and delayed Identity response",
              );
              await page.screenshot({
                path: output +
                  (metadataCheck
                    ? scenario + ".png"
                    : preflightDenied
                    ? "preflight-denied.png"
                    : "deletion-start-denied.png"),
              });
              await checks(inaccessible).toBeVisible();
              for (
                const element of [activeText, copy, provision, retry, outcome]
              ) {
                await checks(element).toHaveCount(0);
              }
            } else {
              await checks(activeText).toBeVisible();
              await checks(outcome).toBeVisible();
              await checks(copy).toBeFocused();
              await checks(inaccessible).toHaveCount(0);
            }
          } else if (layoutDemotion) {
            await checks(outcome).toBeVisible();
            await retry.click();
            await waitFor(delayedRequest.promise, "held Identity read");
            await page.getByRole("button", { name: "Edit name" }).click();
            await page.getByLabel("New display name").fill("Renamed fixture");
            const [workspace] = await Promise.all([
              page.waitForResponse((reply) =>
                reply.url().endsWith("/api/w/fixture-a/workspace")
              ),
              page.getByRole("button", { name: "Save name" }).click(),
            ]);
            assertEquals(
              (await workspace.json()).permissions.delete_workspace,
              false,
            );
            await waitFor(
              repositoryStarted.promise,
              "held repositories refresh",
            );
            await checks(page.locator(".deferred-refresh")).toBeVisible();
            const inaccessible = section.getByText(
              "Public identity is not accessible.",
              { exact: true },
            );
            await checks(inaccessible).toBeVisible();
            const response = page.waitForResponse((reply) =>
              reply.url().endsWith("/signing-identity")
            );
            late.resolve();
            await (await response).finished();
            await waitFor(
              page.evaluate(() =>
                new Promise<void>((resolve) =>
                  requestAnimationFrame(() =>
                    requestAnimationFrame(() => resolve())
                  )
                )
              ),
              "late reply render",
            );
            // The combined layout data is still unresolved at this assertion.
            await checks(page.locator(".deferred-refresh")).toBeVisible();
            await checks(inaccessible).toBeVisible();
            await checks(copy).toHaveCount(0);
            await checks(activeText).toHaveCount(0);
            await checks(provision).toHaveCount(0);
            await checks(retry).toHaveCount(0);
            await page.screenshot({ path: output + "layout-denied.png" });
            releaseRepository.resolve();
            await checks(section).toHaveCount(0);
          } else if (reconnect) {
            if (!reconnectPost) {
              await checks(outcome).toBeVisible();
              await retry.click();
            }
            await waitFor(delayedRequest.promise, scenario + " request start");
            const connection = await waitFor(
              socket.promise,
              "settings Workspace socket",
            );
            rechecking = true;
            const observed = page.waitForResponse((reply) =>
              reply.url().endsWith("/api/w/fixture-a/workspace")
            );
            await connection.close();
            assertEquals(
              (await observed).status(),
              reconnectDenial
                ? 403
                : scenario === "reconnect-unavailable"
                ? 503
                : 200,
            );
            const accessLost = reconnectDenial || ownerDemoted;
            if (accessLost) {
              await checks(
                section.getByText("Public identity is not accessible.", {
                  exact: true,
                }),
              ).toBeVisible();
            } else {
              await waitFor(reconnected.promise, "Workspace socket reconnect");
            }
            const response = page.waitForResponse((reply) =>
              reply.url().endsWith(
                reconnectPost
                  ? "/signing-identity/provision"
                  : "/signing-identity",
              )
            );
            late.resolve();
            await (await response).finished();
            if (accessLost) {
              await checks(
                section.getByText("Public identity is not accessible.", {
                  exact: true,
                }),
              ).toBeVisible();
              await checks(outcome).toHaveCount(0);
              await checks(section.getByText(confirmed, { exact: true }))
                .toHaveCount(0);
              await checks(copy).toHaveCount(0);
              await checks(activeText).toHaveCount(0);
              await checks(provision).toHaveCount(0);
              await checks(retry).toHaveCount(0);
              if (scenario === "reconnect-denied-get") {
                await page.screenshot({
                  path: output + "reconnect-denied.png",
                });
              }
            } else {
              await checks(activeText).toBeVisible();
              await checks(outcome).toBeVisible();
              await checks(copy).toBeFocused();
            }
          } else if (scenario === "late-post") {
            await waitFor(delayedRequest.promise, scenario + " request start");
            await switchTo("fixture-b");
            await checks(pending).toBeVisible();
            const response = page.waitForResponse((r) =>
              r.request().method() === "POST"
            );
            late.resolve();
            await (await response).finished();
            await checks(pending).toBeVisible();
            await checks(copy).toHaveCount(0);
            await checks(section.getByText(confirmed)).toHaveCount(0);
          } else if (scenario === "normal" || scenario === "late-read") {
            await checks(copy).toBeFocused();
            await checks(activeText).toBeVisible();
            if (!before) {
              await checks(section.getByText(confirmed, { exact: true }))
                .toBeVisible();
            }
            if (scenario === "late-read") {
              const response = page.waitForResponse((r) =>
                r.url().includes("/fixture-a/settings/signing-identity")
              );
              late.resolve();
              await (await response).finished();
              await checks(activeText).toBeVisible();
              await checks(pending).toHaveCount(0);
            }
          } else if (before) {
            await checks(section.getByRole("alert")).toBeVisible();
            await checks(pending).toBeVisible();
            await checks(provision).toBeEnabled();
            await checks(retry).toHaveCount(0);
          } else {
            await checks(
              section.getByText(scenario === "denied" ? denied : unknown, {
                exact: true,
              }),
            ).toBeVisible();
            await checks(pending).toHaveCount(0);
            await checks(copy).toHaveCount(0);
            await checks(provision).toHaveCount(0);
            assertEquals(reads, [initial]);
            await checks(retry).toBeFocused();
            if (scenario === "lost") {
              await page.screenshot({ path: `${output}lost-after.png` });
            }
            await retry.click();
            if (scenario === "revoked") {
              await checks(
                section.getByText("Public identity is not accessible.", {
                  exact: true,
                }),
              ).toBeVisible();
              await checks(activeText).toHaveCount(0);
              await checks(pending).toHaveCount(0);
              await checks(copy).toHaveCount(0);
            } else {
              if (scenario === "read-recovery") {
                await checks(
                  section.getByText("Public identity could not be read.", {
                    exact: true,
                  }),
                ).toBeVisible();
                await checks(outcome).toBeVisible();
                await retry.click();
              }
              if (scenario === "denied" || scenario === "pending-after-loss") {
                await checks(pending).toBeVisible();
                if (scenario === "pending-after-loss") {
                  await checks(provision).toHaveCount(0);
                }
              } else {
                await checks(activeText).toBeVisible();
                await checks(copy).toBeFocused();
              }
              await checks(
                section.getByText(scenario === "denied" ? denied : unknown, {
                  exact: true,
                }),
              ).toBeVisible();
            }
          }
          await checks(page.locator("main")).not.toContainText(marker);
          assertEquals(pageErrors, []);
          const postId = scenario === "late-read" ? "fixture-b" : "fixture-a";
          assertEquals(writes, [
            `POST ${postId}/settings/signing-identity/provision`,
            ...(layoutDemotion || authChangedMetadata ||
                (metadataCheck && !metadataGetDenied)
              ? ["PUT fixture-a/settings"]
              : []),
          ]);
          const expected = scenario === "late-read" || scenario === "late-post"
            ? ["fixture-a", "fixture-b"]
            : before || scenario === "normal" || reconnectPost ||
                (authChanged && !authChangedGet)
            ? [initial]
            : scenario === "read-recovery"
            ? [initial, initial, initial]
            : [initial, initial];
          assertEquals(reads, expected);
          assertEquals(
            await storageKeys(),
            deletionStart
              ? [
                [...priorStorage[0], "yoi:workspace-deletion:fixture-a"],
                priorStorage[1],
              ]
              : priorStorage,
          );
          if (scenario === "lost" && before) {
            await page.screenshot({ path: `${output}lost-before.png` });
          }
          if (scenario === "normal" || (!before && scenario === "lost")) {
            await page.screenshot({
              path: `${output}${scenario}-${before ? "before" : "result"}.png`,
            });
          }
        } finally {
          releaseRepository.resolve();
          late.resolve();
          await context.close();
        }
      });
    }
  } finally {
    await browser?.close();
    await server.shutdown();
  }
});
