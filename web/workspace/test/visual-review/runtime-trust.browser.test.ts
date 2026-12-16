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
Deno.test("Runtime trust distinguishes conflict and fresh reads", async () => {
  const before = Deno.args.includes("--before");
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
        ["success", 768, "light"],
        ["failure", 390, "light"],
        ["member", 768, "dark"],
        ["denied", 1440, "dark"],
        ["wrong", 390, "dark"],
        ["auth-change", 390, "dark"],
        ["navigate", 768, "light"],
      ] as const
    ) {
      const page = await browser.newPage({
        viewport: { width, height: 900 },
        colorScheme: theme,
      });
      page.setDefaultTimeout(5000);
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
      const writes: string[] = [];
      const replace = scenario === "replace" || scenario === "success" ||
        scenario === "wrong";
      const normal = scenario === "replace" || scenario === "revoke";
      let reads = 0;
      await page.route("**/*", async (route) => {
        const req = route.request(), url = new URL(req.url());
        if (url.origin !== origin) return route.abort();
        if (!url.pathname.startsWith("/api/")) return route.continue();
        if (req.method() !== "GET") {
          writes.push(`${req.method()} ${url.pathname}`);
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
        if (url.pathname.endsWith("/workspace") && writes.length) {
          if (scenario === "denied") {
            await hold.promise;
            return route.fulfill({ status: 403, body: "PRIVATE" });
          }
          if (scenario === "member") {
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
        if (++reads > 1) {
          if (!normal) await hold.promise;
          if (scenario === "failure" && reads === 2) {
            return route.fulfill({ status: 503, body: "PRIVATE" });
          }
          if (scenario === "wrong") json.runtime.runtime_id = "different";
          json.trust_key.fingerprint = "SHA256:new";
          json.recent_audit = [];
          if (scenario === "revoke") {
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
            overflow,
          });
          console.log(scenario, stage, reads, errors, overflow);
          if (!before) {
            assert(!snapshot.includes("PRIVATE"));
            assert(!overflow);
          }
        }
        const button = (name: string) =>
          page.getByRole("button", { name, exact: true });
        if (replace) {
          await page.getByLabel("Runtime public key", { exact: true }).fill(
            `yoi-ed25519-pub:v1:${"A".repeat(43)}`,
          );
          await has("sha256:66687");
          await button("Replace trusted key").click();
        } else await button("Revoke trust").click();
        if (normal) {
          await has("SHA256:new");
          await has(
            replace
              ? "The trusted Runtime key was replaced."
              : "Workspace trust was revoked.",
          );
          await capture("normal");
        } else {
          await has(before ? "has been reloaded" : "Reloading Runtime trust");
          if (!before) {
            assert(
              !/has been reloaded|SHA256:current|PRIVATE/.test(
                await region.innerText(),
              ),
            );
          }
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
          hold.resolve();
          if (scenario === "navigate") {
            await capture("other");
            assert(!/conflict|SHA256:new/i.test(await region.innerText()));
          } else if (before) {
            await page.locator(".deferred-refresh").waitFor({
              state: "hidden",
            });
            await capture("settled");
          } else {
            if (
              ["failure", "wrong", "denied", "auth-change"].includes(scenario)
            ) {
              await has("could not be reloaded");
              await button("Reload Runtime trust").focus();
              await capture("failed");
              assert(
                !/has been reloaded|SHA256:|Revoke trust/.test(
                  await region.innerText(),
                ),
              );
              if (scenario === "failure") await page.keyboard.press("Enter");
            }
            if (["failure", "member", "success"].includes(scenario)) {
              await has("has been reloaded");
              await has("SHA256:new");
              if (scenario === "member") {
                assertEquals(await button("Revoke trust").count(), 0);
              }
              await capture("fresh");
            }
            await has(
              replace ? "fingerprint is already in use" : "binding changed",
            );
          }
        }
        assertEquals(writes, [
          replace
            ? "POST /api/w/home-owner/runtimes"
            : "DELETE /api/w/home-owner/runtimes/arcadia/trust-key",
        ]);
      } finally {
        hold.resolve();
        await page.close();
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
function runtime() {
  return {
    management: {
      built_in: false,
      config_managed: true,
      removable: false,
      endpoint_configured: true,
      token_ref_configured: false,
      binding: {
        binding_id: "binding-3",
        revoked_at: null,
      },
    },
    runtime_id: "arcadia",
    label: "Arcadia",
    kind: "remote",
    status: "started",
    source: {
      kind: "remote_http",
      status: "active",
      identity_authority: "server_runtime_configuration",
      note: "Configured by Server authority",
    },
    host_ids: ["host-a"],
    worker_creation_available: true,
    os: "linux",
    arch: "x86_64",
    diagnostics: [],
  };
}

function detail() {
  return {
    workspace_id: "home-owner",
    runtime: runtime(),
    endpoint: "https://runtime.example.test",
    trust_key: {
      status: "active",
      fingerprint: "SHA256:current",
      binding_id: "binding-3",
      created_at: "2026-09-01T12:00:00Z",
      updated_at: "2026-09-01T13:00:00Z",
      revoked_at: null,
    },
    recent_audit: [{
      action: "created",
      actor_account_id: "account-a",
      old_fingerprint: null,
      new_fingerprint: "SHA256:current",
      binding_id: "binding-3",
      at: "2026-09-01T13:00:00Z",
    }],
  };
}
