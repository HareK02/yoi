/// <reference lib="dom" />
import { assert, assertEquals } from "jsr:@std/assert@1.0.19";
import { chromium } from "npm:playwright@1.59.1";
import { controlProblem } from "../../src/lib/workspace/failure/runtime-control.test-fixtures.ts";
import { startOwnedProcesses, stopOwnedProcesses } from "../../../../tools/web-ux/src/processes.ts";

// Actual production shell and isolated synthetic API/stream. This proves browser
// rendering/interaction only, not Backend authorization or cancellation effects.
Deno.test("Console cancellation evidence, explicit next action and retained request history", async () => {
  const before = Deno.args.includes("--before");
  const executableFlag = Deno.args.indexOf("--browser-executable");
  const executablePath = executableFlag < 0 ? undefined : Deno.args[executableFlag + 1];
  const root = new URL("../../../../", import.meta.url).pathname;
  const output = `${root}target/web-ux/worker-cancel/${before ? "before" : "after"}`;
  await Deno.mkdir(output, { recursive: true });
  const listener = Deno.listen({ hostname: "127.0.0.1", port: 0 });
  const port = (listener.addr as Deno.NetAddr).port;
  listener.close();
  const base = `http://127.0.0.1:${port}`;
  const processes = await startOwnedProcesses([{
    id: "cancel-console-fixture", command: Deno.execPath(),
    args: ["run", "--allow-net", "--allow-read", `${root}tools/web-ux/browser-tests/console_live_fixture_server.ts`, String(port), `${root}web/workspace/build`],
    readyUrl: `${base}/health`, readyTimeoutMs: 10000,
  }], import.meta.filename!, `${output}/process-logs`, []);
  const records: unknown[] = [];
  try {
    const browser = await chromium.launch({ headless: true, executablePath });
    try {
      for (const theme of ["light", "dark"] as const) for (const width of [1440, 768, 390]) {
        const context = await browser.newContext({ viewport: { width, height: 900 }, colorScheme: theme, reducedMotion: "reduce" });
        try {
          const page = await context.newPage();
          page.setDefaultTimeout(5000);
          const errors: string[] = [];
          const frames: string[] = [];
          page.on("websocket", socket => {
            socket.on("framereceived", event => { if (frames.length < 3) frames.push(String(event.payload)); });
          });
          const expected: string[] = [];
          const mutations: string[] = [];
          const lookups: string[] = [];
          page.on("pageerror", error => errors.push(String(error)));
          page.on("console", message => {
            if (message.type() === "error") {
              // The first API request deliberately returns a typed 409 refusal.
              if (message.text().includes("409")) expected.push(message.text());
              else errors.push(message.text());
            }
          });
          page.on("requestfailed", request => {
            if (request.method() === "GET" && request.failure()?.errorText === "net::ERR_ABORTED") expected.push(`superseded GET ${new URL(request.url()).pathname}`);
            else errors.push(`${request.method()} ${request.url()} ${request.failure()?.errorText}`);
          });
          await page.route("**/api/w/console-live-review/runtimes/runtime-a/workers/worker-a", async route => {
            const response = await route.fetch();
            await route.fulfill({ json: { ...await response.json(), restore_observation_token: `fence-${mutations.length}` } });
          });
          await page.route("**/cancel{,/outcome}", async route => {
            const body = route.request().postData()!;
            const request = JSON.parse(body);
            if (new URL(route.request().url()).pathname.endsWith("/outcome")) {
              lookups.push(body);
              return route.fulfill({ json: { request_id: request.request_id, replayed: false, outcome: { state: "not_found" } } });
            }
            mutations.push(body);
            if (mutations.length === 1) {
              return route.fulfill({ status: 409, contentType: "application/problem+json", json: controlProblem("cancel_observation_stale") });
            }
            return route.fulfill({ json: { request_id: request.request_id, replayed: false,
              outcome: { state: "unconfirmed", cause: "command_acknowledgement_timed_out", stage: "command_observation",
                command: { kind: "unconfirmed", command: "cancel", command_id: 900719, delivery: "unknown", reason: "timed_out" } } } });
          });
          const control = await fetch(`${base}/fixture-control`, { method: "POST", body: JSON.stringify({ submit: "hold" }) });
          await control.body?.cancel();
          const response = await page.goto(`${base}/w/console-live-review/workers/W-901-console-live-fixture/console`);
          assertEquals(response?.status(), 200);
          await page.locator(".cm-content[contenteditable=true]").waitFor();
          try { await page.getByText("Ready. Choose a Feature", { exact: false }).waitFor(); }
          catch (error) { console.log({ frames }); throw error; }
          const originalMethods = (await (await fetch(`${base}/fixture-state`)).json()).methods.length;
          await page.locator(".cm-content").click();
          await page.keyboard.type("Keep this isolated synthetic run active for cancellation review");
          await page.keyboard.press("Control+Enter");
          await page.waitForFunction(async count => (await (await fetch("/fixture-state")).json()).methods.slice(count).some((item: { method: string }) => item.method === "submit"), originalMethods);
          const acceptance = await fetch(`${base}/fixture-control`, { method: "POST", body: JSON.stringify({ accept_pending: true }) });
          await acceptance.body?.cancel();
          try { await page.getByRole("button", { name: before ? "Stop Worker" : "Cancel current turn", exact: true }).waitFor(); }
          catch (error) {
            console.log(JSON.stringify({ errors, dom: await page.locator("body").ariaSnapshot(), fixture: await (await fetch(`${base}/fixture-state`)).json() }));
            throw error;
          }
          async function capture(state: string) {
            const filename = `${theme}-${width}-${state}.png`;
            await page.screenshot({ path: `${output}/${filename}`, fullPage: true });
            const sha256 = Array.from(new Uint8Array(await crypto.subtle.digest("SHA-256", await Deno.readFile(`${output}/${filename}`)))).map(v => v.toString(16).padStart(2, "0")).join("");
            records.push({ theme, width, state, filename, sha256, browser: browser.version(), executablePath, documentStatus: response?.status(),
              errors: [...errors], expected: [...expected], mutations: mutations.length, lookups: lookups.length,
              overflow: await page.evaluate(() => document.documentElement.scrollWidth > innerWidth),
              accessibility: await page.locator("body").ariaSnapshot() });
          }
          await page.getByRole("button", { name: before ? "Stop Worker" : "Cancel current turn", exact: true }).click();
          if (before) {
            await capture("stop-without-retained-result");
          } else {
            await page.getByRole("button", { name: "Allow a new cancellation", exact: true }).waitFor();
            await capture("pre-admission-refusal");
            await page.getByRole("button", { name: "Check cancellation outcome", exact: true }).click();
            assertEquals(lookups, [mutations[0]]);
            await page.getByRole("button", { name: "Allow a new cancellation", exact: true }).click();
            assertEquals(mutations.length, 1);
            await page.getByRole("button", { name: before ? "Stop Worker" : "Cancel current turn", exact: true }).click();
            await page.getByText("command_acknowledgement_timed_out", { exact: false }).first().waitFor();
            await capture("unconfirmed-with-original-history");
            assertEquals(mutations.length, 2);
            assert(JSON.parse(mutations[0]).request_id !== JSON.parse(mutations[1]).request_id);
          }
          assertEquals(errors, []);
        } finally { await context.close(); }
      }
    } finally { await browser.close(); }
  } finally {
    await Deno.writeTextFile(`${output}/review-context.json`, JSON.stringify(records, null, 2));
    await stopOwnedProcesses(processes);
  }
});
