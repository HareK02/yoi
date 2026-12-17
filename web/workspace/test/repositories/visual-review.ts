// Isolated HTTP fixtures over the production Vite route/components/styles.
// Does not access any real Workspace or repository; never proxies mutation requests.
import { chromium } from "npm:playwright@1.59.1";
import { authenticatedFixtureResponse } from "../../../../tools/web-ux/browser-tests/authenticated_fixture.ts";

const phase = Deno.args[0] ?? "after";
if (phase !== "after") {
  throw new Error("Invalid comparison phase");
}
const root = new URL("../../../../", import.meta.url).pathname;
const output = `${root}target/t1053/${phase}`;
await Deno.mkdir(output, { recursive: true });
const log = await Deno.open(`${output}/vite.log`, {
  create: true,
  write: true,
  truncate: true,
});
const listener = Deno.listen({ hostname: "127.0.0.1", port: 0 });
const { port } = listener.addr;
listener.close();
const server = new Deno.Command(Deno.execPath(), {
  cwd: `${root}web/workspace`,
  args: ["task", "dev", "--host", "127.0.0.1", "--port", String(port)],
  stdout: "piped",
  stderr: "piped",
}).spawn();
const streamLog = (stream: ReadableStream<Uint8Array>) =>
  stream.pipeTo(
    new WritableStream({ write: (chunk) => log.write(chunk).then(() => {}) }),
  );
