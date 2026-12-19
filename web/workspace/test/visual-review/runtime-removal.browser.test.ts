/// <reference lib="dom" />
import { detail } from "./runtime-detail-fixture.ts";
import { assert, assertEquals } from "jsr:@std/assert@1.0.19";
import { chromium } from "npm:playwright@1.59.1";
import {
  startOwnedProcesses,
  stopOwnedProcesses,
} from "../../../../tools/web-ux/src/processes.ts";
import { sha256File } from "../../../../tools/web-ux/src/artifacts.ts";

// 本番buildと合成HTTPを接続する。Backendの認証・所有証明・永続化の検証ではない。
// --before は変更前buildの目視証拠だけを採取し、新機能の成功とは扱わない。
Deno.test("Runtime removal uses one DELETE and reports only failures", async () => {
  const before = Deno.args.includes("--before");
  const root = new URL("../../../../", import.meta.url).pathname;
  const output = `${root}target/web-ux/runtime-removal/${
    before ? "before" : "after"
  }`;
  await Deno.mkdir(output, { recursive: true });
  const listener = Deno.listen({ hostname: "127.0.0.1", port: 0 });
  const port = (listener.addr as Deno.NetAddr).port;
  listener.close();
  const origin = `http://127.0.0.1:${port}`;
  const processes = await startOwnedProcesses(
    [{
      id: "runtime-removal-fixture",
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
        ["wrong", 1440, "light"],
        ["goto", 390, "dark"],
        ["invalid", 768, "light"],
        ["date", 390, "dark"],
        ["hour", 768, "light"],
        ["lost", 390, "light"],
        ["rejected", 768, "dark"],
        ["registry", 1440, "light"],
        ["default", 768, "dark"],
        ["successor", 1440, "light"],
        ["truncated", 768, "light"],
        ["stale", 390, "light"],
        ["success", 1440, "light"],
        ["member", 768, "light"],
        ["denied", 1440, "light"],
        ["mismatch", 390, "light"],
        ["session", 390, "dark"],
        ["preflight", 1440, "dark"],
      ] as const
    ) {
      if (
        before &&
        !["success", "goto", "rejected", "lost", "denied"].includes(scenario)
      ) continue;
      const context = await browser.newContext({
        viewport: { width, height: 900 },
        colorScheme: theme,
      });
      const page = await context.newPage();
      context.setDefaultTimeout(5000);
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
      const writes: string[] = [];
      let reads = 0;
      await page.route("**/*", async (route) => {
        const req = route.request(), url = new URL(req.url());
        if (url.origin !== origin) return route.abort();
        if (!url.pathname.startsWith("/api/")) return route.continue();
        if (req.method() !== "GET") {
          writes.push(`${req.method()} ${url.pathname}`);
          const body = req.postDataJSON();
          if (scenario === "successor") {
            assertEquals(body.expected_binding_id, `generation-${reads}`);
            if (url.pathname.endsWith("/trust-key")) {
              return route.fulfill({
                status: 409,
                json: { error: "stale_binding", message: "PRIVATE" },
              });
            }
          } else assertEquals(body.expected_binding_id, "binding-3");
          assert(body.operation_id);
          if (scenario === "lost" || scenario === "successor") {
            return route.abort();
          }
          if (scenario === "session") {
            await page.evaluate(() =>
              localStorage.setItem("yoi.browser-auth-generation", "second")
            );
          }
          if (scenario === "registry" || scenario === "default") {
            return route.fulfill({
              status: 409,
              json: {
                error: "Conflict",
                message: scenario === "default"
                  ? "Runtime binding conflict: runtime_removal_config_reference_blocked"
                  : "Runtime binding conflict: runtime_removal_active_worker_blocked",
                diagnostics: [],
              },
            });
          }
          if (scenario === "truncated") {
            return route.fulfill({
              status: 409,
              contentType: "application/json",
              body: '{"error":"stale_binding",',
            });
          }
          if (scenario === "invalid") {
            return route.fulfill({
              contentType: "application/json",
              body: "{PRIVATE",
            });
          }
          if (scenario === "stale") {
            return route.fulfill({
              status: 409,
              json: {
                error: "stale_binding",
                message: "PRIVATE binding-3",
                diagnostics: [],
              },
            });
          }
          if (scenario === "rejected") {
            return route.fulfill({
              status: 409,
              json: {
                error: "Conflict",
                message: "PRIVATE",
                diagnostics: [{
                  code: "runtime_removal_active_worker_blocked",
                  severity: "error",
                  message: "PRIVATE",
                }],
              },
            });
          }
          if (scenario === "denied") {
            return route.fulfill({
              status: 403,
              json: { error: "Forbidden", message: "PRIVATE", diagnostics: [] },
            });
          }
          const completed = scenario === "date"
            ? "2026-02-31T00:00:01+00:00"
            : "2028-02-29T09:00:01.123456789+09:00";
          return route.fulfill({
            json: {
              operation_id: scenario === "wrong"
                ? "PRIVATE"
                : body.operation_id,
              workspace_id: "home-owner",
              runtime_id: "arcadia",
              binding_removed: true,
              runtime_registration_removed: true,
              state: "succeeded",
              created_at: scenario === "hour"
                ? "2026-01-31T24:00:00Z"
                : "2028-02-29T00:00:00Z",
              updated_at: completed,
              completed_at: completed,
            },
          });
        }
        if (
          scenario === "member" &&
          url.pathname.endsWith("/workspace")
        ) {
          const json = await (await route.fetch()).json();
          json.permissions.manage_runtimes = false;
          return route.fulfill({ json });
        }
        if (url.pathname.endsWith("/runtimes")) {
          return route.fulfill({
            json: {
              workspace_id: "home-owner",
              items: [],
              limit: 200,
              source: "fixture",
              diagnostics: [],
            },
          });
        }
        if (url.pathname.endsWith("/runtime-enrollments")) {
          return route.fulfill({ json: { items: [] } });
        }
        if (url.pathname.endsWith("/settings/signing-identity")) {
          return route.fulfill({
            json: {
              identity: {
                workspace_id: "home-owner",
                key_id: "fixture",
                algorithm: "ed25519",
                state: "pending_provisioning",
                created_at: "2026-09-01T12:00:00Z",
              },
            },
          });
        }
        if (!url.pathname.endsWith("/runtimes/arcadia")) {
          return route.continue();
        }
        reads++;
        const json = detail();
        if (scenario === "successor") {
          json.runtime.label = `Runtime ${reads}`;
          json.endpoint = `https://r${reads}.example.test`;
          json.trust_key.binding_id =
            json.runtime.management.binding
              .binding_id =
              `generation-${reads}`;
          json.recent_audit = [];
        }
        if (scenario === "mismatch") json.trust_key.binding_id = "PRIVATE";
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
            overflow,
          });
          console.log(scenario, stage, reads, errors, overflow);
          if (!before) {
            assert(!/PRIVATE|binding-3|generation-\d/.test(snapshot));
            assert(!overflow);
          }
        }
        const button = (name: string) =>
          page.getByRole("button", { name, exact: true });
        const alerts = page.locator(".workspace-alert");
        const remove = button("Remove Runtime registration");
        if (scenario === "member") {
          await has("Identity and binding");
          assertEquals(await remove.count(), 0);
          await capture("readonly");
          assertEquals(writes, []);
          continue;
        }
        const edit = button("Edit Runtime");
        const save = button("Save Runtime settings");
        const label = page.getByLabel("Label", { exact: true });
        const endpoint = page.getByLabel("Endpoint", { exact: true });
        async function loadSuccessor(number: number) {
          await button("Revoke trust").click();
          await region.getByRole("heading", {
            name: `Runtime ${number}`,
            exact: true,
          }).waitFor();
          assertEquals(await save.count(), 0);
          await edit.click();
          assertEquals(await label.inputValue(), `Runtime ${number}`);
          assertEquals(
            await endpoint.inputValue(),
            `https://r${number}.example.test`,
          );
        }
        if (scenario === "successor") {
          await loadSuccessor(2);
          await label.fill("Edited 2");
        }
        if (
          ["stale", "rejected", "registry", "lost", "truncated", "default"]
            .includes(
              scenario,
            )
        ) {
          await edit.click();
          await label.fill("Old label");
          assert(await save.isEnabled());
        }
        const confirmation = page.getByLabel("Confirm Runtime ID");
        await confirmation.fill("another");
        assert(await remove.isDisabled());
        await confirmation.fill("arcadia");
        await remove.focus();
        if (["success", "goto", "rejected"].includes(scenario)) {
          await capture("ready");
        }
        // gotoのURL解決を境界にし、遷移先が開始する通常のGETは数えない。
        await page.evaluate((scenario) => {
          const trace: string[] = [];
          const send = window.fetch;
          window.fetch = (input, init) => {
            const req = new Request(input, init);
            trace.push(req.method + " " + new URL(req.url).pathname);
            return send(input, init);
          };
          Object.assign(window, { trace });
          window.URL = class extends URL {
            constructor(input: string | URL, base?: string | URL) {
              if (String(input) === "/w/home-owner/settings/runtimes") {
                trace.push("goto");
                if (scenario === "goto") throw new Error("PRIVATE navigation");
              }
              super(input, base);
            }
          };
          if (scenario === "preflight") {
            localStorage.setItem("yoi.browser-auth-generation", "second");
          }
        }, scenario);
        if (scenario === "lost") {
          await remove.evaluate((el: HTMLElement) => {
            el.click();
            el.click();
          });
        } else await remove.press("Enter");
        if (scenario === "success") {
          await page.waitForURL(origin + "/w/home-owner/settings/runtimes");
          await page.getByText("No Runtimes are visible.").waitFor();
          assertEquals(await alerts.count(), 0);
          await capture("list");
        } else if (before) {
          await has(
            ({
              goto: "Could not open",
              denied: "Access denied",
              lost: "No response",
            } as Record<string, string>)[scenario] ?? "Request rejected",
          );
          await capture("result");
        } else {
          const result = {
            wrong: "does not match",
            invalid: "invalid JSON",
            date: "Unexpected response format",
            hour: "Unexpected response format",
            lost: "No response",
            rejected: "active Workers",
            registry: "active Workers",
            default: "default Runtime",
            successor: "No response",
            truncated:
              "Removal unconfirmed (HTTP 409). Response contains invalid JSON",
            stale: "registration changed",
            goto: "Registration removed",
            denied: "Access denied",
            session: "session changed",
            preflight: "session changed",
            mismatch: "Reload before removal",
          }[scenario];
          await alerts.getByText(result, { exact: false }).waitFor();
          assertEquals(await alerts.count(), 1);
          if (scenario === "goto") {
            assert(
              (await alerts.innerText()).includes(
                "Could not open the Runtime list",
              ),
            );
          } else {
            assert(
              !(await alerts.innerText()).includes("Registration removed"),
            );
          }
          assertEquals(await button("Check current registration").count(), 0);
          assertEquals(await button("Check access").count(), 0);
          if (["denied", "preflight", "session", "stale"].includes(scenario)) {
            assert(!(await region.innerText()).includes("SHA256:current"));
          } else if (scenario !== "goto") {
            await has("Identity and binding");
          }
          await capture("result");
          if (scenario === "stale") {
            assertEquals(await edit.count(), 0);
            assertEquals(await save.count(), 0);
            assertEquals(await remove.count(), 0);
          } else if (scenario === "rejected" || scenario === "registry") {
            assert(await save.isEnabled());
            assertEquals(await label.inputValue(), "Old label");
            await label.fill("New label");
            assert(await button("Test").isEnabled());
            assertEquals(await confirmation.inputValue(), "");
            assert(await remove.isDisabled());
          } else if (
            ["lost", "truncated", "default", "successor"].includes(scenario)
          ) {
            assert(await save.isDisabled());
            assert(await remove.isDisabled());
            // Enter等のform送信も描画上のdisabledだけでなく入口で拒否する。
            await save.evaluate((el: HTMLButtonElement) =>
              el.form!.requestSubmit()
            );
            if (scenario !== "successor") {
              await button("Cancel").click();
              assert(await edit.isDisabled());
            }
          } else if (await remove.count() && scenario !== "mismatch") {
            if (await confirmation.isEnabled()) {
              await confirmation.fill("arcadia");
            }
            assert(await remove.isDisabled());
          }
        }
        const trace = await page.evaluate(() =>
          (window as Window & typeof globalThis & { trace: string[] }).trace
        );
        const calls = trace.includes("goto")
          ? trace.slice(0, trace.indexOf("goto"))
          : trace;
        console.log(scenario, calls);
        const expected = ["preflight", "mismatch"].includes(scenario)
          ? []
          : ["DELETE /api/w/home-owner/runtimes/arcadia"];
        // 最初のtrust競合は削除通信の計測前。次の競合で取得するCにもBの編集を持ち越さない。
        if (scenario === "successor") {
          const revoke = "DELETE /api/w/home-owner/runtimes/arcadia/trust-key";
          await loadSuccessor(3);
          assert(await save.isEnabled());
          await capture("fresh");
          assertEquals(writes, [revoke, ...expected, revoke]);
        } else assertEquals(writes, expected);
        assertEquals(
          trace.includes("goto"),
          scenario === "success" || scenario === "goto",
        );
        if (!before) assertEquals(calls, expected);
        // 別タブの認証変更による共通購読の再接続は削除の通信に含めない。
        // 通知と旧詳細が消え、変更後もDELETEを再送しないことは別に検証する。
        if (!before && scenario === "lost") {
          const peer = await context.newPage();
          await peer.goto(origin + "/health");
          await peer.evaluate(() =>
            localStorage.setItem("yoi.browser-auth-generation", "second")
          );
          await alerts.filter({ hasText: "No response" }).waitFor({
            state: "detached",
          });
          await alerts.getByText("Your session changed. Reload the page.")
            .waitFor();
          assertEquals(await remove.count(), 0);
          assert(!(await region.innerText()).includes("SHA256:current"));
          await capture("hidden");
          assertEquals(writes, expected);
        }
      } finally {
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
