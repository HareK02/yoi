// 実Runtime/SQLite/Workspace WSを持つRust connected fixtureから呼ぶ。
// Web shellの周辺APIだけを補い、Worker GETとnative WSは実Backendへ接続する。
// 認証自体の試験ではなく、順序付き観測からSidebar描画までを検証する。
import type {
  SubscriptionFrame,
  SubscriptionWorker,
} from "../src/lib/generated/protocol.ts";
import { chromium } from "npm:playwright@1.59.1";
import {
  startOwnedProcesses,
  stopOwnedProcesses,
} from "../../../tools/web-ux/src/processes.ts";

const [backend, workspace, runtimeId, workerId, artifact] = Deno.args;
if (!backend || !workspace || !runtimeId || !workerId || !artifact) {
  throw new Error(
    "Expected isolated Backend URL, Workspace/Worker identity and artifact directory",
  );
}
const root = new URL("../../../", import.meta.url).pathname;
await Deno.mkdir(artifact, { recursive: true });
const listener = Deno.listen({ hostname: "127.0.0.1", port: 0 });
const port = (listener.addr as Deno.NetAddr).port;
listener.close();
const base = `http://127.0.0.1:${port}`;
const processes = await startOwnedProcesses(
  [{
    id: "worker-observation-web",
    command: Deno.execPath(),
    args: [
      "run",
      "--allow-net",
      "--allow-read",
      `${root}tools/web-ux/browser-tests/workspace_home_fixture_server.ts`,
      String(port),
      `${root}web/workspace/build`,
    ],
    readyUrl: `${base}/health`,
    readyTimeoutMs: 10000,
  }],
  import.meta.filename!,
  `${artifact}/process-logs`,
  [],
);
const records: unknown[] = [];
let ownedBrowser: Awaited<ReturnType<typeof chromium.launch>> | undefined;
const terminate = () => {
  void (async () => {
    try {
      await ownedBrowser?.close();
    } finally {
      await stopOwnedProcesses(processes);
      Deno.exit(124);
    }
  })();
};
Deno.addSignalListener("SIGTERM", terminate);
try {
  const browser = ownedBrowser = await chromium.launch({
    headless: true,
    executablePath: Deno.env.get("WEB_UX_CHROMIUM_EXECUTABLE"),
  });
  try {
    const page = await browser.newPage({
      viewport: { width: 1440, height: 900 },
      reducedMotion: "reduce",
    });
    page.setDefaultTimeout(8000);
    const errors: string[] = [];
    let latestWire: SubscriptionWorker | undefined;
    const wire: SubscriptionFrame[] = [];
    const row = page.locator(
      ".worker-nav-item[data-worker-actions=" +
        JSON.stringify(runtimeId + ":" + workerId) + "]",
    );
    page.on("websocket", (socket) => {
      const expected = backend.replace("http:", "ws:") + "/api/w/" + workspace +
        "/protocol/ws";
      if (socket.url() !== expected) {
        errors.push("unexpected native WebSocket URL");
        return;
      }
      let subscriptionId: string | null = null;
      socket.on("framereceived", (event) => {
        try {
          const frame = JSON.parse(String(event.payload)) as SubscriptionFrame;
          let workers: SubscriptionWorker[] = [];
          if (
            frame.frame === "response" && frame.message.result === "subscribed"
          ) {
            if (
              frame.message.payload.selector.topic !== "workspace_workers" ||
              frame.message.payload.snapshot.topic !== "workers"
            ) throw Error("unexpected native snapshot");
            subscriptionId = frame.message.payload.subscription_id;
            workers = frame.message.payload.snapshot.data.workers;
          } else if (
            frame.frame === "event" && frame.message.event === "event"
          ) {
            if (
              !subscriptionId ||
              frame.message.data.subscription_id !== subscriptionId
            ) throw Error("native event outside snapshot lifetime");
            if (frame.message.data.payload.event === "worker_upserted") {
              workers = [frame.message.data.payload.data.worker];
            }
          }
          for (const worker of workers) {
            if (
              worker.runtime_id === runtimeId && worker.worker_id === workerId
            ) {
              if (worker.workspace_id !== workspace) {
                throw Error("native Worker Workspace mismatch");
              }
              latestWire = worker;
            }
          }
          wire.push(frame);
        } catch (error) {
          errors.push(String(error));
        }
      });
    });
    page.on("pageerror", (error) => errors.push(String(error)));
    page.on("console", (message) => {
      if (message.type() === "error") errors.push(message.text());
    });
    page.on("requestfailed", (request) => {
      if (request.failure()?.errorText !== "net::ERR_ABORTED") {
        errors.push(`${request.failure()?.errorText} ${request.url()}`);
      }
    });
    // URLだけを隔離Backendへ向ける。frameの生成/変換/配送は代替しない。
    await page.addInitScript(({ backend, workspace }) => {
      const NativeWebSocket = window.WebSocket;
      window.WebSocket = class extends NativeWebSocket {
        constructor(
          ...[url, protocols]: ConstructorParameters<typeof NativeWebSocket>
        ) {
          const target = new URL(url);
          if (target.pathname !== `/api/w/${workspace}/protocol/ws`) {
            throw new Error("unexpected Workspace socket path");
          }
          target.host = new URL(backend).host;
          target.protocol = "ws:";
          super(target, protocols);
        }
      };
    }, { backend, workspace });
    await page.route("**/api/w/*/workers", async (route) => {
      const response = await route.fetch({
        url: `${backend}/api/w/${workspace}/workers`,
      });
      await route.fulfill({ response });
    });
    await page.route("**/api/w/*/workspace", async (route) => {
      const response = await route.fetch();
      await route.fulfill({
        json: {
          ...await response.json(),
          display_name: "Connected observation",
        },
      });
    });
    const control = async (state: string) => {
      const response = await fetch(`${backend}/t942-fixture/${state}`, {
        method: "POST",
      });
      if (!response.ok) {
        throw new Error(
          `Fixture transition ${state} failed: ${response.status}`,
        );
      }
    };
    const openSidebar = async () => {
      const show = page.getByRole("button", {
        name: "Show sidebar",
        exact: true,
      });
      await show.or(page.locator(".worker-nav-item").first()).first().waitFor();
      if (await show.isVisible()) await show.click();
      await row.waitFor();
    };
    const capture = async (
      name: string,
      availability: string,
      state?: string,
    ) => {
      if (
        !latestWire || latestWire.availability !== availability ||
        (state && latestWire.state !== state)
      ) {
        throw new Error(
          "render did not follow the expected native Worker observation",
        );
      }
      const screenshot = `${name}.png`;
      const bytes = await page.screenshot({
        path: `${artifact}/${screenshot}`,
        fullPage: true,
      });
      records.push({
        name,
        screenshot,
        workerId,
        runtimeId,
        latestWire,
        browser: browser.version(),
        errors: [...errors],
        sha256: Array.from(
          new Uint8Array(
            await crypto.subtle.digest("SHA-256", new Uint8Array(bytes)),
          ),
        ).map((b) => b.toString(16).padStart(2, "0")).join(""),
        accessibility: await page.locator("body").ariaSnapshot(),
      });
    };
    const document = await page.goto(`${base}/w/${workspace}`);
    if (document?.status() !== 200) throw new Error("Web document failed");
    await openSidebar();
    await row.getByLabel("Idle", { exact: true }).waitFor();
    await capture("quiet-created-idle", "observed", "idle");
    await control("running");
    await row.getByRole("img", { name: "Running", exact: true }).waitFor();
    await capture("runtime-running", "observed", "running");
    await control("idle");
    await row.getByLabel("Idle", { exact: true }).waitFor();
    await capture("runtime-idle", "observed", "idle");
    await control("disconnect");
    await row.getByLabel("Idle", { exact: true }).waitFor({
      state: "detached",
    });
    if (await row.getByRole("img", { name: "Running", exact: true }).count()) {
      throw new Error("Unavailable inferred Running");
    }
    await capture("runtime-unconfirmed", "unavailable");
    await control("reconnect");
    await row.getByLabel("Idle", { exact: true }).waitFor();
    await capture("runtime-reregistered-idle", "observed", "idle");
    await page.reload();
    await openSidebar();
    await row.getByLabel("Idle", { exact: true }).waitFor();
    await capture("browser-reconnected-idle", "observed", "idle");
    await Deno.writeTextFile(
      `${artifact}/native-frames.json`,
      JSON.stringify(wire, null, 2),
    );
    if (errors.length) throw new Error(errors.join("\n"));
  } finally {
    await browser.close();
  }
} finally {
  Deno.removeSignalListener("SIGTERM", terminate);
  try {
    await Deno.writeTextFile(
      `${artifact}/review-context.json`,
      JSON.stringify(records, null, 2),
    );
  } finally {
    const diagnostics = await stopOwnedProcesses(processes);
    if (diagnostics.length) throw new Error(JSON.stringify(diagnostics));
  }
}
console.log(`Connected Runtime/DB/Web/sidebar states: ${records.length}`);
