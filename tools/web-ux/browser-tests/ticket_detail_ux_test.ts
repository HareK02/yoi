import { assert, assertEquals } from "jsr:@std/assert@1.0.19";
import { chromium, type Page } from "npm:playwright@1.59.1";
import { loadScenario } from "../src/scenario.ts";
import { startOwnedProcesses, stopOwnedProcesses } from "../src/processes.ts";

// 本番static UIと既存loopback fixtureを使い、入力からHTTP送信・再取得までを確認する。
// 認証・永続保存・通知配送そのものは実Backend検証ではない。
Deno.test("Ticket detail tasks: inline mentions, participants, resource editing, assignment, tags and mutation-driven hierarchy update", async () => {
  const scenarioPath = new URL("../scenarios/tickets.json", import.meta.url).pathname;
  const scenario = await loadScenario(scenarioPath);
  const listener = Deno.listen({ hostname: "127.0.0.1", port: 0 });
  const port = (listener.addr as Deno.NetAddr).port;
  listener.close();
  const base = `http://127.0.0.1:${port}`;
  const output = new URL("../../../target/web-ux/t958-after/", import.meta.url).pathname;
  await Deno.mkdir(output, { recursive: true });
  scenario.processes![0].args![4] = String(port);
  scenario.processes![0].readyUrl = `${base}/health`;
  const processes = await startOwnedProcesses(scenario.processes!, scenarioPath, output + "logs", []);
  const captures: unknown[] = [];
  const browser = await chromium.launch({ headless: true, executablePath: Deno.env.get("WEB_UX_CHROMIUM_EXECUTABLE") });
  const started = performance.now();
  async function capture(page: Page, width: number, theme: string, state: string, errors: object, documentStatus: number | null) {
    const image = `${theme}-${width}-${state}.png`;
    const bytes = await page.screenshot({ path: output + image });
    const sha256 = [...new Uint8Array(await crypto.subtle.digest("SHA-256", new Uint8Array(bytes)))].map((byte) => byte.toString(16).padStart(2, "0")).join("");
    const overflow = await page.evaluate("document.documentElement.scrollWidth > innerWidth");
    captures.push({ image, sha256, width, theme, state, route: page.url(), documentStatus, browser: browser.version(), overflow, ...errors, snapshot: await page.locator("body").ariaSnapshot() });
    assertEquals(overflow, false);
  }
  try {
    for (const theme of ["light", "dark"] as const) {
      for (const width of [1440, 768, 390]) {
        const context = await browser.newContext({ viewport: { width, height: 900 }, colorScheme: theme, reducedMotion: "reduce" });
        const page = await context.newPage();
        page.setDefaultTimeout(8_000);
        const errors = { pageErrors: [] as string[], consoleErrors: [] as string[], httpErrors: [] as string[], requestFailures: [] as string[] };
        let documentStatus: number | null = null;
        page.on("pageerror", (error) => errors.pageErrors.push(error.message));
        page.on("console", (message) => { if (message.type() === "error") errors.consoleErrors.push(message.text()); });
        page.on("requestfailed", (request) => errors.requestFailures.push(`${request.method()} ${new URL(request.url()).pathname}: ${request.failure()?.errorText}`));
        page.on("response", (response) => { if (response.request().isNavigationRequest()) documentStatus = response.status(); if (response.status() >= 400) errors.httpErrors.push(`${response.status()} ${new URL(response.url()).pathname}`); });
        let childrenReads = 0;
        await page.route("**/api/w/tickets/tickets/**", async (route) => {
          const url = new URL(route.request().url());
          if (url.pathname.endsWith("/children")) {
            const more = url.searchParams.has("cursor");
            const refreshed = !more && ++childrenReads > 1;
            return route.fulfill({ json: { parent_ticket_id: "internal-T-2", items: [{ id: more ? "child-2" : refreshed ? "child-3" : "child-1", resource_key: more ? "T-12" : refreshed ? "T-13" : "T-11", title: more ? "Next child" : refreshed ? "Updated child" : "First child", state: "open", closure_reason: null }], has_more: !more && !refreshed, next_cursor: !more && !refreshed ? "more" : null } });
          }
          // Read/mutation responses share fixture permissions; this does not prove Backend authorization.
          if ((["GET", "PATCH"].includes(route.request().method()) && /^\/api\/w\/tickets\/tickets\/[^/]+$/.test(url.pathname)) || (route.request().method() === "POST" && url.pathname.endsWith("/show"))) {
            const response = await route.fetch();
            const wire = await response.json();
            wire.action_eligibility.can_set_parent = true;
            return route.fulfill({ json: wire });
          }
          return route.continue();
        });
        try {
          await fetch(`${base}/fixture-control`, { method: "POST", body: JSON.stringify({ reset: true }) });
          await page.goto(`${base}/w/tickets/tickets/T-2`);
          await page.locator(".ticket-participants").locator("li").filter({ hasText: "Mika" }).first().waitFor();
          assert(await page.locator(".ticket-participants").evaluate((element) => element.getBoundingClientRect().top < 900));
          assertEquals(await page.locator(".ticket-thread-composer .ticket-participants").count(), 0);
          assertEquals(await page.getByText("Evidence at a glance", { exact: true }).count(), 0);
          assertEquals(await page.getByText(/Involvement records only/).count(), 0);
          assertEquals(await page.getByRole("button", { name: "Reread parent", exact: true }).count(), 0);
          assertEquals(await page.getByRole("button", { name: "Refresh children", exact: true }).count(), 0);
          await capture(page, width, theme, "initial", errors, documentStatus);

          const hierarchy = page.getByRole("region", { name: "Parent and children", exact: true });
          await hierarchy.getByRole("button", { name: "Show more children", exact: true }).click();
          await hierarchy.getByRole("link", { name: /T-12 Next child/ }).waitFor();
          await hierarchy.getByRole("link", { name: /T-11 First child/ }).waitFor();
          const input = page.getByRole("textbox", { name: "Comment", exact: true });
          await input.fill("Hello @Mi");
          await page.getByRole("option", { name: "Mika Subject · subject-mika-a", exact: true }).waitFor();
          await page.getByRole("button", { name: "Load more people", exact: true }).click();
          await page.getByRole("option", { name: "Mika Subject · subject-mika-b", exact: true }).waitFor();
          await input.focus();
          await input.dispatchEvent("compositionstart");
          await input.dispatchEvent("keydown", { key: "Enter", isComposing: true, keyCode: 229 });
          assertEquals(await page.getByRole("list", { name: "Mentions", exact: true }).count(), 0);
          await input.dispatchEvent("compositionend");
          await input.press("ArrowDown");
          await capture(page, width, theme, "mentions", errors, documentStatus);
          await input.press("Enter");
          assertEquals(await input.inputValue(), "Hello @Mika ");
          const mentions = page.getByRole("list", { name: "Mentions", exact: true });
          await mentions.getByText("Subject · subject-mika-a", { exact: true }).waitFor();
          await input.press("End");
          await input.pressSequentially("@Mi");
          await page.getByRole("option", { name: "Mika Subject · subject-mika-b", exact: true }).click();
          assertEquals(await mentions.getByRole("button").count(), 2);
          await mentions.getByRole("button", { name: "Remove mention Mika Subject · subject-mika-a", exact: true }).click();
          assertEquals(await input.inputValue(), "Hello  @Mika ");
          assertEquals(await mentions.getByRole("button").count(), 1);
          const sent = page.waitForRequest((request) => request.method() === "POST" && request.url().endsWith("/conversation-comments"));
          await page.getByRole("button", { name: "Add comment", exact: true }).click();
          assertEquals((await sent).postDataJSON().mentions, [{ kind: "subject", subject_id: "subject-mika-b" }]);
          await page.getByRole("status").filter({ hasText: "Comment saved." }).waitFor();
          assertEquals(await input.inputValue(), "");

          const resources = page.getByRole("region", { name: "Repository resources", exact: true });
          await resources.locator('summary[aria-label="Actions for resource main"]').click();
          await resources.getByRole("button", { name: "Edit resource", exact: true }).click();
          await resources.getByRole("textbox", { name: "Ref selector", exact: true }).fill("work/ux-draft");
          assertEquals(await resources.locator(".ticket-resource-summary").count(), 1);
          assertEquals(await resources.getByRole("textbox", { name: "Ref selector", exact: true }).count(), 1);
          await capture(page, width, theme, "resources", errors, documentStatus);
          await resources.getByRole("button", { name: "Cancel", exact: true }).click();
          await resources.getByText("develop", { exact: true }).waitFor();
          await resources.locator('summary[aria-label="Actions for resource main"]').click();
          await resources.getByRole("button", { name: "Edit resource", exact: true }).click();
          await resources.getByRole("textbox", { name: "Ref selector", exact: true }).fill("work/ux-verified");
          await resources.getByRole("button", { name: "Save resource", exact: true }).click();
          await resources.getByText("work/ux-verified", { exact: true }).waitFor();

          const handling = page.locator(".ticket-handling");
          assertEquals(await handling.getByRole("button", { name: "Replace assignment", exact: true }).count(), 0);
          await handling.getByRole("button", { name: "Change responsible Subject", exact: true }).click();
          await handling.getByRole("combobox", { name: "Subject", exact: true }).selectOption("subject-other");
          await capture(page, width, theme, "assignment", errors, documentStatus);
          await handling.getByRole("button", { name: "Cancel", exact: true }).click();
          assertEquals(await handling.getByRole("combobox", { name: "Subject", exact: true }).count(), 0);
          await handling.getByText("Subject: subject-fixture", { exact: true }).waitFor();

          const tags = page.locator(".ticket-tags");
          await tags.getByRole("button", { name: "Edit tags", exact: true }).click();
          const search = tags.getByRole("searchbox", { name: "Search tags", exact: true });
          await search.fill("UI");
          await tags.getByRole("checkbox", { name: "UI", exact: true }).check();
          await search.fill("Investigation");
          const investigation = tags.getByRole("checkbox", { name: "Investigation", exact: true });
          await investigation.focus();
          await investigation.press("Space");
          await investigation.press("Space");
          await search.fill("no such tag");
          await tags.getByText("No matching tags.", { exact: true }).waitFor();
          assertEquals(await tags.getByRole("button", { name: /Remove .* from selection/ }).count(), 2);
          await capture(page, width, theme, "tags", errors, documentStatus);
          await tags.getByRole("button", { name: "Cancel", exact: true }).click();
          assertEquals(await tags.getByRole("searchbox").count(), 0);
          await tags.getByRole("button", { name: "Edit tags", exact: true }).click();
          await tags.getByRole("searchbox", { name: "Search tags", exact: true }).fill("UI");
          await tags.getByRole("checkbox", { name: "UI", exact: true }).check();
          await tags.getByRole("button", { name: "Save classification", exact: true }).click();
          await tags.getByRole("status").filter({ hasText: "Tag operation saved." }).waitFor();
          await tags.locator('[aria-label="Current tags"]').getByText("UI", { exact: true }).waitFor();
          await tags.getByRole("button", { name: "Manage Workspace tags", exact: true }).click();
          await tags.getByRole("region", { name: "Workspace tag dictionary", exact: true }).waitFor();
          await tags.getByRole("button", { name: "Close tag dictionary", exact: true }).click();

          await hierarchy.getByRole("button", { name: "Set parent", exact: true }).click();
          await hierarchy.getByRole("textbox", { name: "Search existing Tickets", exact: true }).fill("Keep relation draft");
          await input.fill("Keep comment draft");
          const priorReads = childrenReads;
          const hierarchyRefreshed = page.waitForResponse((response) => new URL(response.url()).pathname.endsWith("/children"));
          // Saving this row delivers a current Ticket without a separate history reload.
          await resources.locator('summary[aria-label="Actions for resource main"]').click();
          await resources.getByRole("button", { name: "Edit resource", exact: true }).click();
          await resources.getByRole("button", { name: "Save resource", exact: true }).click();
          await hierarchyRefreshed;
          await hierarchy.getByRole("link", { name: /T-13 Updated child/ }).waitFor();
          assert(childrenReads > priorReads);
          assertEquals(await input.inputValue(), "Keep comment draft");
          assertEquals(await hierarchy.getByRole("textbox", { name: "Search existing Tickets", exact: true }).inputValue(), "Keep relation draft");
          await hierarchy.getByRole("button", { name: "Cancel", exact: true }).click();
          await capture(page, width, theme, "updated", errors, documentStatus);
          assertEquals({ ...errors, requestFailures: errors.requestFailures.filter(error => error !== "GET /api/w/tickets/workers: net::ERR_ABORTED") }, { pageErrors: [], consoleErrors: [], httpErrors: [], requestFailures: [] });
        } catch (error) {
          await capture(page, width, theme, "failure", errors, documentStatus);
          throw error;
        } finally { await context.close(); }
      }
    }
  } finally {
    await Deno.writeTextFile(output + "review-context.json", JSON.stringify({ browser: browser.version(), elapsedSeconds: (performance.now() - started) / 1000, captures }, null, 2));
    await browser.close();
    await stopOwnedProcesses(processes);
  }
});
