import { chromium } from "npm:playwright@1.59.1";
import { loadScenario } from "../../../../tools/web-ux/src/scenario.ts";
import {
  startOwnedProcesses,
  stopOwnedProcesses,
} from "../../../../tools/web-ux/src/processes.ts";

const scenarioPath =
  new URL("./subject-handling-light.json", import.meta.url).pathname;
const scenario = await loadScenario(scenarioPath);
function port() {
  const socket = Deno.listen({ hostname: "127.0.0.1", port: 0 });
  const port = (socket.addr as Deno.NetAddr).port;
  socket.close();
  return port;
}
const upstream = port(), projection = port(), proxy = port();
scenario.processes![0].args![4] = String(upstream);
scenario.processes![0].readyUrl = `http://127.0.0.1:${upstream}/health`;
scenario.processes![1].args![3] = String(projection);
scenario.processes![1].args![4] = `http://127.0.0.1:${upstream}`;
scenario.processes![1].readyUrl = `http://127.0.0.1:${projection}/health`;
scenario.processes!.push({
  id: "notifications",
  command: "deno",
  cwd: "../..",
  args: [
    "run",
    "--allow-net",
    "test/visual-review/user-notifications-fixture.ts",
    String(proxy),
    `http://127.0.0.1:${projection}`,
  ],
  readyUrl: `http://127.0.0.1:${proxy}/health`,
});
const output =
  new URL("../../.svelte-kit/t972/after/", import.meta.url).pathname;