const logging = Promise.all([
  streamLog(server.stdout),
  streamLog(server.stderr),
]);
const base = `http://127.0.0.1:${port}`;
const items = Array.from({ length: 8 }, (_, i) => ({
  repository_key: i === 0
    ? "platform"
    : i === 1
    ? "documentation-and-distributed-development-service"
    : `service-${i}`,
  kind: "git",
  provider: "git",
  source: {
    kind: i === 2 ? "local_path" : "ssh",
    uri: i === 2
      ? "/srv/repositories/local-tools"
      : `ssh://git@example.test/organization/distributed-platform/${
        i === 1
          ? "very-long-repository-name-for-documentation-and-integrations"
          : `service-${i}`
      }.git`,
  },
  source_fingerprint: `fixture-fingerprint-${i}`,
  observed_status: "unverified",
  observed_at: null,
  default_selector: i === 1
    ? "release/documentation-and-api-improvements"
    : "main",
  record_authority: "fixture",
  git: null,
  diagnostics: [],
}));
try {
  const deadline = Date.now() + 90000;
  while (true) {
    try {
      const response = await fetch(base);
      await response.body?.cancel();
      if (response.ok) break;
    } catch { /* readiness probe */ }
    if (Date.now() > deadline) throw new Error("Vite readiness timeout");
    await new Promise((resolve) => setTimeout(resolve, 200));
  }
  const browser = await chromium.launch({
    headless: true,
    executablePath: Deno.env.get("T953_BROWSER_EXECUTABLE"),
  });
  const records: unknown[] = [];
  try {
    for (const colorScheme of ["light", "dark"] as const) {
      for (const width of [1440, 768, 390]) {
        const context = await browser.newContext({
          viewport: { width, height: 900 },
          colorScheme,
          reducedMotion: "reduce",
        });
        const page = await context.newPage();
        page.setDefaultTimeout(8000);
        // Keep the real Sidebar subscription on an isolated, canonical empty
        // workers snapshot; do not let the dev proxy reach a real Backend.
        await page.routeWebSocket(
          /\/api\/w\/[^/]+\/protocol\/ws$/,
          (socket) => {
            socket.onMessage((message) => {
              const frame = JSON.parse(String(message));
              if (frame.message?.method !== "subscribe_events") return;
              socket.send(JSON.stringify({
                protocol_version: 2,
                frame: "response",
                message: {
                  result: "subscribed",
                  payload: {
                    request_id: frame.message.params.request_id,
                    subscription_id:
                      `fixture-${frame.message.params.selector.topic}`,
                    selector: frame.message.params.selector,
                    snapshot: frame.message.params.selector.topic ===
                        "user_notifications"
                      ? { topic: "user_notifications" }
                      : { topic: "workers", data: { workers: [] } },
                  },
                },
              }));
            });
          },
        );
        let owner = true;
        let visibleItems = structuredClone(items);
        let listState = "normal";
        let mode = "blocked";
        let releasePending: (() => void) | undefined;
        let posted = 0;
        let replaced = false;
        const expectedFailures: string[] = [];
        const errors: string[] = [];
        const requests: string[] = [];
        page.on("pageerror", () => errors.push("page error"));
        page.on("console", (message) => {
          if (message.type() === "error") {
            errors.push(
              message.text().match(/\b\d{3}\b/)?.[0] ?? "console error",
            );
          }
        });
        page.on(
          "requestfailed",
          (request) =>
            errors.push(
              `${request.method()} ${request.resourceType()} ${request.failure()?.errorText}`,
            ),
        );
        await page.route(`${base}/api/**`, async (route) => {
          const request = route.request();
          const url = new URL(request.url());
          requests.push(request.method());
          if (
            request.method() === "POST" && url.pathname.endsWith("/unregister")
          ) {
            const body = request.postDataJSON();
            posted++;
            if (mode === "html") {
              expectedFailures.push("invalid 409");
              return await route.fulfill({
                status: 409,
                contentType: "text/html",
                body: "<p>fixture-private</p>",
              });
            }
            const result = {
              workspace_id: "home-owner",
              repository_key: "service-2",
              registration_id: body.expected_registration_id,
              operation_key: body.operation_key,
              outcome: mode,
              blockers: mode === "blocked"
                ? [
                  "ticket_target",
                  "merge_request",
                  "artifact",
                  "workdir",
                  "configuration_binding",
                  "in_progress_operation",
                ]
                : [],
            };
            if (mode === "pending") {
              await new Promise<void>((resolve) => {
                releasePending = resolve;
              });
              result.outcome = "blocked";
              result.blockers = [
                "ticket_target",
                "merge_request",
                "artifact",
                "workdir",
                "configuration_binding",
                "in_progress_operation",
              ];
            }
            if (mode === "denied" || mode === "rejected") {
              expectedFailures.push("intentional HTTP rejection fixture");
              return await route.fulfill({
                status: mode === "denied" ? 403 : 400,
                json: {
                  error: mode === "denied" ? "Forbidden" : "Bad Request",
                  diagnostics: [],
                  message: "Fixture permission denied",
                },
              });
            }
            if (mode === "unknown" || mode === "unregistered") {
              replaced = true;
              visibleItems[2] = {
                ...visibleItems[2],
                source: {
                  kind: "local_path",
                  uri: "/srv/replacement/keep-this-registration",
                },
              };

              if (mode === "unregistered") {
                return await route.fulfill({ json: result });
              }
              expectedFailures.push(
                "intentional connection loss after synthetic commit; same-key replacement retained",
              );
              return await route.abort("connectionreset");
            }
            return await route.fulfill({
              json: result,
            });
          }
          if (request.method() !== "GET") {
            throw new Error("Unexpected fixture mutation");
          }
          const authenticated = authenticatedFixtureResponse(
            new Request(request.url()),
          );
          let payload: unknown;
          if (authenticated) {
            return await route.fulfill({
              status: authenticated.status,
              body: await authenticated.text(),
              contentType: "application/json",
            });
          }
          if (url.pathname === "/api/workspaces") {
            payload = [{
              workspace_id: "home-owner",
              display_name: "Repository review",
              owner_account_id: "fixture-owner",
              state: "active",
              created_at: "2026-01-01T00:00:00Z",
              updated_at: "2026-01-01T00:00:00Z",
            }];
          } else if (url.pathname.endsWith("/workspace")) {
            payload = {
              workspace_id: "home-owner",
              display_name: "Repository review",
              record_authority: "fixture",
              schema_version: 1,
              auth: {
                Passkey: { public_urls: [base], cookie_name: "fixture" },
              },
              permissions: {
                manage_repositories: owner,
                manage_secrets: owner,
                manage_runtimes: owner,
                delete_workspace: owner,
                delete_subjects: owner,
              },
              extension_points: {
                store: "fixture",
                event_stream: {
                  status: "ready",
                  note: "fixture",
                  diagnostics: [],
                },
                host_worker_bridge: {
                  status: "ready",
                  note: "fixture",
                  diagnostics: [],
                },
                companion_console: {
                  status: "ready",
                  note: "fixture",
                  diagnostics: [],
                },
              },
            };
          } else if (url.pathname.endsWith("/repositories")) {
            if (listState === "error") {
              expectedFailures.push("intentional repository list HTTP 503");
              return await route.fulfill({
                status: 503,
                json: { error: "fixture unavailable" },
              });
            }
            payload = {
              workspace_id: "home-owner",
              items: listState === "empty" ? [] : visibleItems,
              source: "fixture",
              diagnostics: [],
            };
          } else if (url.pathname.endsWith("/repositories/service-2")) {
            payload = {
              workspace_id: "home-owner",
              registration_id: replaced
                ? "registration-service-2-new"
                : "registration-service-2-original",
              item: visibleItems[2],
              source: "fixture",
            };
          } else if (url.pathname.endsWith("/repositories/service-3")) {
            payload = {
              workspace_id: "home-owner",
              registration_id: "another",
              item: visibleItems[3],
              source: "fixture",
            };
          } else if (/\/repositories\/service-[23]\/log$/.test(url.pathname)) {
            payload = {
              workspace_id: "home-owner",
              repository_key: url.pathname.split("/").at(-2),
              items: [],
              limit: 20,
              diagnostics: [],
            };
          } else if (url.pathname.endsWith("/runtimes")) {
            payload = {
              workspace_id: "home-owner",
              items: [],
              limit: 100,
              source: "fixture",
              diagnostics: [],
            };
          } else if (url.pathname.endsWith("/user-notifications")) {
            payload = {
              workspace_id: "home-owner",
              items: [],
              removed_ids: [],
              next_cursor: null,
              sync_cursor: "0",
            };
          } else if (url.pathname.endsWith("/ticket-mentions")) {
            payload = {
              workspace_id: "home-owner",
              items: [],
              next_cursor: null,
            };
          } else if (url.pathname.endsWith("/workers")) {
            payload = {
              workspace_id: "home-owner",
              items: [],
              diagnostics: [],
              limit: 100,
              source: "fixture",
            };
          } else {payload = {
              workspace_id: "home-owner",
              items: [],
              diagnostics: [],
            };}
          await route.fulfill({ json: payload });
        });
        const response = await page.goto(
          `${base}/w/home-owner/settings/repositories`,
        );
        await page.locator(".settings-repository-table tbody tr").first()
          .waitFor({ timeout: 15000 }).catch(async (error) => {
            await page.screenshot({
              path: `${output}/failure.png`,
              fullPage: true,
            });
            await Deno.writeTextFile(
              `${output}/failure.json`,
              JSON.stringify(
                {
                  errors,
                  requests,
                  accessibility: await page.locator("body").ariaSnapshot(),
                },
                null,
                2,
              ),
            );
            throw error;
          });
        async function capture(state = "normal") {
          const screenshot = `${output}/${colorScheme}-${width}${
            state === "normal" ? "" : `-${state}`
          }.png`;
          const panel = page.locator(".settings-repository-unregister");
          if (await panel.count()) await panel.screenshot({ path: screenshot });
          else await page.screenshot({ path: screenshot, fullPage: true });
          const bytes = await Deno.readFile(screenshot);
          const hash = [
            ...new Uint8Array(await crypto.subtle.digest("SHA-256", bytes)),
          ].map((b) => b.toString(16).padStart(2, "0")).join("");
          const layout = await page.evaluate(() => ({
            viewport: innerWidth,
            document: document.documentElement.scrollWidth,
          }));
          if (layout.document > layout.viewport) {
            throw new Error(`Page overflow: ${state}`);
          }
          records.push({
            persona: owner
              ? "synthetic owner permission projection"
              : "synthetic read-only projection",
            colorScheme,
            width,
            state,
            data:
              "8 repositories including long key/source/ref, local and remote unless empty/error",
            documentStatus: response?.status(),
            screenshot,
            sha256: hash,
            errors: [...errors],
            expectedFailures: [...expectedFailures],
            requests: [...requests],
            accessibility:
              await (await panel.count() ? panel : page.locator("main"))
                .ariaSnapshot(),
            layout,
          });
        }
        await capture();
        {
          const row = page.locator(".settings-repository-table tbody tr")
            .first();
          const cellDisplay = await row.locator("td").first().evaluate((el) =>
            getComputedStyle(el).display
          );
          if (cellDisplay !== "table-cell") {
            throw new Error("Repository cell no longer table-cell");
          }
          const region = page.getByRole("region", {
            name: "Registered Repositories",
          });
          await region.focus();
          if (!await region.evaluate((el) => el === document.activeElement)) {
            throw new Error("Scroll region not keyboard focusable");
          }
          await page.keyboard.press("ArrowRight");
          if (
            await page.getByRole("link", {
              name: "Shared Repository Access",
              exact: true,
            }).count() !== 1
          ) throw new Error("Shared access entry must occur once");
          if (
            await page.getByText("Configure access", { exact: true }).count()
          ) throw new Error("Per-row Configure access remains");
        }
        {
          if (await page.getByRole("button", { name: /Unregister/ }).count()) {
            throw new Error("Unexpected list mutation");
          }
          await page.getByRole("link", { name: "service-2", exact: true })
            .click();
          const button = (name: string) =>
            page.getByRole("button", { name, exact: true });
          if (width === 768) {
            await page.evaluate(() => {
              const save = Storage.prototype.setItem;
              Storage.prototype.setItem = function (key, value) {
                if (key.startsWith("yoi.repository-unregister")) {
                  throw new Error("fixture-private");
                }
                save.call(this, key, value);
              };
            });
          }
          await button("Unregister Repository…").click();
          const confirm = button("Unregister Repository");
          await confirm.waitFor();
          await capture("confirmation");
          {
            await page.keyboard.press("Tab");
            if (
              !await confirm.evaluate((el) => document.activeElement === el)
            ) throw new Error("Confirmation focus");
          }
          mode = width === 1440
            ? "html"
            : width === 768
            ? "unknown"
            : "unregistered";
          if (mode === "unregistered") {
            await page.evaluate(() => {
              const remove = Storage.prototype.removeItem;
              Storage.prototype.removeItem = function (key) {
                if (key.startsWith("yoi.repository-unregister")) {
                  throw new Error("fixture-private");
                }
                remove.call(this, key);
              };
            });
          }
          await confirm.click();
          if (mode === "unregistered") {
            await page.locator(".settings-repository-table").waitFor();
            if (await page.locator(".failure-notice").count()) {
              throw new Error("Unexpected failure");
            }
          } else {
            await page.getByText("Unregister result unknown").waitFor();
            if (
              await page.getByRole("button", {
                name: /Unregister|Retry|Check current/,
              }).count()
            ) throw new Error("Duplicate action");
          }
          await capture(mode);
          if (
            posted !== 1 ||
            (await page.locator("main").innerText()).includes("fixture-private")
          ) throw new Error("Unsafe result");
          if (colorScheme === "dark") {
            await page.goto(base + "/w/home-owner/repositories/service-3");
            await button("Unregister Repository…").click();
            await confirm.waitFor();
            if (posted !== 1 || await page.locator(".failure-notice").count()) {
              throw new Error("Other repository affected");
            }
            await capture("other-repository");
          }
        }
        if (width === 1440 && colorScheme === "light") {
          owner = true;
          await page.evaluate(() => sessionStorage.clear());
          await page.reload();
          await page.getByRole("button", { name: "Unregister Repository…" })
            .click();
          mode = "pending";
          await page.getByRole("button", {
            name: "Unregister Repository",
            exact: true,
          }).click();
          await page.getByText("Unregistering…", { exact: true })
            .waitFor();
          await capture("pending");
          releasePending!();
          await page.getByText(
            "References blocked unregistering this Repository.",
            { exact: false },
          ).waitFor();
          await capture("blocked");
          mode = "conflict";
          await page.getByRole("button", { name: "Unregister Repository…" })
            .click();
          await page.getByRole("button", {
            name: "Unregister Repository",
            exact: true,
          }).click();
          await page.getByText(/The registration changed, is no longer present/)
            .waitFor();
          await capture("conflict");
          mode = "rejected";
          await page.getByRole("button", { name: "Unregister Repository…" })
            .click();
          await page.getByRole("button", {
            name: "Unregister Repository",
            exact: true,
          }).click();
          await page.getByText(/unregister request was rejected/).waitFor();
          await capture("rejection");
          mode = "denied";
          await page.getByRole("button", { name: "Unregister Repository…" })
            .click();
          await page.getByRole("button", {
            name: "Unregister Repository",
            exact: true,
          }).click();
          await page.getByText(/Permission denied. The unregister request/)
            .waitFor();
          await capture("denied");
          mode = "unregistered";
          await page.reload();
          await page.getByRole("button", { name: "Unregister Repository…" })
            .click();
          await page.getByRole("button", {
            name: "Unregister Repository",
            exact: true,
          }).click();

          await page.getByText("/srv/replacement/keep-this-registration", {
            exact: true,
          }).waitFor();
          await capture("success-replacement-retained");
          await page.locator(".settings-repository-table").waitFor();
          listState = "empty";
          await page.reload();
          await page.getByText("No Repositories are registered.", {
            exact: true,
          }).waitFor();
          await capture("empty");
          listState = "error";
          await page.reload();
          await page.locator(".repositories-page .section-state.error").first()
            .waitFor();
          await capture("list-error");
          listState = "normal";
          owner = false;
          await page.reload();
          await page.locator(".settings-repository-table tbody tr").first()
            .waitFor();
          if (
            await page.getByRole("button", {
              name: "Add Repository",
              exact: true,
            }).count() ||
            await page.getByRole("button", {
              name: "Unregister Repository…",
              exact: true,
            }).count()
          ) throw new Error("Read-only projection exposed mutation");
          await capture("read-only");
          await page.getByRole("link", { name: "service-2", exact: true })
            .click();
          await page.getByRole("navigation", {
            name: "Repository registration",
          }).waitFor();
          if (await page.getByRole("button", { name: /Unregister/ }).count()) {
            throw new Error("Read-only detail exposed unregister");
          }
          await capture("read-only-detail");
        }
        await context.close();
      }
    }
  } finally {
    await browser.close();
  }
  const sourceHashes: Record<string, string> = {};
  for (
    const path of [
      "web/workspace/src/routes/w/[workspaceId]/settings/repositories/PageContent.svelte",
      "web/workspace/src/routes/w/[workspaceId]/repositories/[repositoryKey]/PageContent.svelte",
      "web/workspace/src/routes/w/[workspaceId]/repositories/[repositoryKey]/+page.ts",
      "web/workspace/src/lib/workspace/failure/FailureNotice.svelte",
      "web/workspace/src/lib/workspace/styles/settings.css",
      "web/workspace/src/lib/workspace/repositories/RepositoryUnregister.svelte",
      "web/workspace/src/lib/workspace/repositories/unregister.ts",
      "web/workspace/src/lib/workspace/api/repositories.ts",
      "web/workspace/src/lib/workspace/api/workspace-model.ts",
      "web/workspace/src/lib/generated/repository-api.ts",
    ]
  ) {
    try {
      sourceHashes[path] = [
        ...new Uint8Array(
          await crypto.subtle.digest(
            "SHA-256",
            await Deno.readFile(`${root}${path}`),
          ),
        ),
      ].map((b) => b.toString(16).padStart(2, "0")).join("");
    } catch { /* before candidate may not include the new component */ }
  }
  await Deno.writeTextFile(
    `${output}/review-context.json`,
    JSON.stringify(
      {
        phase,
        sourceHashes,
        browserExecutable: Deno.env.get("T953_BROWSER_EXECUTABLE"),
        scope:
          "production Vite route/components/styles; synthetic HTTP only, no real Backend mutations",
        records,
      },
      null,
      2,
    ),
  );
  console.log(`Screenshots: ${output}; ${records.length} conditions captured`);
} finally {
  server.kill("SIGTERM");
  await server.status;
  await logging;
  log.close();
}
