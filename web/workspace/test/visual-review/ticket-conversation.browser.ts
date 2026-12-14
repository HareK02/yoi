import { chromium } from "npm:playwright@1.59.1";
import { loadScenario } from "../../../../tools/web-ux/src/scenario.ts";
import {
  startOwnedProcesses,
  stopOwnedProcesses,
} from "../../../../tools/web-ux/src/processes.ts";

// Production shell against synthetic HTTP data: not evidence of Backend authorization,
// notification delivery or real Subject/model processing.
const phase = Deno.args[0] ?? "after";
const scenarioPath =
  new URL("./ticket-conversation.json", import.meta.url).pathname;
const scenario = await loadScenario(scenarioPath);
function port() {
  const listener = Deno.listen({ hostname: "127.0.0.1", port: 0 });
  const value = (listener.addr as Deno.NetAddr).port;
  listener.close();
  return value;
}
const upstream = port();
let proxy = port();
while (proxy === upstream) proxy = port();
scenario.processes![0].args![4] = String(upstream);
scenario.processes![0].readyUrl = `http://127.0.0.1:${upstream}/health`;
scenario.processes![1].args![3] = String(proxy);
scenario.processes![1].args![4] = `http://127.0.0.1:${upstream}`;
scenario.processes![1].readyUrl = `http://127.0.0.1:${proxy}/health`;
const output =
  new URL(`../../.svelte-kit/ticket-conversation/${phase}/`, import.meta.url).pathname;
await Deno.mkdir(output, { recursive: true });
const processes = await startOwnedProcesses(
  scenario.processes!,
  scenarioPath,
  output + "process-logs",
  [],
);
const browser = await chromium.launch({
  headless: true,
  ...(Deno.env.get("CHROMIUM_EXECUTABLE_PATH")
    ? { executablePath: Deno.env.get("CHROMIUM_EXECUTABLE_PATH") }
    : {}),
}).catch(async (error) => {
  await stopOwnedProcesses(processes);
  throw error;
});
const captures: unknown[] = [];
try {
  for (const width of [1440, 768, 390]) {
    const reset = await fetch(`http://127.0.0.1:${upstream}/fixture-control`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ reset: true }),
    });
    if (!reset.ok) throw new Error("Fixture reset failed");
    await reset.body?.cancel();
    const context = await browser.newContext({
      viewport: { width, height: 900 },
      colorScheme: "light",
      reducedMotion: "reduce",
    });
    const page = await context.newPage();
    page.setDefaultTimeout(10000);
    const pageErrors: string[] = [],
      consoleErrors: string[] = [],
      requestFailures: string[] = [],
      writes: string[] = [];
    page.on("pageerror", (error) => pageErrors.push(error.message));
    page.on("console", (message) => {
      if (message.type() === "error") consoleErrors.push(message.text());
    });
    page.on(
      "requestfailed",
      (request) =>
        requestFailures.push(
          `${request.method()} ${
            new URL(request.url()).pathname
          }: ${request.failure()?.errorText}`,
        ),
    );
    page.on("request", (request) => {
      if (["POST", "PUT", "DELETE"].includes(request.method()) || request.url().includes("assignment-tracking")) {
        writes.push(new URL(request.url()).pathname);
      }
    });
    const response = await page.goto(
      `http://127.0.0.1:${proxy}/w/tickets/tickets/T-2`,
    );
    await page.locator(".ticket-timeline").waitFor();
    await page.locator(".ticket-participants li").first().waitFor();
    if (phase === "after") {
      if (
        await page.locator(".ticket-handling").count() ||
        await page.getByText("Legacy handling and assignment history", { exact: true }).count() ||
        await page.getByRole("button", { name: "Change responsible Subject" }).count()
      ) throw new Error("Active assignment surface remains");
      await page.getByLabel("Actions for initial post").click();
      await page.getByRole("button", { name: "Reply", exact: true }).click();
      const input = page.getByRole("textbox", { name: "Comment", exact: true });
      await input.fill("@");
      await page.getByRole("option").first().waitFor();
      await input.press("ArrowDown");
      await input.press("Enter");
      await input.press("End");
      await input.press("@");
      await page.getByRole("option").first().waitFor();
      await page.getByRole("button", { name: "Load more people" }).click();
      await page.getByRole("option").nth(2).waitFor();
      const options = await page.getByRole("option").allTextContents();
      if (options.length < 3) {
        throw new Error("Multi-person candidates missing");
      }
      await input.press("ArrowDown");
      await input.press("ArrowDown");
      await input.press("Enter");
      await input.press("End");
      await input.press(" ");
      await input.press("@");
      await page.getByRole("option").first().waitFor();
      await input.press("Escape");
      if (await page.getByRole("listbox").count()) {
        throw new Error("Escape did not dismiss mentions");
      }
      await input.press("Backspace");
      await input.press("End");
      await input.press("Tab");
      if ((await page.locator(".mention-recipients li").count()) !== 2) {
        throw new Error("Two explicit recipients not retained");
      }
      await input.scrollIntoViewIfNeeded();
    }
    const image = `${width}.png`;
    const screenshot = await page.screenshot({
      path: output + image,
      fullPage: true,
    });
    const imageHash = Array.from(
      new Uint8Array(
        await crypto.subtle.digest("SHA-256", new Uint8Array(screenshot)),
      ),
      (byte) => byte.toString(16).padStart(2, "0"),
    ).join("");
    const overflow = await page.evaluate<boolean>(
      "document.documentElement.scrollWidth > innerWidth",
    );
    captures.push({
      phase,
      route: "/w/tickets/tickets/T-2",
      persona: "synthetic member",
      width,
      theme: "light",
      documentStatus: response?.status(),
      image,
      imageHash,
      overflow,
      pageErrors,
      consoleErrors,
      requestFailures,
      writes,
      accessibility: await page.locator("main").first().ariaSnapshot(),
    });
    if (phase === "after") {
      const request = page.waitForRequest((request) =>
        request.url().endsWith("/conversation-comments") &&
        request.method() === "POST"
      );
      await page.getByRole("button", { name: "Add comment", exact: true })
        .click();
      const payload = (await request).postDataJSON();
      if (
        payload.mentions.length !== 2 ||
        payload.mentions.some((identity: { kind: string }) =>
          identity.kind !== "subject"
        ) || !payload.reply_to
      ) throw new Error("Reply must carry two explicitly selected Subjects");
      await page.getByText(
        "Comment saved. Notification delivery and replies are separate.",
        { exact: true },
      ).waitFor();
      if (
        writes.some((path) =>
          /assignment-answer|assignment-tracking|assignments\/orchestrator/.test(path)
        )
      ) throw new Error("Retired assignment request emitted");
    }
    await context.close();
    if (overflow || pageErrors.length || consoleErrors.length || requestFailures.length) {
      throw new Error(`Browser regression at ${width}`);
    }
  }
} finally {
  await Deno.writeTextFile(
    output + "review-context.json",
    JSON.stringify(captures, null, 2),
  );
  await browser.close();
  await stopOwnedProcesses(processes);
}
console.log(`Captured ${captures.length} ${phase} views in ${output}`);