await Deno.mkdir(output, { recursive: true });
const processes = await startOwnedProcesses(
  scenario.processes!,
  scenarioPath,
  output + "process-logs",
  [],
);
let browser;
const captures: unknown[] = [];
async function control(command: unknown) {
  const response = await fetch(
    `http://127.0.0.1:${proxy}/notification-control`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(command),
    },
  );
  await response.body?.cancel();
  if (!response.ok) throw new Error("Fixture control failed");
}
try {
  browser = await chromium.launch({
    headless: true,
    ...(Deno.env.get("CHROMIUM_EXECUTABLE_PATH")
      ? { executablePath: Deno.env.get("CHROMIUM_EXECUTABLE_PATH") }
      : {}),
  });
  for (const width of [1440, 768, 390]) {
    for (const colorScheme of ["light", "dark"] as const) {
      await control({ reset: true });
      const context = await browser.newContext({
        viewport: { width, height: 900 },
        colorScheme,
        reducedMotion: "reduce",
        hasTouch: width === 390,
      });
      const page = await context.newPage();
      page.setDefaultTimeout(10000);
      const pageErrors: string[] = [],
        consoleErrors: string[] = [],
        requests: string[] = [],
        writes: string[] = [],
        failedResponses: { path: string; status: number }[] = [];
      page.on("pageerror", (error) => pageErrors.push(error.message));
      page.on("console", (message) => {
        if (message.type() === "error") consoleErrors.push(message.text());
      });
      page.on("response", (response) => {
        if (response.status() >= 400) {
          failedResponses.push({
            path: new URL(response.url()).pathname,
            status: response.status(),
          });
        }
      });
      page.on("request", (request) => {
        const path = new URL(request.url()).pathname;
        if (path.includes("user-notifications")) requests.push(path);
        if (
          request.method() === "POST" && path.includes("user-notifications")
        ) writes.push(path);
      });
      const response = await page.goto(
        `http://127.0.0.1:${proxy}/w/tickets/tickets/T-2`,
      );
      const bell = page.getByRole("button", { name: /^Notifications/ });
      await bell.waitFor();
      await page.getByRole("button", {
        name: "Notifications (unread in loaded history)",
        exact: true,
      }).waitFor();
      const beforeFocus = requests.length;
      await page.evaluate(async () => {
        window.dispatchEvent(new Event("focus"));
        await new Promise(requestAnimationFrame);
      });
      if (requests.length !== beforeFocus) {
        throw new Error("Window focus fetched notifications");
      }
      await bell.focus();
      await page.keyboard.press("Enter");
      const dialog = page.getByRole("dialog", {
        name: "Notifications",
        exact: true,
      });
      await dialog.waitFor();
      async function captureState(state: string) {
        const image = `${width}-${colorScheme}-${state}.png`;
        const bytes = await page.screenshot({
          path: output + image,
          fullPage: true,
        });
        const imageHash = Array.from(
          new Uint8Array(
            await crypto.subtle.digest("SHA-256", new Uint8Array(bytes)),
          ),
          (byte) => byte.toString(16).padStart(2, "0"),
        ).join("");
        captures.push({
          state,
          route: new URL(page.url()).pathname,
          persona: "synthetic User member",
          width,
          colorScheme,
          documentStatus: response?.status(),
          image,
          imageHash,
          accessibility: await dialog.ariaSnapshot(),
          pageErrors,
          consoleErrors,
          failedResponses,
        });
      }
      await page.waitForFunction(() =>
        document.querySelectorAll(".notification-panel li").length === 3 &&
        !document.querySelector('.notification-panel [role="status"]')
      );
      if (writes.length) {
        throw new Error("Opening/fetching notifications marked them read");
      }
      await page.keyboard.press("Escape");
      if (
        !await bell.evaluate((element) => element === document.activeElement)
      ) throw new Error("Escape did not restore bell focus");
      if (width === 390) await bell.tap();
      else await bell.click();
      const markRead = page.getByRole("button", {
        name: "Mark notification in T-900 as read",
      }).first();
      if (width === 390) await markRead.tap();
      else await markRead.click();
      await page.getByText("Read", { exact: true }).waitFor();
      if (writes.length !== 1) {
        throw new Error("Read must be one explicit exact-item action");
      }
      const image = `${width}-${colorScheme}.png`,
        bytes = await page.screenshot({ path: output + image, fullPage: true });
      const imageHash = Array.from(
        new Uint8Array(
          await crypto.subtle.digest("SHA-256", new Uint8Array(bytes)),
        ),
        (byte) => byte.toString(16).padStart(2, "0"),
      ).join("");
      const overflow = await page.evaluate(() =>
        document.documentElement.scrollWidth > innerWidth
      );
      captures.push({
        route: "/w/tickets/tickets/T-2",
        persona: "synthetic User member",
        width,
        colorScheme,
        documentStatus: response?.status(),
        image,
        imageHash,
        overflow,
        pageErrors,
        consoleErrors,
        failedResponses,
        accessibility: await dialog.ariaSnapshot(),
        requests: [...requests],
        writes: [...writes],
      });
      if (overflow || pageErrors.length) {
        throw new Error(`Rendered regression at ${width}/${colorScheme}`);
      }
      await page.getByRole("button", {
        name: "Close notifications",
        exact: true,
      }).click();
      await control({ disconnect: true, add: 45 });
      await bell.click();
      if ((width === 1440 || width === 390) && colorScheme === "light") {
        await page.getByText(/Disconnected|Connecting notifications/).waitFor();
        await captureState("disconnected");
      }
      await control({ resumeSockets: true, quiet: true });
      await page.waitForFunction(
        () => document.querySelectorAll(".notification-panel li").length === 48,
        { timeout: 15000 },
      );
      if (writes.length !== 1) {
        throw new Error("Reconnect acknowledged human reads");
      }
      if ((width === 1440 || width === 390) && colorScheme === "light") {
        await page.getByRole("link", { name: "Mention in T-900" }).first()
          .click();
        await page.waitForURL(/T-900\?post=discussion-rin/);
        await page.getByText("I checked the current deployment notes.", {
          exact: false,
        }).waitFor();
        await bell.click();
        await page.getByRole("button", {
          name: "Close notifications",
          exact: true,
        }).click();
        await control({ failed: true });
        await bell.click();
        await page.getByRole("alert").filter({
          hasText: "Notifications could not be loaded",
        }).waitFor();
        await captureState("failed");
        await control({ failed: false, quiet: width !== 390 });
        if (width !== 390) {
          await page.getByRole("button", {
            name: "Retry notifications",
            exact: true,
          }).click();
        }
        await page.waitForFunction(() =>
          document.querySelectorAll(".notification-panel li").length === 48 &&
          !document.querySelector('.notification-panel [role="alert"]')
        );
        if (
          writes.length !== 1 ||
          await page.getByText("Unread", { exact: true }).count() !== 47
        ) {
          throw new Error(
            "Recovery lost unread history or acknowledged human reads",
          );
        }
      }
      if ((width === 1440 || width === 390) && colorScheme === "light") {
        await page.getByRole("button", {
          name: "Close notifications",
          exact: true,
        }).click();
        await control({ hold: true, quiet: true });
        await bell.click();
        await page.getByText("Loading notifications…", { exact: true })
          .waitFor();
        await captureState("loading");
        await control({ hold: false, quiet: true });
        await page.waitForFunction(() =>
          document.querySelectorAll(".notification-panel li").length > 0 &&
          !document.querySelector(`.notification-panel [role="status"]`)
        );
        await page.getByRole("button", {
          name: "Close notifications",
          exact: true,
        }).click();
        await control({ empty: true, quiet: true });
        await bell.click();
        await page.getByText("No notifications.", { exact: true }).waitFor();
        await captureState("empty");
      }
      if (
        failedResponses.some((response) =>
          !(response.status === 503 &&
            response.path.endsWith("/user-notifications"))
        )
      ) {
        throw new Error(
          `Unexpected failed response: ${JSON.stringify(failedResponses)}`,
        );
      }
      await context.close();
    }
  }
} finally {
  await Deno.writeTextFile(
    output + "review-context.json",
    JSON.stringify(captures, null, 2),
  );
  await browser?.close();
  await stopOwnedProcesses(processes);
}
console.log(
  `PASS ${captures.length} rendered views and notification interactions; synthetic boundaries only. Artifacts: ${output}`,
);
