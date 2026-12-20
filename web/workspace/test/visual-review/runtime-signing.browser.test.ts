/// <reference lib="dom" />
import { assert, assertEquals } from "jsr:@std/assert@1.0.19";
import { chromium, type WebSocketRoute } from "npm:playwright@1.59.1";
import { identityFixture } from "../../src/lib/workspace/settings/identity.test-fixtures.ts";
import { authenticatedFixtureResponse } from "../../../../tools/web-ux/browser-tests/authenticated_fixture.ts";

const output = new URL("../../../../target/t1081/", import.meta.url).pathname;
const build = Deno.env.get("T1081_BUILD") ?? new URL("../../build/", import.meta.url).pathname;
const signingPath = "/api/w/signing-a/settings/signing-identity";
const basePath = "/w/signing-a/settings/runtimes";
const success = "Workspace identity provisioned.";
const unknown = "Workspace identity provisioning outcome is unknown";
const refreshFailed = "Runtime settings could not be refreshed";
const denied = "Workspace identity provisioning was denied";
const enrollmentDecision = "/api/w/signing-a/runtime-enrollments/synthetic-enrollment/decision";

Deno.test("Runtime signing results in the production Web shell (synthetic HTTP only)", async () => {
  const before = Deno.args.includes("--before");
  await Deno.mkdir(output, { recursive: true });
  const releaseStaleGet = Promise.withResolvers<void>();
  const dropPostBody = Promise.withResolvers<void>();
  const streamed: string[] = [];
  const server = Deno.serve({ hostname: "127.0.0.1", port: 0, onListen() {} }, async (request) => {
    const path = new URL(request.url).pathname;
    // Only the lost-during-read scenario passes these two requests to the loopback server.
    const staleGet = request.method === "GET" && path === signingPath;
    if (staleGet || (request.method === "POST" && path === `${signingPath}/provision`)) {
      streamed.push(request.method);
      const body = new TextEncoder().encode(JSON.stringify(identityFixture("signing-a", staleGet)));
      return new Response(new ReadableStream<Uint8Array>({
        async start(controller) {
          controller.enqueue(body.subarray(0, -1));
          if (staleGet) {
            await releaseStaleGet.promise;
            controller.enqueue(body.subarray(-1));
            controller.close();
          } else {
            await dropPostBody.promise;
            controller.error(new Error("synthetic POST response interrupted"));
          }
        },
      }), { headers: { "content-type": "application/json" } });
    }
    if (request.method !== "GET" || path.startsWith("/api/")) {
      return new Response(null, { status: 404 });
    }
    const mime = path.endsWith(".js")
      ? "text/javascript"
      : path.endsWith(".css")
      ? "text/css"
      : "text/html";
    const file = /^\/_app\/[a-z0-9_./-]+$/i.test(path) && !path.includes("..")
      ? path
      : "/index.html";
    return new Response(await Deno.readFile(`${build}${file.slice(1)}`), {
      headers: { "content-type": mime },
    });
  });
  const origin = `http://127.0.0.1:${server.addr.port}`;
  let browser: Awaited<ReturnType<typeof chromium.launch>> | undefined;
  try {
    browser = await chromium.launch({ executablePath: Deno.env.get("CHROME"), timeout: 5000 });
    for (
      const [scenario, width, colorScheme] of [
        ["normal", 1440, "light"],
        ["refresh", 390, "dark"],
        ["lost", 768, "light"],
        ["denied", 768, "dark"],
        ["switch", 1440, "dark"],
        ["navigation", 768, "light"],
        ["revoked", 390, "light"],
        ["identity-denied", 390, "dark"],
        ["unverified", 390, "dark"],
        ["redirect-get", 768, "light"],
        ["redirect-post", 768, "dark"],
        ["parent-fault", 1440, "light"],
        ["runtime-denied-first", 390, "dark"],
        ["pending-read", 768, "light"],
        ["reconnect-denied", 1440, "dark"],
        ["duplicate-state", 768, "light"],
        ["duplicate-target", 390, "dark"],
        ["reconnect-demoted", 1440, "dark"],
        ["reconnect-unavailable", 768, "light"],
        ["denied-during-read", 768, "dark"],
        ["lost-during-read", 768, "light"],
      ] as const
    ) {
      if (
        before &&
        [
          "redirect-get",
          "redirect-post",
          "parent-fault",
          "runtime-denied-first",
          "pending-read",
          "reconnect-denied",
          "duplicate-state",
          "duplicate-target",
          "reconnect-demoted",
          "reconnect-unavailable",
          "denied-during-read",
          "lost-during-read",
        ]
          .includes(scenario)
      ) continue;
      const context = await browser.newContext({
        viewport: { width, height: 900 },
        colorScheme,
        serviceWorkers: "block",
      });
      context.setDefaultTimeout(4500);
      const page = await context.newPage();
      const writes: string[] = [];
      const errors: string[] = [];
      const reads: string[] = [];
      page.on("pageerror", (error) => errors.push(error.name));
      let provisioned = false;
      let posted = false;
      let recovered = false;
      const post = Promise.withResolvers<void>();
      const refresh = Promise.withResolvers<void>();
      const refreshStarted = Promise.withResolvers<void>();
      const socket = Promise.withResolvers<WebSocketRoute>();
      const reopened = Promise.withResolvers<void>();
      let reconnecting = false;
      const canRejectEnrollment = scenario === "denied-during-read" || scenario === "lost-during-read";
      let decidedEnrollment = false;
      const enrollment = {
        enrollment_id: "synthetic-enrollment",
        intent: {
          requested_at: "2026-09-01T12:00:00Z",
          workspace_id: "signing-a",
          workspace_key_id: "fixture-workspace-key",
          public_bundle: {
            identity_id: "fixture-runtime",
            public_key: "yoi-ed25519-pub:v1:" + "AQ".repeat(21) + "A",
          },
          endpoint: "https://runtime.example.test",
          display_name: "Synthetic enrollment",
        },
        state: "pending",
        binding_current: false,
      };
      try {
        await page.routeWebSocket(
          "**/api/w/signing-a/protocol/ws",
          (route) => {
            if (reconnecting) reopened.resolve();
            else socket.resolve(route);
          },
        );
        await page.route("**/*", async (route) => {
          const request = route.request();
          const url = new URL(request.url());
          if (url.origin !== origin) return route.abort();
          if (!url.pathname.startsWith("/api/")) return route.continue();
          const method = request.method();
          const pathname = url.pathname;
          const match = pathname.match(/^\/api\/w\/(signing-[ab])(\/.*)$/);
          const [, workspaceId, path] = match ?? [];
          if (method !== "GET") {
            writes.push(`${method} ${pathname}`);
            if (canRejectEnrollment && method === "POST" && pathname === enrollmentDecision) {
              decidedEnrollment = true;
              return route.fulfill({ json: { ...enrollment, state: "rejected" } });
            }
            if (
              method !== "POST" || workspaceId !== "signing-a" ||
              pathname !== `${signingPath}/provision` || posted ||
              request.postData() !== null
            ) return route.abort();
            posted = true;
            if (
              scenario === "switch" || scenario === "navigation" ||
              scenario === "denied-during-read"
            ) await post.promise;
            if (scenario === "denied" || scenario === "denied-during-read") {
              return route.fulfill({
                status: 403,
                json: { error: "Forbidden", message: "BODY_MUST_NOT_RENDER", diagnostics: [] },
              });
            }
            if (scenario === "unverified") {
              return route.fulfill({ status: 403, body: "BODY_MUST_NOT_RENDER" });
            }
            provisioned = true;
            if (scenario === "lost-during-read") return route.continue();
            if (scenario === "redirect-get" || scenario === "redirect-post") {
              return route.fulfill({
                status: scenario === "redirect-get" ? 303 : 307,
                headers: {
                  location: scenario === "redirect-get"
                    ? "/api/w/signing-a/settings/signing-identity"
                    : "/api/w/signing-a/synthetic-redirect-destination",
                },
              });
            }
            if (scenario === "lost") return route.abort();
            if (scenario === "duplicate-state" || scenario === "duplicate-target") {
              const normal = JSON.stringify(identityFixture(workspaceId));
              const body = scenario === "duplicate-state"
                ? normal.replace(
                  '"state":"active"',
                  '"state":"pending_provisioning","state":"active"',
                )
                : normal.replace(
                  '"workspace_id":"signing-a"',
                  '"workspace_id":"signing-b","workspace_id":"signing-a"',
                );
              return route.fulfill({ contentType: "application/json", body });
            }
            return route.fulfill({ json: identityFixture(workspaceId) });
          }
          const auth = authenticatedFixtureResponse(new Request(request.url()));
          if (auth) return route.fulfill({ json: await auth.json() });
          if (pathname === "/api/workspaces") return route.fulfill({ json: [] });
          const isA = workspaceId === "signing-a";
          if (path === "/workspace") {
            if (isA && reconnecting) {
              refreshStarted.resolve();
              await refresh.promise;
              if (scenario !== "reconnect-demoted") {
                return route.fulfill({
                  status: scenario === "reconnect-denied" ? 403 : 503,
                  body: "BODY_MUST_NOT_RENDER",
                });
              }
            }
            if (isA && posted && scenario === "parent-fault" && !recovered) {
              return route.fulfill({ status: 503, body: "BODY_MUST_NOT_RENDER" });
            }
            return route.fulfill({
              json: {
                workspace_id: workspaceId,
                display_name: isA ? "Signing A" : "Signing B",
                record_authority: "fixture",
                schema_version: 1,
                auth: { Passkey: { public_urls: [origin], cookie_name: "fixture" } },
                permissions: {
                  manage_runtimes: !(isA &&
                    ((posted && scenario === "revoked") ||
                      (reconnecting && scenario === "reconnect-demoted"))),
                  manage_repositories: false,
                  manage_secrets: false,
                  delete_workspace: false,
                  delete_subjects: false,
                },
                extension_points: {
                  store: "fixture",
                  ...Object.fromEntries(
                    ["event_stream", "host_worker_bridge", "companion_console"].map((
                      key,
                    ) => [key, { status: "ready", note: "fixture", diagnostics: [] }]),
                  ),
                },
              },
            });
          }
          if (path === "/repositories") {
            return route.fulfill({
              json: { workspace_id: workspaceId, items: [], source: "fixture", diagnostics: [] },
            });
          }
          if (path === "/runtime-enrollments") {
            return route.fulfill({
              json: {
                items: canRejectEnrollment && !decidedEnrollment ? [enrollment] : [],
              },
            });
          }
          if (path === "/runtimes") {
            reads.push(`${workspaceId}:runtimes`);
            if (isA && posted && scenario === "runtime-denied-first") {
              return route.fulfill({ status: 403, body: "BODY_MUST_NOT_RENDER" });
            }
            if (
              !before && isA && posted &&
              (scenario === "revoked" || scenario === "denied-during-read")
            ) {
              refreshStarted.resolve();
              await refresh.promise;
            }
            if (isA && provisioned && scenario === "refresh" && !recovered) {
              refreshStarted.resolve();
              await refresh.promise;
              return route.fulfill({ status: 503, body: "BODY_MUST_NOT_RENDER" });
            }
            return route.fulfill({
              json: {
                workspace_id: workspaceId,
                items: [],
                limit: 100,
                diagnostics: [],
                source: "fixture",
              },
            });
          }
          if (path === "/settings/signing-identity") {
            reads.push(`${workspaceId}:identity`);
            if (isA && scenario === "lost-during-read" && decidedEnrollment && !posted) {
              return route.continue();
            }
            if (isA && posted && scenario === "runtime-denied-first") {
              refreshStarted.resolve();
              await refresh.promise;
            }
            if (isA && posted && scenario === "identity-denied") {
              return route.fulfill({ status: 403, body: "BODY_MUST_NOT_RENDER" });
            }
            if (isA && provisioned && scenario === "refresh" && !recovered) {
              return route.fulfill({ status: 503, body: "BODY_MUST_NOT_RENDER" });
            }
            return route.fulfill({
              json: identityFixture(
                workspaceId,
                !isA || !provisioned || (scenario === "pending-read" && !recovered),
              ),
            });
          }
          return route.fulfill({ status: 404, json: { error: "fixture route not enabled" } });
        });
        const documentResponse = await page.goto(`${origin}${basePath}`);
        assert(documentResponse && documentResponse.ok());
        await page.getByRole("button", { name: "Add Runtime" }).click();
        const responseFor = (method: string, path: string) =>
          page.waitForResponse((response) =>
            response.request().method() === method &&
            response.url() === `${origin}${path}` &&
            response.ok()
          );
        if (scenario === "lost-during-read") {
          const oldRead = responseFor("GET", signingPath);
          await page.getByRole("button", { name: "Reject", exact: true })
            .click();
          await oldRead;
          await page.getByText("Updating…", { exact: true }).waitFor();
        }
        const sending = scenario === "lost-during-read"
          ? responseFor("POST", `${signingPath}/provision`)
          : undefined;
        await page.getByRole("button", { name: "Provision Workspace identity" })
          .click();
        if (sending) {
          await sending;
          dropPostBody.resolve();
        }
        const result = (text: string) => page.getByText(text, { exact: false });
        const visible = (text: string) => result(text).waitFor({ state: "visible" });
        const absent = async (text: string) => assertEquals(await result(text).count(), 0, `Unexpected: ${text}`);
        if (scenario === "switch" || scenario === "navigation") {
          const path = scenario === "switch" ? basePath.replace("signing-a", "signing-b") : "/";
          // A real same-document SvelteKit link; no router mocks or application state changes.
          await page.evaluate((path) => {
            const link = document.createElement("a");
            link.href = path;
            document.body.append(link);
            link.click();
            link.remove();
          }, path);
          await page.waitForURL(`${origin}${path}`);
          if (scenario === "switch") await visible("No Runtimes are visible.");
          const readsBeforeResponse = [...reads];
          const response = page.waitForResponse((response) =>
            response.url().endsWith("/provision")
          );
          post.resolve();
          await response;
          await page.evaluate(() =>
            new Promise<void>((done) =>
              requestAnimationFrame(() => requestAnimationFrame(() => done()))
            )
          );
          await absent(success);
          await absent(unknown);
          await absent("Copy Workspace public bundle");
          if (!before) assertEquals(reads, readsBeforeResponse);
        } else if (
          scenario === "reconnect-denied" || scenario === "reconnect-demoted" ||
          scenario === "reconnect-unavailable"
        ) {
          await visible(success);
          await visible("Copy Workspace public bundle");
          const beforeReconnect = reads.length;
          reconnecting = true;
          const connected = await Promise.race([socket.promise, page.waitForEvent("pageerror")]);
          assert("close" in connected);
          await connected.close({ code: 1000 });
          // A socket close alone is not a permission decision.
          await visible(success);
          await visible("Copy Workspace public bundle");
          const observed = page.waitForResponse((response) =>
            response.url().endsWith("/workspace") && response.status() === (
                scenario === "reconnect-denied" ? 403 : scenario === "reconnect-demoted" ? 200 : 503
              )
          );
          refresh.resolve();
          await observed;
          if (scenario === "reconnect-unavailable") {
            await Promise.race([reopened.promise, page.waitForEvent("pageerror")]);
            await visible(success);
            await visible("Copy Workspace public bundle");
          } else {
            await result("Connect a remote Runtime").waitFor({ state: "detached" });
            await absent("Add Runtime");
            await absent(success);
            await absent("Copy Workspace public bundle");
            await absent("synthetic-public-key");
            if (scenario === "reconnect-demoted") {
              await Promise.race([reopened.promise, page.waitForEvent("pageerror")]);
            }
          }
          assertEquals(reads.length, beforeReconnect);
        } else if (scenario === "normal") {
          await visible(success);
          await visible("Copy Workspace public bundle");
          await visible("No Runtimes are visible.");
          await absent(refreshFailed);
          assertEquals(reads, [
            "signing-a:runtimes",
            "signing-a:identity",
            "signing-a:runtimes",
            "signing-a:identity",
          ]);
        } else if (scenario === "refresh") {
          await Promise.race([
            refreshStarted.promise,
            page.getByText("Updating…", { exact: true }).waitFor(),
          ]);
          if (before) await absent(success);
          else {
            await visible(success);
            await visible("The current signing identity has not been read since provisioning.");
            await absent("This Workspace does not have an active signing identity yet.");
            await absent("Provision Workspace identity");
          }
          refresh.resolve();
          if (before) {
            await page.getByRole("button", { name: "Register Runtime" }).waitFor();
            await visible("Workspace API request failed with HTTP 503");
            // The old handler waits for refresh, but settled route errors still report success.
            await visible(success);
            await absent(refreshFailed);
          } else {
            await visible(refreshFailed);
            await visible(success);
          }
          await page.screenshot({
            path: `${output}${before ? "before" : "after"}-refresh.png`,
            fullPage: true,
          });
          recovered = true;
          if (!before) {
            await page.getByRole("button", { name: "Refresh Runtime settings" }).click();
            await visible("Copy Workspace public bundle");
            await visible(success);
            await result(refreshFailed).waitFor({ state: "hidden" });
            assertEquals(reads.length, 6);
          }
        } else if (scenario === "lost" || scenario === "unverified") {
          if (before) {
            await visible(scenario === "lost" ? "Failed to fetch" : "BODY_MUST_NOT_RENDER");
            await absent(unknown);
          } else {
            await visible(unknown);
            const beforeRead = reads.length;
            if (scenario === "lost") {
              await visible(
                "The current signing identity has not been read since the provisioning request.",
              );
              await absent("This Workspace does not have an active signing identity yet.");
              await page.getByRole("button", { name: "Refresh Runtime settings" }).click();
              await visible("Copy Workspace public bundle");
              await visible(unknown);
              await absent(success);
              assertEquals(reads.length - beforeRead, 2);
            }
          }
        } else if (scenario === "lost-during-read") {
          const updating = page.getByText("Updating…", { exact: true });
          const refreshSigning = page.getByRole("button", {
            name: "Refresh Runtime settings",
          });
          const noInferredOutcome = async () => {
            await visible(unknown);
            await absent(success);
            await absent(
              "This Workspace does not have an active signing identity yet.",
            );
            await absent("Provision Workspace identity");
          };
          await visible(
            "The current signing identity has not been read since the provisioning request.",
          );
          await noInferredOutcome();
          await updating.waitFor();
          assertEquals(reads.length, 4);
          releaseStaleGet.resolve();
          await updating.waitFor({ state: "hidden" });
          const screenshot = await page.screenshot({ path: `${output}lost-during-read.png`, fullPage: true });
          const digest = await crypto.subtle.digest("SHA-256", new Uint8Array(screenshot));
          await Deno.writeTextFile(`${output}lost-during-read-review-context.json`, JSON.stringify({
            route: basePath,
            viewport: page.viewportSize(),
            colorScheme,
            documentStatus: documentResponse.status(),
            pageErrors: errors,
            injectedFailure: "Provision POST body interrupted after HTTP headers",
            unknownShown: await result(unknown).isVisible(),
            signingSection: await page.locator('[aria-labelledby="workspace-to-runtime-heading"]').ariaSnapshot(),
            screenshotSha256: new Uint8Array(digest).toHex(),
          }, null, 2));
          await noInferredOutcome();
          await visible(
            "The last read showed no active signing identity and may predate the provisioning request.",
          );
          await absent("Copy Workspace public bundle");
          assertEquals(reads.length, 4);
          await refreshSigning.click();
          await visible("Copy Workspace public bundle");
          await noInferredOutcome();
          const readPair = ["signing-a:runtimes", "signing-a:identity"];
          assertEquals(reads, [...readPair, ...readPair, ...readPair]);
          assertEquals(streamed, ["GET", "POST"]);
        } else if (scenario === "denied-during-read") {
          await page.getByRole("button", { name: "Reject", exact: true }).click();
          await page.getByText("Updating…", { exact: true }).waitFor();
          post.resolve();
          await visible(denied);
          const blocked = async () => {
            await absent("This Workspace does not have an active signing identity yet.");
            await absent("Provision Workspace identity");
            await absent("Copy Workspace public bundle");
            await page.getByRole("button", { name: "Refresh Runtime settings" }).waitFor();
          };
          await blocked();
          refresh.resolve();
          await page.getByText("Updating…", { exact: true }).waitFor({ state: "hidden" });
          await blocked();
          assertEquals(reads.length, 4);
          await page.getByRole("button", { name: "Refresh Runtime settings" }).click();
          await page.getByRole("button", { name: "Provision Workspace identity" }).waitFor();
          await visible(denied);
          assertEquals(reads.length, 6);
        } else if (scenario === "denied") {
          await visible(before ? "BODY_MUST_NOT_RENDER" : denied);
          await absent(success);
          assertEquals(reads.length, 2);
          if (!before) {
            await absent("This Workspace does not have an active signing identity yet.");
            await absent("Provision Workspace identity");
            await absent("Copy Workspace public bundle");
            await page.getByRole("button", { name: "Refresh Runtime settings" }).click();
            await page.getByRole("button", { name: "Provision Workspace identity" }).waitFor();
            await visible(denied);
            assertEquals(reads.length, 4);
          }
        } else if (scenario === "parent-fault") {
          await visible("Workspace details could not be loaded");
          await absent(success);
          await absent("Copy Workspace public bundle");
          recovered = true;
          await page.getByRole("button", { name: "Retry", exact: true }).click();
          await visible(success);
          await visible("No Runtimes are visible.");
          await absent(refreshFailed);
        } else if (scenario === "pending-read") {
          await visible(success);
          await visible("The latest read does not yet show the provisioned identity.");
          await absent("This Workspace does not have an active signing identity yet.");
          await absent("Provision Workspace identity");
          recovered = true;
          await page.getByRole("button", { name: "Refresh Runtime settings" }).click();
          await visible("Copy Workspace public bundle");
          await visible(success);
          assertEquals(reads.length, 6);
        } else if (
          scenario === "redirect-get" || scenario === "redirect-post" ||
          scenario === "duplicate-state" || scenario === "duplicate-target"
        ) {
          await visible(unknown);
          await absent(success);
          assertEquals(reads.length, 2);
        } else if (scenario === "runtime-denied-first" || scenario === "revoked") {
          if (!before) {
            // This marker requires the held sibling request to have started;
            // the assertions must pass BEFORE the request can finish.
            await Promise.race([
              refreshStarted.promise,
              page.getByText("Updating…", { exact: true }).waitFor(),
            ]);
            await result("Connect a remote Runtime").waitFor({ state: "detached" });
            await absent("Add Runtime");
            await absent(success);
            await absent("Provision Workspace identity");
            await absent("Copy Workspace public bundle");
            refresh.resolve();
          }
          if (scenario === "revoked") {
            await page.getByRole("button", { name: "Add Runtime" }).waitFor({ state: "hidden" });
          }
          if (before) await visible(success);
          else await absent(success);
          await absent("Copy Workspace public bundle");
        } else {
          if (before) {
            await visible("Workspace API request failed with HTTP 403");
            await visible(success);
          } else {
            await result("Connect a remote Runtime").waitFor({ state: "detached" });
            await absent("Add Runtime");
            await absent(success);
          }
          await absent("Copy Workspace public bundle");
        }
        if (!before) await absent("BODY_MUST_NOT_RENDER");
        assertEquals(writes, [
          ...(scenario === "lost-during-read" ? ["POST " + enrollmentDecision] : []),
          `POST ${signingPath}/provision`,
          ...(scenario === "denied-during-read" ? ["POST " + enrollmentDecision] : []),
        ]);
        assertEquals(errors, []);
        if (
          ["normal", "lost", "pending-read", "reconnect-denied", "reconnect-demoted", "denied"]
            .includes(scenario)
        ) {
          await page.screenshot({
            path: `${output}${before ? "before" : "after"}-${scenario}.png`,
            fullPage: true,
          });
        }
        console.log(`${before ? "baseline" : "candidate"} ${scenario}: assertions passed`);
      } finally {
        post.resolve();
        refresh.resolve();
        if (scenario === "lost-during-read") {
          releaseStaleGet.resolve();
          dropPostBody.resolve();
        }
        await context.close();
      }
    }
  } finally {
    await browser?.close();
    await server.shutdown();
  }
});
