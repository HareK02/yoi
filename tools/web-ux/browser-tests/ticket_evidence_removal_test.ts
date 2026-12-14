import { assert, assertEquals } from "jsr:@std/assert@1.0.19";
import { chromium, type Page } from "npm:playwright@1.59.1";
import { loadScenario } from "../src/scenario.ts";
import { startOwnedProcesses, stopOwnedProcesses } from "../src/processes.ts";

// 本番static UIと既存の合成HTTP fixtureを接続する。Backend保存・認証・通知の再検証ではない。
Deno.test("Evidence removal retains conversation, reply/mention, history, reports and failures at normal and narrow widths", async () => {
  const scenarioPath = new URL("../scenarios/tickets.json", import.meta.url).pathname;
  const scenario = await loadScenario(scenarioPath);
  const listener = Deno.listen({ hostname: "127.0.0.1", port: 0 });
  const port = (listener.addr as Deno.NetAddr).port;
  listener.close();
  const base = `http://127.0.0.1:${port}`;
  scenario.processes![0].args![4] = String(port);
  scenario.processes![0].readyUrl = `${base}/health`;
  const artifacts = Deno.env.get("WEB_UX_TEST_ARTIFACTS") ??
    new URL("../../../target/web-ux/t960", import.meta.url).pathname;
  await Deno.mkdir(artifacts, { recursive: true });
  const processes = await startOwnedProcesses(
    scenario.processes!,
    scenarioPath,
    `${artifacts}/logs`,
    [],
  );
  let browser;
  const records: unknown[] = [];
  try {
    browser = await chromium.launch({ executablePath: Deno.env.get("WEB_UX_CHROMIUM_EXECUTABLE") });
    for (const width of [1440, 768, 390]) {
      const reset = await fetch(`${base}/fixture-control`, {
        method: "POST",
        body: JSON.stringify({ reset: true }),
      });
      await reset.body?.cancel();
      const page = await browser.newPage({
        viewport: { width, height: 900 },
        colorScheme: "light",
        reducedMotion: "reduce",
      });
      page.setDefaultTimeout(8000);
      const errors: string[] = [];
      page.on("pageerror", (error) => errors.push(String(error)));
      page.on("console", (message) => {
        if (message.type() === "error") errors.push(message.text());
      });
      page.on(
        "requestfailed",
        (request) =>
          errors.push(
            request.method() + " " + new URL(request.url()).pathname + ": " +
              request.failure()?.errorText,
          ),
      );
      page.on("response", (response) => {
        if (response.status() >= 400) {
          errors.push("HTTP " + response.status() + " " + new URL(response.url()).pathname);
        }
      });
      let documentStatus: number | null = null;
      const navigate = async (url: string) => {
        documentStatus = (await page.goto(url))?.status() ?? null;
        assertEquals(documentStatus, 200);
      };
      const requests: string[] = [];
      page.on(
        "request",
        (request) => requests.push(request.method() + " " + new URL(request.url()).pathname),
      );
      const capture = async (state: string) => {
        const screenshot = `${artifacts}/${width}-${state}.png`;
        await page.screenshot({ path: screenshot });
        const bytes = await Deno.readFile(screenshot);
        const sha256 = Array.from(new Uint8Array(await crypto.subtle.digest("SHA-256", bytes))).map(
          (byte) => byte.toString(16).padStart(2, "0"),
        ).join("");
        records.push({
          width,
          state,
          document: { url: page.url(), status: documentStatus },
          expectedFailure: state === "member-denied" ? "Synthetic member HTTP 403" : null,
          screenshot,
          sha256,
          accessibility: await page.locator("body").ariaSnapshot(),
          errors: [...errors],
        });
      };
      const absent = async (page: Page) => {
        assertEquals(await page.getByRole("heading", { name: "Evidence at a glance" }).count(), 0);
        assertEquals(await page.locator(".ticket-evidence-overview").count(), 0);
        assertEquals(await page.getByRole("button", { name: /More evidence/ }).count(), 0);
        assertEquals(await page.getByRole("region", { name: "Conversation evidence" }).count(), 0);
      };
      await navigate(`${base}/w/tickets/tickets/T-960`);
      await page.locator(".ticket-thread-composer").waitFor();
      await absent(page);
      await page.locator(".ticket-participants li").first().waitFor();
      assertEquals(requests.filter((path) => path.endsWith("/conversation-members")).length, 1);
      await capture("thread");
      // Stable post URLs remain supported without the removed reference-entry UI.
      await navigate(`${base}/w/tickets/tickets/T-960?post=post%3A20`);
      const report = page.getByRole("article", { name: "implementation report", exact: true })
        .filter({ hasText: "Previously saved report" });
      await report.waitFor();
      await report.scrollIntoViewIfNeeded();
      await capture("past-report");
      await page.getByRole("button", { name: "Load earlier history" }).click();
      await capture("history-loaded");
      await page.getByText("Earlier conversation 0", { exact: true }).waitFor();
      const comment = page.getByRole("textbox", { name: "Comment", exact: true });
      await comment.fill("Local draft survives post edit");
      const editable = page.locator('[id="ticket-post-post%3A0"] article');
      await editable.locator("header details.ticket-post-actions > summary").click();
      await editable.getByRole("button", { name: "Edit post", exact: true }).click();
      await editable.getByRole("textbox", { name: "Post body", exact: true }).waitFor();
      await editable.getByRole("button", { name: "Save post", exact: true }).click();
      await editable.getByRole("textbox", { name: "Post body", exact: true }).waitFor({ state: "detached" });
      assertEquals(await comment.inputValue(), "Local draft survives post edit");
      await page.getByText("Earlier conversation 0", { exact: true }).waitFor();
      await page.locator(".ticket-participants li").filter({ hasText: "Designer" }).waitFor();
      await comment.fill("Local draft survives post edit @Pro");
      await page.getByRole("option", { name: "Producer Subject · s-1", exact: true }).click();
      const source = page.getByRole("article", { name: "Discussion post", exact: true }).filter({
        hasText: "Can you check the frontend?",
      });
      await source.locator("header details.ticket-post-actions > summary").click();
      await source.getByRole("button", { name: "Reply", exact: true }).click();
      await comment.scrollIntoViewIfNeeded();
      await capture("reply-mention");
      const saved = page.waitForResponse((response) =>
        response.url().endsWith("/conversation-comments") && response.request().method() === "POST"
      );
      await page.getByRole("button", { name: "Add comment", exact: true }).click();
      const response = await saved;
      const body = response.request().postDataJSON();
      assertEquals(body.reply_to, "post:100");
      assertEquals(body.mentions, [{ kind: "subject", subject_id: "s-1" }]);
      await page.getByText("Comment saved. Notification delivery and replies are separate.", {
        exact: true,
      }).waitFor();
      await absent(page);
      assertEquals(errors.filter(error => error !== "GET /api/w/tickets/workers: net::ERR_ABORTED"), []);
      const overflow = await page.evaluate(
        "document.documentElement.scrollWidth > window.innerWidth",
      );
      assertEquals(overflow, false);
      await navigate(`${base}/w/tickets/tickets/T-1`);
      await page.locator(".ticket-thread-composer").waitFor();
      await absent(page);
      await capture("empty");
      await navigate(`${base}/w/tickets/tickets/T-4`);
      const closure = page.getByRole("heading", { name: "Current closure", exact: true });
      await closure.waitFor();
      await absent(page);
      await closure.scrollIntoViewIfNeeded();
      await capture("closed-case");
      await page.route(
        "**/conversation-members",
        (route) => route.fulfill({ status: 403, body: "PRIVATE_DETAIL" }),
      );
      await navigate(`${base}/w/tickets/tickets/T-960`);
      await page.locator(".ticket-participants [role=alert]").waitFor();
      assert((await page.locator(".ticket-participants").textContent())!.includes("403"));
      assert(!(await page.locator("body").textContent())!.includes("PRIVATE_DETAIL"));
      await capture("member-denied");
      await page.close();
    }
  } finally {
    await Deno.writeTextFile(
      `${artifacts}/review-context.json`,
      JSON.stringify(
        {
          source: Deno.env.get("WEB_UX_SOURCE"),
          fixture: "Synthetic API; no real Backend execution",
          browser: browser?.version(),
          records,
        },
        null,
        2,
      ),
    );
    await browser?.close();
    await stopOwnedProcesses(processes);
  }
});
