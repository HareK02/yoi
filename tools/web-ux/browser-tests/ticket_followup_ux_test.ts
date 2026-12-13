import { assertEquals } from "jsr:@std/assert@1.0.19";
import { chromium } from "npm:playwright@1.59.1";
import { loadScenario } from "../src/scenario.ts";
import { startOwnedProcesses, stopOwnedProcesses } from "../src/processes.ts";

// 実static UIと隔離loopback fixtureの操作検証。Backend認可・永続保存の証拠とは分ける。
Deno.test("Ticket reading and row resource actions stay usable at desktop and touch widths", async () => {
  const before = Deno.args.includes("before");
  const output = new URL(`../../../target/web-ux/t958-followup-${before ? "before" : "after"}/`, import.meta.url).pathname;
  await Deno.mkdir(output, { recursive: true });
  const scenarioPath = new URL("../scenarios/tickets.json", import.meta.url).pathname;
  const scenario = await loadScenario(scenarioPath);
  const listener = Deno.listen({ hostname: "127.0.0.1", port: 0 });
  const port = (listener.addr as Deno.NetAddr).port;
  listener.close();
  const base = `http://127.0.0.1:${port}`;
  scenario.processes![0].args![4] = String(port);
  scenario.processes![0].readyUrl = `${base}/health`;
  const processes = await startOwnedProcesses(scenario.processes!, scenarioPath, output + "logs", []);
  const captures: unknown[] = [];
  let browser: Awaited<ReturnType<typeof chromium.launch>> | null = null;
  try {
    browser = await chromium.launch({ headless: true, executablePath: Deno.env.get("WEB_UX_CHROMIUM_EXECUTABLE") });
    for (const [theme, width] of (["light", "dark"] as const).flatMap(theme => [1440, 768, 390].map(width => [theme, width] as const))) {
      const context = await browser.newContext({ viewport: { width, height: 900 }, colorScheme: theme, hasTouch: width === 390, reducedMotion: "reduce" });
      const page = await context.newPage();
      page.setDefaultTimeout(8_000);
      const errors = { pageErrors: [] as string[], consoleErrors: [] as string[], httpErrors: [] as string[], requestFailures: [] as string[] };
      page.on("pageerror", e => errors.pageErrors.push(e.message));
      page.on("console", m => { if (m.type() === "error") errors.consoleErrors.push(m.text()); });
      page.on("requestfailed", r => errors.requestFailures.push(`${r.method()} ${new URL(r.url()).pathname}: ${r.failure()?.errorText}`));
      page.on("response", r => { if (r.status() >= 400) errors.httpErrors.push(`${r.status()} ${new URL(r.url()).pathname}`); });
      await (await fetch(`${base}/fixture-control`, { method: "POST", body: JSON.stringify({ reset: true }) })).json();
      const response = await page.goto(`${base}/w/tickets/tickets/T-2`);
      await page.locator(".ticket-participants li").first().waitFor();
      const capture = async (state: string) => {
        const image = `${theme}-${width}-${state}.png`;
        const bytes = await page.screenshot({ path: output + image, fullPage: true });
        const sha256 = [...new Uint8Array(await crypto.subtle.digest("SHA-256", new Uint8Array(bytes)))].map(v => v.toString(16).padStart(2, "0")).join("");
        const overflow = await page.evaluate("document.documentElement.scrollWidth > innerWidth");
        captures.push({ image, sha256, width, theme, state, route: page.url(), documentStatus: response?.status(), overflow, ...structuredClone(errors), snapshot: await page.locator("body").ariaSnapshot() });
        assertEquals(overflow, false);
      };
      await capture("reading");
      if (!before) {
        assertEquals(await page.getByRole("textbox", { name: "Post reference", exact: true }).count(), 0);
        assertEquals(await page.getByRole("button", { name: "Refresh history", exact: true }).count(), 0);
        assertEquals(await page.getByRole("button", { name: "Reply", exact: true }).count(), 0);
        await page.route("**/api/w/tickets/repositories", async route => {
          const wire = await (await route.fetch()).json();
          wire.items.push(...["docs", "extra"].map(repository_key => ({ ...wire.items[0], repository_key })));
          await route.fulfill({ json: wire });
        });
        const targets = [{ repository_key: "main", ref_selector: "develop", access: "read_write" }, { repository_key: "docs", ref_selector: null, access: "read_only" }];
        await fetch(`${base}/api/w/tickets/tickets/T-2`, { method: "PATCH", body: JSON.stringify({ target: { action: "set", targets } }) });
        await page.reload();
        const resources = page.getByRole("region", { name: "Repository resources", exact: true });
        await resources.getByText("docs", { exact: true }).waitFor();
        const row = (key: string) => resources.locator("li").filter({ has: page.locator("strong").filter({ hasText: new RegExp(`^${key}$`) }) });
        const trigger = row("main").getByRole("button", { name: "Edit resource main", exact: true });
        await trigger.focus();
        await trigger.press("Enter");
        await resources.getByRole("textbox", { name: "Ref selector", exact: true }).fill("work/one-row");
        assertEquals(await resources.getByRole("textbox").count(), 1);
        assertEquals(await row("docs").getByText("Ref not specified", { exact: true }).count(), 1);
        await capture("one-row-edit");
        await resources.getByRole("button", { name: "Cancel", exact: true }).click();
        await row("main").getByRole("button", { name: "Edit resource main", exact: true }).click();
        await resources.getByRole("textbox").fill("work/saved-row");
        await resources.getByRole("button", { name: "Save resource", exact: true }).click();
        await resources.getByText("work/saved-row", { exact: true }).waitFor();
        const stored = () => fetch(`${base}/api/w/tickets/tickets/T-2`).then(r => r.json());
        assertEquals((await stored()).targets, [{ ...targets[0], ref_selector: "work/saved-row" }, targets[1]]);
        await resources.getByRole("button", { name: "Add repository resource", exact: true }).click();
        await resources.getByRole("combobox", { name: "Repository", exact: true }).selectOption("main");
        assertEquals(await resources.getByRole("button", { name: "Add resource", exact: true }).isDisabled(), true);
        await resources.getByRole("combobox", { name: "Repository", exact: true }).selectOption("extra");
        await resources.getByRole("textbox").fill("new-resource");
        await resources.getByRole("button", { name: "Add resource", exact: true }).click();
        await resources.getByText("extra", { exact: true }).waitFor();
        assertEquals((await stored()).targets.length, 3);
        const remove = row("docs").getByRole("button", { name: "Remove resource docs", exact: true });
        if (width === 390) await remove.tap(); else await remove.click();
        await row("docs").waitFor({ state: "detached" });
        assertEquals((await stored()).targets.map((target: { repository_key: string }) => target.repository_key), ["main", "extra"]);
        await row("main").getByRole("button", { name: "Edit resource main", exact: true }).click();
        await resources.getByRole("textbox").fill("failed-draft");
        await page.route("**/api/w/tickets/tickets/*", route => route.request().method() === "PATCH" ? route.fulfill({ status: 403, json: { message: "Permission denied" } }) : route.continue());
        await resources.getByRole("button", { name: "Save resource", exact: true }).click();
        await resources.getByRole("alert").waitFor();
        assertEquals(await resources.getByRole("alert").textContent().then(text => text?.includes("403")), true);
        assertEquals(await resources.getByRole("textbox").inputValue(), "failed-draft");
        await capture("resource-denied-draft");
        await resources.getByRole("button", { name: "Cancel", exact: true }).click();
        assertEquals((await stored()).targets[0].ref_selector, "work/saved-row");

        await page.goto(`${base}/w/tickets/tickets/T-900`);
        const own = page.locator('[id="ticket-post-discussion-rin"] article');
        const other = page.getByRole("article", { name: "Discussion post", exact: true }).filter({ hasText: "The comparison is ready for review" });
        await own.waitFor();
        assertEquals(await page.getByRole("button", { name: "Reply", exact: true }).count(), 0);
        assertEquals(await page.getByRole("link", { name: "Link to this post", exact: true }).count(), 0);
        await capture("conversation-reading");
        const actions = own.locator("summary");
        await actions.focus();
        await actions.press("Enter");
        await own.getByRole("button", { name: "Reply", exact: true }).waitFor();
        await capture("post-actions-keyboard");
        await own.getByRole("button", { name: "Reply", exact: true }).click();
        const comment = page.getByRole("textbox", { name: "Comment", exact: true });
        await comment.fill("Reply draft preserved while reading");
        await page.getByRole("button", { name: "Cancel reply", exact: true }).waitFor();
        if (width === 390) await other.locator("summary").tap();
        else await other.locator("summary").click();
        assertEquals(await other.getByRole("button", { name: "Edit post", exact: true }).count(), 0);
        await other.getByRole("button", { name: "Reply", exact: true }).waitFor();
        await own.getByRole("button", { name: "Edit post", exact: true }).click();
        await own.getByRole("textbox", { name: "Post body", exact: true }).fill("Owner revised comparison note");
        await own.getByRole("button", { name: "Save post", exact: true }).click();
        await own.getByText("Owner revised comparison note", { exact: true }).waitFor();
        assertEquals(await comment.inputValue(), "Reply draft preserved while reading");
        await capture("own-edit-reply-draft");
        await page.getByRole("button", { name: "Cancel reply", exact: true }).click();
        assertEquals(await comment.inputValue(), "Reply draft preserved while reading");
        assertEquals(errors.pageErrors, []);
        assertEquals(errors.httpErrors.every(error => error.startsWith("403 ")), true);
        assertEquals(errors.consoleErrors.every(error => error.includes("403")), true);
        assertEquals(errors.requestFailures.every(error => error.endsWith("net::ERR_ABORTED")), true);
      }
      await context.close();
    }
  } finally {
    await Deno.writeTextFile(output + "review-context.json", JSON.stringify(captures, null, 2));
    await browser?.close();
    await stopOwnedProcesses(processes);
  }
});
