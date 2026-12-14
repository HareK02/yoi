import { assert, assertEquals } from "jsr:@std/assert@1.0.19";
import { join } from "@std/path";
import { chromium } from "npm:playwright@1.59.1";
import { loadScenario } from "../src/scenario.ts";
import { startOwnedProcesses, stopOwnedProcesses } from "../src/processes.ts";

Deno.test("Ticket replies keep the selected Subject and exact retry without legacy handling at desktop and narrow widths", async () => {
  const scenarioPath = new URL("../scenarios/tickets.json", import.meta.url).pathname;
  const scenario = await loadScenario(scenarioPath);
  const listener = Deno.listen({ hostname: "127.0.0.1", port: 0 });
  const port = (listener.addr as Deno.NetAddr).port;
  listener.close();
  const base = `http://127.0.0.1:${port}`;
  scenario.processes![0].args![4] = String(port);
  scenario.processes![0].readyUrl = `${base}/health`;
  const processes = await startOwnedProcesses(
    scenario.processes!,
    scenarioPath,
    join(Deno.env.get("WEB_UX_TEST_ARTIFACTS") ?? new URL("../../../target/web-ux", import.meta.url).pathname, "t1071-conversation", String(port)),
    [],
  );
  let browser: Awaited<ReturnType<typeof chromium.launch>> | null = null;
  try {
    browser = await chromium.launch({
      headless: true,
      executablePath: Deno.env.get("WEB_UX_CHROMIUM_EXECUTABLE"),
    });
    for (const width of [1440, 768, 390]) {
      const reset = await fetch(`${base}/fixture-control`, {
        method: "POST",
        body: JSON.stringify({ reset: true }),
      });
      await reset.body?.cancel();
      const page = await browser.newPage({ viewport: { width, height: 900 } });
      const retiredRequests: string[] = [];
      page.on("request", (request) => {
        const path = new URL(request.url()).pathname;
        if (/\/tickets\/[^/]+\/assignment/.test(path)) retiredRequests.push(path);
      });
      const absent = async () => {
        // Check DOM presence, including content hidden inside collapsed <details>.
        assertEquals(await page.locator(
          ".ticket-handling, .ticket-assignment-details, .ticket-assignment-history",
        ).count(), 0);
        assertEquals(await page.getByText(
          /Legacy handling and assignment history|Past assignment and release history|Self-reported handling/i,
        ).count(), 0);
        assertEquals(await page.locator(".ticket-detail-page").getByText(
          /assignment|handling history|responsible Subject|assignee/i,
        ).count(), 0);
        assertEquals(retiredRequests, []);
      };
      await page.goto(`${base}/w/tickets/tickets/T-2`);
      const participants = page.locator(".ticket-participants");
      await participants.locator("li").filter({ hasText: "Mika User" }).waitFor();
      await participants.locator("li").filter({ hasText: "Mika Subject" }).waitFor();
      await absent();

      const initial = page.getByRole("article", { name: "Initial post", exact: true });
      await initial.locator(".ticket-post-actions > summary").click();
      await initial.getByRole("button", { name: "Reply", exact: true }).click();
      const comment = page.getByRole("textbox", { name: "Comment", exact: true });
      await comment.fill("Please review @Mi");
      await page.getByRole("option", { name: "Mika Subject · subject-mika-a", exact: true }).click();
      const sent: string[] = [];
      await page.route("**/conversation-comments", async (route) => {
        sent.push(route.request().postData()!);
        if (sent.length === 1) {
          // The fixture saved the comment but the browser lost its response.
          const saved = await route.fetch();
          assert(saved.ok());
          await route.abort("failed");
        } else await route.continue();
      });
      await page.getByRole("button", { name: "Add comment", exact: true }).click();
      const retry = page.getByRole("button", { name: "Retry exact comment", exact: true });
      await page.locator(".ticket-thread-composer [role=alert]").waitFor();
      assertEquals(sent.length, 1);
      assert(await comment.isDisabled());
      const input = JSON.parse(sent[0]);
      assertEquals(input.body.trim(), "Please review @Mika");
      assertEquals(input.reply_to, "post-initial");
      assertEquals(input.mentions, [{ kind: "subject", subject_id: "subject-mika-a" }]);
      assert(typeof input.operation_key === "string" && input.operation_key.length > 0);
      await retry.click();
      const reply = page.getByRole("article", { name: "Discussion post", exact: true });
      await reply.getByText("Please review @Mika", { exact: true }).waitFor();
      assertEquals(sent.length, 2);
      assertEquals(sent[1], sent[0]);
      assertEquals(await reply.count(), 1);
      await reply.getByRole("button", { name: "Read reply source", exact: true }).click();
      await page.locator(".ticket-description [data-selected=true]").waitFor();
      assertEquals(await comment.inputValue(), "");
      await absent();
      await page.close();
    }
  } finally {
    await browser?.close();
    await stopOwnedProcesses(processes);
  }
});
