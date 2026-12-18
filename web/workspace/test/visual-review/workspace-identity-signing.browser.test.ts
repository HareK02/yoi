/// <reference lib="dom" />
import { assertEquals } from "jsr:@std/assert@1.0.19";
import { chromium, expect } from "npm:playwright@1.59.1/test";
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
      ] as const
    ) {
      if (before && scenario !== "lost" && scenario !== "normal") continue;
      await t.step(scenario, async () => {
        const mobile = scenario === "lost" || scenario === "read-recovery";
        const context = await browser!.newContext({
          viewport: {
            width: mobile ? 390 : scenario === "normal" ? 1440 : 768,
            height: 900,
          },
          colorScheme: mobile ? "dark" : "light",
          serviceWorkers: "block",
        });
        const late = Promise.withResolvers<void>();
        const delayedRequest = Promise.withResolvers<void>();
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
        try {
          await page.routeWebSocket("**/api/w/**/protocol/ws", () => {});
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
              if (scenario === "late-post") {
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
            if (auth) return route.fulfill({ json: await auth.json() });
            if (pathname === "/api/workspaces") {
              return route.fulfill({ json: [] });
            }
            if (path === "/workspace") {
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
                    manage_runtimes: false,
                    manage_repositories: false,
                    manage_secrets: false,
                    delete_workspace: id !== "fixture-member",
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
            await delayedRequest.promise;
            await checks(provision).toHaveCount(0);
            await switchTo("fixture-b");
          }
          await checks(pending).toBeVisible();
          const storageKeys = () =>
            page.evaluate(
              () => [Object.keys(sessionStorage), Object.keys(localStorage)],
            );
          const priorStorage = await storageKeys();
          await provision.click();
          if (scenario === "late-post") {
            await delayedRequest.promise;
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
          await checks(section).not.toContainText(marker);
          assertEquals(pageErrors, []);
          const postId = scenario === "late-read" ? "fixture-b" : "fixture-a";
          assertEquals(writes, [
            `POST ${postId}/settings/signing-identity/provision`,
          ]);
          const expected = scenario === "late-read" || scenario === "late-post"
            ? ["fixture-a", "fixture-b"]
            : before || scenario === "normal"
            ? [initial]
            : scenario === "read-recovery"
            ? [initial, initial, initial]
            : [initial, initial];
          assertEquals(reads, expected);
          assertEquals(await storageKeys(), priorStorage);
          if (scenario === "lost" && before) {
            await page.screenshot({ path: `${output}lost-before.png` });
          }
          if (scenario === "normal" || (!before && scenario === "lost")) {
            await page.screenshot({
              path: `${output}${scenario}-${before ? "before" : "result"}.png`,
            });
          }
        } finally {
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
