/// <reference lib="dom" />
import { assert, assertEquals } from "jsr:@std/assert@1.0.19";
import { chromium } from "npm:playwright@1.59.1";
import { startOwnedProcesses, stopOwnedProcesses } from "../../../../tools/web-ux/src/processes.ts";
import { sha256File } from "../../../../tools/web-ux/src/artifacts.ts";

// Real production build, HTTP fixture and multiplexer. The WebSocket adapter
// below models the selected-session server contract, not Backend authorization.
Deno.test("selected retained SubWorker conversation responsive visual review", async () => {
  const before = Deno.args.includes("--before");
  const root = new URL("../../../../", import.meta.url).pathname;
  const web = `${root}web/workspace/`;
  const output = `${web}.tmp-t923/visual/${before ? "before" : "after"}`;
  await Deno.mkdir(output, { recursive: true });
  const portListener = Deno.listen({ hostname: "127.0.0.1", port: 0 });
  const port = (portListener.addr as Deno.NetAddr).port;
  portListener.close();
  const base = `http://127.0.0.1:${port}`;
  const processes = await startOwnedProcesses([{
    id: "console-selected-fixture", command: Deno.execPath(), cwd: root,
    args: ["run", "--cached-only", "--allow-net", "--allow-read", "--allow-env=WEB_UX_BUILD_ROOT",
      "tools/web-ux/browser-tests/console_live_fixture_server.ts", String(port), "--sub-worker-restore"],
    env: { WEB_UX_BUILD_ROOT: `${web}${before ? ".tmp-t923/baseline/" : ""}build` },
    readyUrl: `${base}/health`, readyTimeoutMs: 10000,
  }], import.meta.filename!, `${output}/process-logs`, []);
  let browser: Awaited<ReturnType<typeof chromium.launch>> | undefined;
  const captures: unknown[] = [];
  try {
    const executablePath = Deno.args.find(arg => arg.startsWith("--chromium="))?.slice("--chromium=".length);
    browser = await chromium.launch({ headless: true, executablePath });
    for (const colorScheme of ["light", "dark"] as const) {
      for (const width of [1440, 768, 390]) {
        const context = await browser.newContext({ viewport: { width, height: 900 }, colorScheme, reducedMotion: "reduce" });
        const page = await context.newPage();
        page.setDefaultTimeout(7000);
        const errors: string[] = [];
        const expectedErrors: string[] = [];
        const subscriptions: unknown[] = [];
        page.on("pageerror", error => errors.push(String(error)));
        page.on("console", message => { if (message.type() === "error") errors.push(message.text()); });
        page.on("requestfailed", request => {
          const message = `${request.method()} ${request.url()} ${request.failure()?.errorText}`;
          if (request.url().endsWith("/workers") && request.failure()?.errorText === "net::ERR_ABORTED") expectedErrors.push(message);
          else errors.push(message);
        });
        let releaseSelected: (() => void) | undefined;
        page.on("response", response => { if (response.status() >= 400) errors.push(`HTTP ${response.status()} ${response.url()}`); });
        await page.routeWebSocket("**/protocol/ws", route => {
          const server = route.connectToServer();
          route.onMessage(data => {
            const frame = JSON.parse(String(data));
            if (frame.message?.method === "subscribe_events") subscriptions.push(frame.message.params.selector);
            server.send(data);
          });
          server.onMessage(data => {
            const frame = JSON.parse(String(data));
            const payload = frame.message?.payload;
            if (frame.message?.result === "subscribed" && payload.selector.topic === "worker_protocol") {
              const parent = payload.snapshot.data.events[0].data;
              const child = parent.internal_workers[0];
              const grandchild = { worker: { session_id: "saved-grandchild", parent_session_id: child.worker.session_id, name: "nested retained", kind: "sub_worker" },
                session: null, status: "stopped", state: null, in_flight: { blocks: [], commands: [] } };
              const failed = { worker: { session_id: "unavailable-saved-child", name: "unavailable saved Session", kind: "sub_worker" },
                session: null, status: "stopped", state: null, in_flight: { blocks: [], commands: [] } };
              if (!before && payload.selector.internal_session_id === "unavailable-saved-child") {
                route.send(JSON.stringify({ protocol_version: 2, frame: "response", message: { result: "subscription_rejected", payload: {
                  request_id: payload.request_id, code: "resource_not_found", message: "The saved SubWorker Session is unavailable. Parent conversation remains accessible.",
                } } }));
                return;
              }
              if (!before && payload.selector.internal_session_id) {
                const isGrandchild = payload.selector.internal_session_id === "saved-grandchild";
                payload.snapshot.data.events = [{ event: "internal_worker_snapshot", data: { snapshot: {
                  ...child, worker: isGrandchild ? grandchild.worker : child.worker,
                  status: "stopped", greeting: null, state: null,
                  session: isGrandchild
                    ? { ...child.session, entries: [{ ...child.session.entries[0], content: [{ kind: "text", text: "Grandchild retained history on its own subscription." }] }] }
                    : child.session,
                  internal_workers: isGrandchild ? [] : [grandchild],
                } } }];
              } else if (!before) {
                parent.internal_workers = [{ ...child, session: null, status: "stopped", in_flight: { blocks: [], commands: [] }, internal_workers: [grandchild] }, failed];
              }
            }
            if (!before && payload?.selector?.internal_session_id === "synthetic-readable-child-session" && frame.message?.result === "subscribed") {
              releaseSelected = () => route.send(JSON.stringify(frame));
            } else route.send(JSON.stringify(frame));
          });
        });
        const response = await page.goto(`${base}/w/console-live-review/workers/W-901-console-live-fixture/console`);
        assertEquals(response?.status(), 200);
        await page.getByRole("group", { name: "Worker transcript view" }).waitFor();
        await page.getByText(/unavailable-metadata-child-with-a-long-name/).waitFor();
        async function capture(state: string) {
          const path = `${output}/${colorScheme}-${width}-${state}.png`;
          await page.screenshot({ path, fullPage: true });
          const horizontalOverflow = await page.evaluate(() => document.documentElement.scrollWidth > innerWidth);
          captures.push({ state, colorScheme, width, route: page.url(), documentStatus: response?.status(),
            errors: [...errors], expectedErrors: [...expectedErrors], subscriptions: [...subscriptions],
            horizontalOverflow, accessibility: await page.locator("body").ariaSnapshot(), image: path, sha256: await sha256File(path) });
          assert(!horizontalOverflow, `${state} overflow at ${width}`);
          assertEquals(errors, []);
        }
        await capture("parent");
        await page.getByRole("button", { name: "healthy", exact: true }).click();
        if (!before) {
          await page.getByText("Loading conversation", { exact: true }).waitFor();
          await capture("loading");
          assert(releaseSelected); releaseSelected();
        }
        await page.getByText("Healthy retained Session remains available.", { exact: true }).waitFor();
        await capture("retained-child");
        if (!before) {
          await page.getByRole("button", { name: "healthy / nested retained", exact: true }).click();
          await page.getByText("Grandchild retained history on its own subscription.", { exact: true }).waitFor();
          await capture("grandchild");
          await page.getByRole("button", { name: "unavailable saved Session", exact: true }).click();
          await page.getByText("Conversation unavailable", { exact: true }).waitFor();
          await capture("unavailable");
          await page.getByRole("button", { name: "main", exact: true }).click();
          await page.getByText(/unavailable-metadata-child-with-a-long-name/).waitFor();
        }
        await context.close();
      }
    }
  } finally {
    await Deno.writeTextFile(`${output}/review-context.json`, JSON.stringify({ before, source: before ? "a353333c9" : "dirty T-923 Web", captures }, null, 2));
    await browser?.close();
    await stopOwnedProcesses(processes);
  }
});
