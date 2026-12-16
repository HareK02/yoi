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
Deno.test("Runtime removal separates receipt, current registration and navigation", async () => {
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
        ["stale", 390, "light"],
        ["success", 1440, "light"],
        ["changed", 390, "dark"],
        ["member", 768, "light"],
        ["denied", 1440, "light"],
        ["mismatch", 390, "light"],
        ["read-denied", 768, "dark"],
        ["missing", 390, "light"],
        ["session", 390, "dark"],
        ["preflight", 1440, "dark"],
      ] as const
    ) {
      if (before && !["wrong", "goto", "invalid"].includes(scenario)) continue;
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
          assertEquals(body.expected_binding_id, "binding-3");
          if (
            ["lost", "read-denied", "session", "missing"].includes(scenario)
          ) return route.abort();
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
          writes.length && scenario === "member" &&
          url.pathname.endsWith("/workspace")
        ) {
          const json = await (await route.fetch()).json();
          json.permissions.manage_runtimes = false;
          return route.fulfill({ json });
        }
        if (
          ((writes.length && scenario === "changed") ||
            (reads && scenario === "preflight")) &&
          url.pathname.endsWith("/whoami")
        ) {
          const json = await (await route.fetch()).json();
          json.authentication_reference = "second";
          json.actor.account_id = "second";
          return route.fulfill({ json });
        }
        if (!url.pathname.endsWith("/runtimes/arcadia")) {
          return route.continue();
        }
        reads++;
        if (
          writes.length &&
          (scenario === "missing" || scenario === "read-denied")
        ) {
          return route.fulfill({
            status: scenario === "missing" ? 404 : 403,
            body: "PRIVATE",
          });
        }
        const json = detail();
        if (scenario === "mismatch") json.trust_key.binding_id = "PRIVATE";
        if (writes.length && (scenario === "goto" || scenario === "stale")) {
          json.trust_key.binding_id =
            json.runtime.management.binding
              .binding_id =
              "PRIVATE-successor";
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
            overflow,
          });
          console.log(scenario, stage, reads, errors, overflow);
          if (!before) {
            assert(!/PRIVATE|binding-3/.test(snapshot));
            assert(!overflow);
          }
        }
        const button = (name: string) =>
          page.getByRole("button", { name, exact: true });
        if (scenario === "goto") {
          await page.evaluate(() => {
            // SvelteKitのgotoが遷移先を解決する段階で失敗させる。
            window.URL = class extends URL {
              constructor(input: string | URL, base?: string | URL) {
                if (
                  String(input) === "/w/home-owner/settings/runtimes"
                ) throw new Error("PRIVATE navigation");
                super(input, base);
              }
            };
          });
        }
        await page.getByLabel("Confirm Runtime ID").fill("arcadia");
        const remove = button("Remove Runtime registration");
        await remove.press("Enter");
        if ((before && scenario === "wrong") || scenario === "success") {
          await page.waitForURL(origin + "/w/home-owner/settings/runtimes");
          await capture("list");
        } else if (before) {
          await has(
            scenario === "goto"
              ? "PRIVATE navigation"
              : "Runtime removal failed (200)",
          );
          await capture("error");
        } else if (scenario === "preflight") {
          await has("Cannot verify access");
          await capture("changed");
          assertEquals(writes, []);
          continue;
        } else if (scenario === "mismatch") {
          await has("Reload before removal");
          await capture("stale");
          assertEquals(writes, []);
          continue;
        } else {
          const result = {
            wrong: "does not match",
            invalid: "invalid JSON",
            date: "Unexpected response format",
            hour: "Unexpected response format",
            lost: "No response",
            "read-denied": "No response",
            missing: "No response",
            session: "No response",
            rejected: "Request rejected",
            stale: "Request rejected",
            goto: "Registration removed",
            changed: "Cannot verify access",
            member: "Cannot verify access",
            denied: "Access denied",
          }[scenario];
          await has(result);
          if (scenario === "goto") await has("Could not open the Runtime list");
          if (["changed", "member", "denied"].includes(scenario)) {
            assert(
              !(await region.innerText()).includes("Registration removed"),
            );
          }
          await capture("result");
          assertEquals(await remove.count(), 0);
          if (scenario === "session") {
            const peer = await context.newPage();
            await peer.goto(origin + "/health");
            await peer.evaluate(() =>
              localStorage.setItem("yoi.browser-auth-generation", "second")
            );
            await has("Cannot verify access");
            assert(!(await region.innerText()).includes(result));
            await capture("hidden");
          } else if (scenario === "read-denied" || scenario === "missing") {
            await button("Check current registration").click();
            await has(
              scenario === "missing"
                ? "could not be verified"
                : "Cannot verify access",
            );
            assertEquals(
              (await region.innerText()).includes(result),
              scenario === "missing",
            );
            await capture("read");
          } else if (
            ["goto", "invalid", "lost", "wrong", "rejected", "stale"].includes(
              scenario,
            )
          ) {
            await button("Check current registration").click();
            await has(
              (scenario === "goto" || scenario === "stale")
                ? "different registration"
                : "original registration is present",
            );
            await has(result);
            await capture("read");
          }
        }
        assertEquals(writes, ["DELETE /api/w/home-owner/runtimes/arcadia"]);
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
