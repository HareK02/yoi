/// <reference lib="dom" />
import { detail, runtime } from "./runtime-detail-fixture.ts";
import { assert, assertEquals } from "jsr:@std/assert@1.0.19";
import { chromium } from "npm:playwright@1.59.1";
import {
  startOwnedProcesses,
  stopOwnedProcesses,
} from "../../../../tools/web-ux/src/processes.ts";
import { sha256File } from "../../../../tools/web-ux/src/artifacts.ts";

// 本番buildと合成HTTPを接続する。Backendの認証・所有証明・永続化の検証ではない。
// --before は変更前buildの目視証拠だけを採取し、新機能の成功とは扱わない。
Deno.test("Runtime trust distinguishes conflict and fresh reads", async () => {
  const before = Deno.args.includes("--before");
  const focused = Deno.args.includes("--confirmed-revoke-only");
  const root = new URL("../../../../", import.meta.url).pathname;
  const output = `${root}target/web-ux/runtime-trust/${
    before ? "before" : "after"
  }`;
  await Deno.mkdir(output, { recursive: true });
  const listener = Deno.listen({ hostname: "127.0.0.1", port: 0 });
  const port = (listener.addr as Deno.NetAddr).port;
  listener.close();
  const origin = `http://127.0.0.1:${port}`;
  const processes = await startOwnedProcesses(
    [{
      id: "runtime-trust-fixture",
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
    browser = await chromium.launch({ executablePath: Deno.env.get("CHROME") });
    for (
      const [scenario, width, theme] of [
        ["replace", 1440, "light"],
        ["revoke", 390, "dark"],
        ["confirmed-revoke", 1440, "light"],
        ["confirmed-revoke-mobile", 390, "dark"],
        ["revoke-session-lost", 768, "dark"],
        ["success", 768, "light"],
        ["failure", 390, "light"],
        ["member", 768, "dark"],
        ["denied", 1440, "dark"],
        ["wrong", 390, "dark"],
        ["auth-change", 390, "dark"],
        ["late-replace", 768, "light"],
        ["late-revoke", 390, "dark"],
        ["settings", 1440, "light"],
        ["edit-change", 390, "dark"],
        ["reference-change", 768, "light"],
        ["after-change", 1440, "light"],
        ["before-replace", 768, "dark"],
        ["before-revoke", 390, "light"],
        ["binding-mismatch", 390, "dark"],
        ["whoami-change", 768, "dark"],
        ["navigate", 768, "light"],
        ["settings-binding", 768, "dark"],
        ["settings-late", 390, "light"],
        ["query-reference", 1440, "light"],
        ["earlier-first", 768, "light"],
        ["earlier-last", 390, "dark"],
        ["earlier-settings", 390, "light"],
        ["earlier-replace", 1440, "dark"],
        ["earlier-revoke", 768, "light"],
        ["parent-registration", 1440, "light"],
        ["parent-member", 390, "dark"],
        ["parent-fingerprint", 768, "light"],
        ["during-member", 768, "dark"],
        ["during-registration", 768, "light"],
        ["during-denied", 390, "light"],
        ["during-reference", 1440, "light"],
      ] as const
    ) {
      const revokedWithoutDetail = scenario.startsWith("confirmed-revoke") ||
        scenario === "revoke-session-lost";
      const losingSession = scenario === "revoke-session-lost";
      if (focused && !revokedWithoutDetail) continue;
      const late = scenario === "late-replace" || scenario === "late-revoke";
      const parentWait = scenario.startsWith("parent-");
      const during = scenario.startsWith("during-");
      const overlap = scenario.startsWith("earlier-");
      const earlierSuccess = overlap && scenario !== "earlier-first" &&
        scenario !== "earlier-last";
      const query = scenario === "query-reference";
      const saveRefresh = scenario === "settings-binding" ||
        scenario === "settings-late";
      if (
        before &&
        (parentWait || during || overlap || query || saveRefresh ||
          scenario.startsWith("before-") ||
          scenario === "after-change" ||
          scenario === "binding-mismatch")
      ) continue;
      const settings = saveRefresh || query || scenario === "settings" ||
        scenario === "edit-change";
      const context = await browser.newContext({
        viewport: { width, height: 900 },
        colorScheme: theme,
      });
      const page = await context.newPage();
      context.setDefaultTimeout(5000);
      let changed = false;
      let checked = false;
      async function switchAccount() {
        changed = true;
        const peer = await context.newPage();
        await peer.goto(origin + "/health");
        await page.evaluate(() =>
          window.addEventListener("storage", () => {
            document.body.dataset.changed = "yes";
          }, { once: true })
        );
        await peer.evaluate(() =>
          localStorage.setItem(
            "yoi.browser-auth-generation",
            JSON.stringify({ id: "b", reason: "authentication" }),
          )
        );
        await page.waitForSelector("body[data-changed=yes]");
      }
      const errors: string[] = [];
      page.on("pageerror", (e) => errors.push(e.message));
      page.on("console", (m) => {
        if (m.type() === "error") errors.push(m.text());
      });
      page.on(
        "requestfailed",
        (r) =>
          errors.push(
            new URL(r.url()).pathname + ":" +
              (r.failure()?.errorText ?? "failed"),
          ),
      );
      const hold = Promise.withResolvers<void>();
      const earlier = Promise.withResolvers<void>();
      const writes: string[] = [];
      const replace = scenario === "parent-fingerprint" ||
        scenario === "earlier-replace" ||
        scenario === "replace" || scenario === "success" ||
        scenario === "wrong" || scenario === "late-replace" ||
        scenario === "before-replace";
      const normal = earlierSuccess || saveRefresh || scenario === "replace" ||
        scenario === "revoke" ||
        scenario === "settings";
      const gets: string[] = [];
      let reads = 0;
      let verifying = false;
      await page.route("**/*", async (route) => {
        const req = route.request(), url = new URL(req.url());
        if (url.origin !== origin) return route.abort();
        if (!url.pathname.startsWith("/api/")) return route.continue();
        if (req.method() !== "GET") {
          writes.push(`${req.method()} ${url.pathname}`);
          if (late || overlap || parentWait || losingSession) {
            await hold.promise;
          }
          if (revokedWithoutDetail) {
            return route.fulfill({
              status: 500,
              json: {
                error: "runtime_revocation_confirmed_observation_unavailable",
                message:
                  "Revocation is confirmed, but Runtime details could not be confirmed.",
              },
            });
          }
          if (earlierSuccess) {
            const next = detail();
            next.runtime.management.binding.binding_id = "successor";
            next.trust_key.binding_id = "successor";
            if (scenario === "earlier-revoke") {
              Object.assign(next.trust_key, {
                status: "revoked",
                revoked_at: "2026-09-01T14:00:00Z",
              });
            }
            if (scenario === "earlier-settings") {
              next.endpoint = "https://next.example.test";
            }
            return route.fulfill({ json: replace ? next.runtime : next });
          }
          if (normal) {
            return route.fulfill({ json: replace ? runtime() : detail() });
          }
          return route.fulfill({
            status: 409,
            json: {
              error: replace ? "fingerprint_in_use" : "stale_binding",
              message: "Conflict PRIVATE",
            },
          });
        }
        if (writes.length) gets.push(url.pathname);
        if (
          parentWait && gets.length === 1 && url.pathname.endsWith("/whoami")
        ) {
          await earlier.promise;
          return route.continue();
        }
        if (
          (changed || (verifying && scenario === "during-reference")) &&
          url.pathname.endsWith("/whoami")
        ) {
          checked = true;
          const json = await (await route.fetch()).json();
          if (!query && !during && scenario !== "reference-change") {
            Object.assign(json.actor, { user_id: "b", account_id: "b" });
          }
          json.authentication_reference = "second-session";
          return route.fulfill({ json });
        }
        if (url.pathname.endsWith("/workspace") && writes.length) {
          if (
            scenario === "denied" || (verifying && scenario === "during-denied")
          ) {
            await hold.promise;
            return route.fulfill({ status: 403, body: "PRIVATE" });
          }
          if (
            (verifying && scenario === "during-member") ||
            (scenario === "parent-member" && !verifying) ||
            scenario === "member" || scenario === "earlier-last" || changed
          ) {
            const json = await (await route.fetch()).json();
            json.permissions.manage_runtimes = false;
            return route.fulfill({ json });
          }
        }
        if (url.pathname.endsWith("/runtimes/other")) {
          const json = detail();
          json.runtime.runtime_id = "other";
          json.runtime.label = "Other";
          return route.fulfill({ json });
        }
        if (!url.pathname.endsWith("/runtimes/arcadia")) {
          return route.continue();
        }
        const json = detail();
        if (++reads === 2 && overlap) {
          await earlier.promise;
          json.runtime.label = "Earlier";
          return route.fulfill({ json });
        }
        if (during && reads === 3) {
          json.runtime.label = "Delayed";
          await earlier.promise;
        }
        if (reads > 1) {
          if (scenario === "settings-late" || (!normal && !query)) {
            await hold.promise;
          }
          if (
            parentWait || during || overlap || scenario === "settings-binding"
          ) {
            json.runtime.management.binding.binding_id =
              json.trust_key
                .binding_id =
                "successor";
          }
          if (
            scenario === "failure" &&
            reads === 2
          ) {
            return route.fulfill({ status: 503, body: "PRIVATE" });
          }
          if (scenario === "earlier-settings") {
            json.endpoint = "https://next.example.test";
          }
          if (
            (scenario === "during-registration" &&
              json.runtime.label === "Delayed") ||
            (parentWait && !verifying && scenario !== "parent-member")
          ) {
            json.runtime.management.binding.binding_id = "another";
            json.trust_key.binding_id = "another";
          }
          if (scenario === "wrong") json.runtime.runtime_id = "different";
          if (scenario === "binding-mismatch") {
            json.trust_key.binding_id = "different";
          }
          if (changed) json.runtime.label = "Second account";
          json.trust_key.fingerprint = "SHA256:new";
          json.recent_audit = [];
          if (scenario === "revoke" || scenario === "earlier-revoke") {
            Object.assign(json.trust_key, {
              status: "revoked",
              revoked_at: "2026-09-01T14:00:00Z",
            });
          }
        }
        return route.fulfill({ json });
      });
      const region = page.locator(".runtime-detail-page");
      const has = (text: string) =>
        region.getByText(text, { exact: false }).first().waitFor();
      try {
        const response = await page.goto(
          `${origin}/w/home-owner/settings/runtimes/arcadia`,
        );
        assertEquals(response?.status(), 200);
        async function capture(stage: string) {
          const image = `${output}/${scenario}-${stage}.png`;
          await page.screenshot({ path: image });
          const snapshot = await page.locator("body").ariaSnapshot();
          const overflow = await page.evaluate(() =>
            document.documentElement.scrollWidth > innerWidth
          );
          captures.push({
            scenario,
            width,
            theme,
            stage,
            status: response?.status(),
            image,
            sha256: await sha256File(image),
            snapshot,
            errors: [...errors],
            gets: [...gets],
            writes: [...writes],
            overflow,
          });
          console.log(scenario, stage, JSON.stringify(gets), writes.length);
          if (!before) {
            assert(!snapshot.includes("PRIVATE"));
            assert(!overflow);
          }
        }
        const button = (name: string) =>
          page.getByRole("button", { name, exact: true });
        const alerts = page.locator(".workspace-alert");
        if (revokedWithoutDetail) {
          const revoke = button("Revoke trust");
          const isRevoke = (r: { method(): string; url(): string }) =>
            r.method() === "DELETE" &&
            new URL(r.url()).pathname.endsWith("/trust-key");
          const request = page.waitForRequest(isRevoke);
          const result = page.waitForResponse((response) =>
            isRevoke(response.request())
          );
          await revoke.click();
          await request;
          if (losingSession) {
            await switchAccount();
            await region.getByText("SHA256:current", { exact: true }).first()
              .waitFor({
                state: "hidden",
              });
            hold.resolve();
          }
          assertEquals((await result).status(), 500);
          await (await result).finished();
          if (losingSession) {
            await page.evaluate(() =>
              new Promise<void>((resolve) =>
                requestAnimationFrame(() =>
                  requestAnimationFrame(() => resolve())
                )
              )
            );
            assert(!(await region.innerText()).includes("SHA256:current"));
            assertEquals(await revoke.count(), 0);
            assertEquals(
              await page.getByText("Workspace trust was revoked,", {
                exact: false,
              }).count(),
              0,
            );
          } else if (before) {
            await has("Revocation is confirmed");
            assertEquals(await revoke.count(), 1);
          } else {
            await alerts.getByText("Workspace trust was revoked,", {
              exact: false,
            }).waitFor();
            assert(!(await region.innerText()).includes("SHA256:current"));
            assertEquals(await revoke.count(), 0);
            assertEquals(gets, []);
          }
          assertEquals(writes, [
            "DELETE /api/w/home-owner/runtimes/arcadia/trust-key",
          ]);
          await capture("revocation-outcome");
          continue;
        }
        const unsent = scenario.startsWith("before-") ||
          scenario === "edit-change";
        if (settings || overlap) {
          await button("Edit Runtime").click();
          await page.getByLabel("Label", { exact: true }).fill("Edited");
        }
        if (
          replace || query || earlierSuccess || scenario === "settings-binding"
        ) {
          await page.getByLabel("Runtime public key", { exact: true }).fill(
            `yoi-ed25519-pub:v1:${"A".repeat(43)}`,
          );
          await has("sha256:66687");
        }
        if (unsent) {
          // 初回取得中ではなく、操作可能になった旧詳細での交代を検査する。
          await button("Revoke trust").waitFor();
          await switchAccount();
        }
        const assertCleared = async () => {
          await has("SHA256:new");
          assertEquals(await page.locator("textarea").inputValue(), "");
          assertEquals(await button("Save Runtime settings").count(), 0);
          assert(!(await region.innerText()).includes("sha256:66687"));
        };
        const refresh = async () => {
          await region.locator("a").first().evaluate(
            (link: HTMLAnchorElement) => {
              link.href = location.pathname + "?view=detail";
              link.click();
            },
          );
        };
        const assertUnverified = async () => {
          assertEquals(await alerts.count(), 1);
          const reason = replace
            ? "fingerprint is already in use"
            : "binding changed";
          const notice = await alerts.innerText();
          assert(
            notice.includes(reason) &&
              notice.includes(
                "Could not verify Runtime trust. Reload the page.",
              ),
          );
        };
        if (parentWait) {
          // 遷移自体は競合前。親の待機が解けて実際に登録・権限を読むのは検証後。
          const write = page.waitForRequest((r) => r.method() !== "GET");
          await button(replace ? "Replace trusted key" : "Revoke trust")
            .click();
          await write;
          const parent = page.waitForRequest((r) =>
            r.url().endsWith("/whoami")
          );
          await refresh();
          await parent;
          verifying = true;
          hold.resolve();
          await has("SHA256:new");
          await button("Edit Runtime").click();
          await page.getByLabel("Label", { exact: true }).fill("New draft");
          const detail = page.waitForResponse((r) =>
            r.url().endsWith("/runtimes/arcadia")
          );
          verifying = false;
          earlier.resolve();
          await detail;
          await page.waitForURL("**/arcadia?view=detail");
          await page.locator(".deferred-refresh").waitFor({
            state: "detached",
          });
          await capture("settled");
          await assertUnverified();
          assertEquals(await button("Save Runtime settings").count(), 0);
          assertEquals(await button("Edit Runtime").count(), 0);
          assertEquals(await button("Revoke trust").count(), 0);
          assert(!(await region.innerText()).includes("SHA256:new"));
          assertEquals(reads, 3);
          assertEquals(writes, [
            replace
              ? "POST /api/w/home-owner/runtimes"
              : "DELETE /api/w/home-owner/runtimes/arcadia/trust-key",
          ]);
          continue;
        }
        if (during) {
          // 競合後の詳細を止め、通常読取の認証と権限だけ先に通す。
          const readDetail = () =>
            page.waitForRequest((r) => r.url().endsWith("/runtimes/arcadia"));
          const conflict = readDetail();
          await button("Revoke trust").click();
          await conflict;
          const route = readDetail();
          const workspace = page.waitForResponse((r) =>
            r.url().endsWith("/workspace") && r.status() === 200
          );
          await refresh();
          await Promise.all([route, workspace]);
          await page.locator(".deferred-refresh").waitFor();
          verifying = true;
          hold.resolve();
          const member = scenario === "during-member";
          if (member || scenario === "during-registration") {
            await has("SHA256:new");
          } else {await alerts.filter({
              hasText: scenario === "during-denied"
                ? "Could not verify"
                : "session changed",
            }).waitFor();}
          earlier.resolve();
          await page.locator(".deferred-refresh").waitFor({
            state: "detached",
          });
          await capture("settled");
          assertEquals(await button("Revoke trust").count(), 0);
          assertEquals(await button("Edit Runtime").count(), 0);
          assertEquals(await alerts.count(), 1);
          if (scenario === "during-registration") await assertUnverified();
          const text = await region.innerText();
          assert(!text.includes("Delayed"));
          assertEquals(text.includes("SHA256:new"), member);
          assertEquals(writes, [
            "DELETE /api/w/home-owner/runtimes/arcadia/trust-key",
          ]);
          assertEquals(reads, 3);
          continue;
        }
        if (overlap) {
          const reading = page.waitForRequest((r) =>
            r.url().endsWith("/runtimes/arcadia")
          );
          await refresh();
          await reading;
          await page.locator(".deferred-refresh").waitFor();
          const save = scenario === "earlier-settings";
          if (save) {
            await page.getByLabel("Endpoint", { exact: true }).fill(
              "https://next.example.test",
            );
          }
          await button(
            save
              ? "Save Runtime settings"
              : replace
              ? "Replace trusted key"
              : "Revoke trust",
          ).click();
          if (scenario !== "earlier-last") {
            earlier.resolve();
            await has("Earlier");
          }
          hold.resolve();
          await has("SHA256:new");
          earlier.resolve();
          await page.locator(".deferred-refresh").waitFor({
            state: "detached",
          });
          await capture("fresh");
          assert((await region.innerText()).includes("SHA256:new"));
          if (earlierSuccess) {
            await assertCleared();
            await has(
              save
                ? "Runtime settings were updated."
                : replace
                ? "The trusted Runtime key was replaced."
                : "Workspace trust was revoked.",
            );
            assertEquals(writes, [
              save
                ? "POST /api/w/home-owner/runtimes/arcadia"
                : replace
                ? "POST /api/w/home-owner/runtimes"
                : "DELETE /api/w/home-owner/runtimes/arcadia/trust-key",
            ]);
            assertEquals(gets.length, 5);
            continue;
          }
          assert((await alerts.innerText()).includes("binding changed"));
          assertEquals(await button("Save Runtime settings").count(), 0);
          assertEquals(
            await button("Edit Runtime").count(),
            scenario === "earlier-first" ? 1 : 0,
          );
          assertEquals(writes, [
            "DELETE /api/w/home-owner/runtimes/arcadia/trust-key",
          ]);
          assertEquals(gets.length, 3);
          continue;
        }
        if (query) {
          changed = true;
          await refresh();
          await has("Second account");
          assert(checked);
          await assertCleared();
          await capture("fresh");
          assertEquals(writes, []);
          continue;
        }
        const delayed = scenario === "settings-late"
          ? page.waitForRequest((r) =>
            r.method() === "GET" && r.url().endsWith("/runtimes/arcadia")
          )
          : null;
        const writing = unsent
          ? null
          : page.waitForRequest((r) =>
            r.method() === (replace || settings ? "POST" : "DELETE")
          );
        await button(
          settings
            ? "Save Runtime settings"
            : replace
            ? "Replace trusted key"
            : "Revoke trust",
        ).click();
        const written = await writing;
        const hidden = async () => {
          assert(
            !/SHA256:|Second account|Revoke trust|Edited|Arcadia|has been reloaded/
              .test(await region.innerText()),
          );
          assertEquals(await region.locator("input, textarea").count(), 0);
        };
        const notice = (message: string) =>
          alerts.filter({ hasText: message }).waitFor();
        if (unsent) {
          if (!before) {
            await notice(
              settings
                ? "Settings were not sent. Reload the page."
                : "Trust change was not sent. Reload the page.",
            );
            await hidden();
          }
          await capture("unsent");
          assertEquals(writes, []);
          continue;
        }
        if (late) {
          await switchAccount();
          hold.resolve();
          if (before) await has("Your session changed");
          else await notice("Reload the page");
          await hidden();
          await capture("session-changed");
          assertEquals(reads, 1);
        } else if (delayed) {
          await delayed;
          await switchAccount();
          hold.resolve();
          await notice("Reload the page");
          await hidden();
          await capture("retired");
        } else if (normal) {
          if (scenario === "settings-binding") await assertCleared();
          await has("SHA256:new");
          await has(
            settings
              ? "Runtime settings were updated."
              : replace
              ? "The trusted Runtime key was replaced."
              : "Workspace trust was revoked.",
          );
          if (settings) {
            assertEquals(written?.postDataJSON(), {
              display_name: "Edited",
              endpoint: detail().endpoint,
            });
          }
          await capture("normal");
          assertEquals(gets.length, 5);
          assertEquals(new Set(gets).size, 5);
        } else {
          const reason = replace
            ? "fingerprint is already in use"
            : "binding changed";
          if (before) await has("Reloading Runtime trust");
          else await notice(reason);
          await hidden();
          await capture("pending");
          if (scenario === "navigate") {
            await page.getByRole("link", { name: "Runtimes", exact: true })
              .first().evaluate((link: HTMLAnchorElement) => {
                link.href = "/w/home-owner/settings/runtimes/other";
                link.click();
              });
            await has("Other");
          }
          if (scenario === "auth-change") {
            await page.evaluate(() =>
              localStorage.setItem(
                "yoi.browser-auth-generation",
                "fixture-change",
              )
            );
          }
          if (scenario === "whoami-change" || scenario === "reference-change") {
            changed = true;
          }
          hold.resolve();
          if (scenario === "navigate") {
            await capture("other");
            assert(
              !/conflict|SHA256:new|binding changed/i.test(
                await page.locator("body").innerText(),
              ),
            );
          } else if (changed || scenario === "auth-change") {
            if (before) await has("Your session changed");
            else await notice("Reload the page");
            if (changed) assert(checked);
            if (!before) {
              assert(!/binding changed/.test(await alerts.innerText()));
            }
            await hidden();
            await capture("session-changed");
          } else {
            const failed = ["failure", "wrong", "denied", "binding-mismatch"]
              .includes(scenario);
            if (failed) {
              if (before) await has("could not be reloaded");
              else await notice("Reload the page");
              await hidden();
              await capture("failed");
            } else {
              await has("SHA256:new");
              if (scenario === "member") {
                assertEquals(await button("Revoke trust").count(), 0);
              }
              if (!before && replace) {
                assertEquals(await page.locator("textarea").inputValue(), "");
              }
              await capture("fresh");
            }
            if (!before) {
              await notice(reason);
              assertEquals(
                await region.getByText(/Reload Runtime trust|has been reloaded/)
                  .count(),
                0,
              );
            }
            if (scenario === "after-change") {
              await switchAccount();
              await alerts.waitFor({ state: "detached" });
              await hidden();
              await capture("retired");
            }
          }
        }
        // 別タブ通知後のshell購読と遷移先の読取はこの操作に含めない。
        if (
          !normal && !late && scenario !== "navigate" &&
          scenario !== "after-change"
        ) {
          const count =
            ["wrong", "failure", "binding-mismatch", "auth-change"].includes(
                scenario,
              )
              ? 1
              : scenario === "denied"
              ? 2
              : 3;
          assertEquals(
            gets,
            [
              "/api/w/home-owner/runtimes/arcadia",
              "/api/w/home-owner/workspace",
              "/api/auth/whoami",
            ].slice(0, count),
          );
        }
        assertEquals(writes, [
          settings
            ? "POST /api/w/home-owner/runtimes/arcadia"
            : replace
            ? "POST /api/w/home-owner/runtimes"
            : "DELETE /api/w/home-owner/runtimes/arcadia/trust-key",
        ]);
      } finally {
        hold.resolve();
        earlier.resolve();
        await context.close();
      }
    }
  } finally {
    await Deno.writeTextFile(
      `${output}/review-context.json`,
      JSON.stringify({ before, captures }, null, 2),
    );
    await browser?.close();
    await stopOwnedProcesses(processes);
  }
});
