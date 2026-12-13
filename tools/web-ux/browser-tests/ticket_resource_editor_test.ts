import { assertEquals } from "jsr:@std/assert@1.0.19";
import { chromium } from "npm:playwright@1.59.1";
import { loadScenario } from "../src/scenario.ts";
import { startOwnedProcesses, stopOwnedProcesses } from "../src/processes.ts";

// 本番static UIと合成APIを接続する。実Backendの認可・永続保存は検証しない。
Deno.test("Resource editor keeps fields, errors and actions within one row across themes and widths", async () => {
  const before = Deno.args.includes("before");
  const output = new URL(`../../../target/web-ux/t958-resource-${before ? "before" : "after"}/`, import.meta.url).pathname;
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
  const longKey = "reference-library-with-a-long-repository-name";
  const targets = [
    { repository_key: "main", ref_selector: "develop", access: "read_write" },
    { repository_key: longKey, ref_selector: "work/a-very-long-selector-with-no-shortening-of-the-saved-value", access: "read_only" },
    { repository_key: "docs", ref_selector: null, access: "read_only" },
  ];
  let browser: Awaited<ReturnType<typeof chromium.launch>> | null = null;
  try {
    browser = await chromium.launch({ headless: true, executablePath: Deno.env.get("WEB_UX_CHROMIUM_EXECUTABLE") });
    const conditions = Deno.args.includes("representative")
      ? [["light", 1440], ["dark", 390]] as const
      : (["light", "dark"] as const).flatMap(theme => [1440, 768, 390].map(width => [theme, width] as const));
    for (const [theme, width] of conditions) {
      await fetch(`${base}/fixture-control`, { method: "POST", body: JSON.stringify({ reset: true }) });
      await fetch(`${base}/api/w/tickets/tickets/T-2`, { method: "PATCH", body: JSON.stringify({ target: { action: "set", targets } }) });
      const context = await browser.newContext({ viewport: { width, height: 900 }, colorScheme: theme, hasTouch: width === 390, reducedMotion: "reduce" });
      const page = await context.newPage();
      page.setDefaultTimeout(8_000);
      const errors = { pageErrors: [] as string[], consoleErrors: [] as string[], httpErrors: [] as string[], requestFailures: [] as { method: string; path: string; error: string | undefined; status: number | null }[] };
      page.on("pageerror", e => errors.pageErrors.push(e.message));
      page.on("console", m => { if (m.type() === "error") errors.consoleErrors.push(m.text()); });
      page.on("requestfailed", async r => errors.requestFailures.push({ method: r.method(), path: new URL(r.url()).pathname, error: r.failure()?.errorText, status: (await r.response())?.status() ?? null }));
      page.on("response", r => { if (r.status() >= 400) errors.httpErrors.push(`${r.request().method()} ${r.status()} ${new URL(r.url()).pathname}`); });
      await page.route("**/api/w/*/repositories", async route => {
        const wire = await (await route.fetch()).json();
        wire.items.push(...[longKey, "docs", "extra"].map(repository_key => ({ ...wire.items[0], repository_key })));
        await route.fulfill({ json: wire });
      });
      const response = await page.goto(`${base}/w/tickets/tickets/T-2-read-only-investigation`);
      const resources = page.getByRole("region", { name: "Repository resources", exact: true });
      await resources.getByText("docs", { exact: true }).waitFor();
      const row = (key: string) => resources.locator("li").filter({ has: page.locator("strong").filter({ hasText: new RegExp(`^${key}$`) }) });
      const form = resources.getByRole("form");
      const capture = async (state: string) => {
        await resources.scrollIntoViewIfNeeded();
        const image = `${theme}-${width}-${state}.png`;
        const pageImage = image.replace(".png", "-page.png");
        const pageBytes = await page.screenshot({ path: output + pageImage, fullPage: true });
        const pageSha256 = [...new Uint8Array(await crypto.subtle.digest("SHA-256", new Uint8Array(pageBytes)))].map(v => v.toString(16).padStart(2, "0")).join("");
        const bytes = await resources.screenshot({ path: output + image });
        const sha256 = [...new Uint8Array(await crypto.subtle.digest("SHA-256", new Uint8Array(bytes)))].map(v => v.toString(16).padStart(2, "0")).join("");
        const computed = await resources.evaluate(el => [...el.querySelectorAll("form, input, select, button, [role=alert]")].map(node => {
          const css = el.ownerDocument.defaultView!.getComputedStyle(node), box = node.getBoundingClientRect();
          return { tag: node.tagName, name: node.getAttribute("aria-label"), text: node.textContent?.slice(0, 100), borderRadius: css.borderRadius, border: css.border, background: css.backgroundColor, color: css.color, padding: css.padding, width: box.width, height: box.height, x: box.x, y: box.y };
        }));
        const overflow = await page.evaluate("document.documentElement.scrollWidth > innerWidth");
        captures.push({ image, sha256, pageImage, pageSha256, theme, width, state, route: page.url(), documentStatus: response?.status(), overflow, computed, ...structuredClone(errors), snapshot: await resources.ariaSnapshot() });
        assertEquals(overflow, false);
      };
      const open = async (key: string) => {
        if (before) {
          const trigger = row(key).locator("summary");
          if (width === 390) await trigger.tap();
          else { await trigger.focus(); await trigger.press("Enter"); }
          await row(key).getByRole("button", { name: "Edit resource", exact: true }).click();
        } else {
          const trigger = row(key).getByRole("button", { name: `Edit resource ${key}`, exact: true });
          if (width === 390) await trigger.tap();
          else { await trigger.focus(); await trigger.press("Enter"); }
        }
      };
      await capture("reading");
      await open(longKey);
      await form.getByRole("textbox").fill("work/long-draft-value-which-must-remain-with-this-resource-on-save-failure");
      assertEquals(await resources.getByRole("textbox").count(), 1);
      assertEquals(await row("main").getByText("develop", { exact: true }).count(), 1);
      await capture("edit");
      if (!before) {
        assertEquals(await form.getByRole("heading", { name: `Edit resource: ${longKey}` }).count(), 1);
        assertEquals(await form.evaluate(el => el.ownerDocument.defaultView!.getComputedStyle(el).borderRadius), "8px");
        const save = form.getByRole("button", { name: "Save resource", exact: true });
        const cancel = form.getByRole("button", { name: "Cancel", exact: true });
        const repository = form.getByRole("combobox", { name: "Repository", exact: true });
        assertEquals((await save.boundingBox())!.y + (await save.boundingBox())!.height <= (await repository.boundingBox())!.y, true);
        await save.focus();
        await resources.getByRole("tooltip", { name: "Save resource", exact: true }).waitFor();
        await page.keyboard.press("Escape");
        assertEquals(await save.evaluate(el => el === el.ownerDocument.activeElement), true);
        await page.keyboard.press("Tab");
        assertEquals(await cancel.evaluate(el => el === el.ownerDocument.activeElement), true);
        await page.keyboard.press("Tab");
        assertEquals(await repository.evaluate(el => el === el.ownerDocument.activeElement), true);
        for (const control of await resources.locator("button, input, select").all()) {
          assertEquals(await control.evaluate(el => el.ownerDocument.defaultView!.getComputedStyle(el).borderRadius), "8px");
          if (await control.evaluate(el => el.tagName === "BUTTON")) {
            assertEquals(await control.textContent(), "");
            assertEquals((await control.boundingBox())!.width >= 44 && (await control.boundingBox())!.height >= 44, true);
          }
        }
      }
      await form.getByRole("button", { name: "Cancel", exact: true }).click();
      assertEquals(await row(longKey).getByText(targets[1].ref_selector!, { exact: true }).count(), 1);
      await open(longKey);
      const draft = "work/long-draft-value-which-must-remain-with-this-resource-on-save-failure";
      await form.getByRole("textbox").fill(draft);
      const fixture = await fetch(`${base}/api/w/tickets/tickets/T-2`).then(r => r.json());
      const mutationPath = `/api/w/tickets/tickets/${encodeURIComponent(fixture.id)}`;
      let release!: () => void;
      const blocked = new Promise<void>(resolve => { release = resolve; });
      let writes = 0;
      await page.route(`**${mutationPath}`, async route => {
        if (route.request().method() !== "PATCH") return route.continue();
        writes++;
        await blocked;
        await route.fulfill({ status: 403, json: { message: "Permission denied" } });
      });
      await form.getByRole("button", { name: "Save resource", exact: true }).click();
      await form.getByRole("button", { name: "Saving…", exact: true }).waitFor();
      assertEquals(await form.getByRole("button", { name: "Cancel", exact: true }).isDisabled(), true);
      if (!before) assertEquals(await form.getByRole("status").textContent(), "Saving…");
      await capture("saving");
      release();
      await resources.getByRole("alert").waitFor();
      assertEquals(await resources.getByRole("alert").textContent().then(t => t?.includes("403")), true);
      assertEquals(await form.getByRole("textbox").inputValue(), draft);
      assertEquals(writes, 1);
      if (!before) assertEquals(await form.getByRole("alert").count(), 1);
      await capture("failure");
      await form.getByRole("button", { name: "Cancel", exact: true }).click();
      await page.unroute(`**${mutationPath}`);
      await open(longKey);
      await form.getByRole("textbox").fill("work/saved");
      await form.getByRole("button", { name: "Save resource", exact: true }).click();
      await row(longKey).getByText("work/saved", { exact: true }).waitFor();
      const stored = () => fetch(`${base}/api/w/tickets/tickets/T-2`).then(r => r.json());
      const editedTargets = [targets[0], { ...targets[1], ref_selector: "work/saved" }, targets[2]];
      assertEquals((await stored()).targets, editedTargets);
      await resources.getByRole("button", { name: "Add repository resource", exact: true }).click();
      await form.getByRole("combobox", { name: "Repository", exact: true }).selectOption("main");
      assertEquals(await form.getByRole("button", { name: "Add resource", exact: true }).isDisabled(), true);
      await form.getByRole("combobox", { name: "Repository", exact: true }).selectOption("extra");
      await form.getByRole("textbox").fill("work/new");
      if (!before) {
        assertEquals(await resources.locator("li").first().getByRole("form").count(), 1);
        const add = form.getByRole("button", { name: "Add resource", exact: true });
        const repository = form.getByRole("combobox", { name: "Repository", exact: true });
        assertEquals((await add.boundingBox())!.y + (await add.boundingBox())!.height <= (await repository.boundingBox())!.y, true);
      }
      await capture("add");
      await form.getByRole("button", { name: "Add resource", exact: true }).click();
      await row("extra").waitFor();
      assertEquals((await stored()).targets, [...editedTargets, { repository_key: "extra", ref_selector: "work/new", access: "read_only" }]);
      if (before) {
        if (width === 390) await row("extra").locator("summary").tap(); else await row("extra").locator("summary").click();
      }
      await row("extra").getByRole("button", { name: before ? "Remove resource" : "Remove resource extra", exact: true }).click();
      await row("extra").waitFor({ state: "detached" });
      assertEquals((await stored()).targets, editedTargets);
      await page.waitForLoadState("networkidle");
      assertEquals(errors.pageErrors, []);
      assertEquals(errors.httpErrors, [`PATCH 403 ${mutationPath}`]);
      assertEquals(errors.consoleErrors, ["Failed to load resource: the server responded with a status of 403 (Forbidden)"]);
      // Sidebar初期購読の置換で生じる既存の200応答取消と、意図した403 body取消だけを区別する。
      const sidebarAborts = errors.requestFailures.filter(f => f.method === "GET" && f.path === "/api/w/tickets/workers" && f.status === 200 && f.error === "net::ERR_ABORTED");
      assertEquals(sidebarAborts.length <= 1, true);
      const operationFailures = errors.requestFailures.filter(f => !sidebarAborts.includes(f));
      if (operationFailures.length) assertEquals(operationFailures, [{ method: "PATCH", path: mutationPath, error: "net::ERR_ABORTED", status: 403 }]);
      await context.close();
    }
  } finally {
    await Deno.writeTextFile(output + "review-context.json", JSON.stringify(captures, null, 2));
    await browser?.close();
    await stopOwnedProcesses(processes);
  }
});
