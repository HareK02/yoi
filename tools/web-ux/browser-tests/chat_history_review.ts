/// <reference lib="dom" />
// 本番Webとmultiplexerを接続し、外側のHTTP/WebSocketだけを隔離fixtureへ置換する。
import { assert, assertEquals } from "@std/assert";
import { dirname, fromFileUrl, join, resolve } from "@std/path";
import { chromium } from "playwright";
import { sha256File } from "../src/artifacts.ts";
import { startOwnedProcesses, stopOwnedProcesses } from "../src/processes.ts";
import { freePort } from "./memory_document_harness.ts";
import type {
  ChatMessage,
  ChatMessagePage,
  MessagingCommand,
  MessagingResult,
} from "#lib/generated/chat-api.ts";

const root = resolve(dirname(fromFileUrl(import.meta.url)), "../../..");
const mode = Deno.args[0];
assert(
  mode === "before" || mode === "after",
  "usage: chat_history_review.ts before|after [build] [output]",
);
const build = resolve(root, Deno.args[1] ?? "web/workspace/build");
const output = resolve(root, Deno.args[2] ?? `target/web-ux/t936/${mode}`);
await Deno.mkdir(output, { recursive: true });
const git = async (...args: string[]) => {
  const result = await new Deno.Command("git", { cwd: root, args, stdout: "piped" }).output();
  assert(result.success);
  return new TextDecoder().decode(result.stdout).trim();
};
const port = await freePort(), base = `http://127.0.0.1:${port}`;
const processes = await startOwnedProcesses(
  [{
    id: "chat-history-fixture",
    command: Deno.execPath(),
    cwd: root,
    args: [
      "run",
      "--config",
      "tools/web-ux/deno.json",
      "-A",
      "tools/web-ux/browser-tests/memory_document_fixture_server.ts",
      String(port),
      build,
      "3",
      "navigation",
    ],
    readyUrl: `${base}/health`,
  }],
  join(output, "scenario.json"),
  join(output, "logs"),
  [],
);
const browser = await chromium.launch({
  headless: true,
  executablePath: Deno.env.get("CHAT_REVIEW_CHROMIUM"),
}).catch(async (error) => {
  await stopOwnedProcesses(processes);
  throw error;
});
const faults: unknown[] = [], captures: unknown[] = [], checks: unknown[] = [];
const started = performance.now();
const result = {
  source: await git("rev-parse", "HEAD"),
  tree: await git("rev-parse", "HEAD^{tree}"),
  diffSha256: Array.from(
    new Uint8Array(
      await crypto.subtle.digest(
        "SHA-256",
        new TextEncoder().encode(await git("diff", "--binary", "HEAD")),
      ),
    ),
  ).map((byte) => byte.toString(16).padStart(2, "0")).join(""),
  harnessSha256: await sha256File(fromFileUrl(import.meta.url)),
  diff: await git("diff", "--stat"),
  build,
  buildIndexSha256: await sha256File(join(build, "index.html")),
  browser: browser.version(),
  mode,
  evidence:
    "production Web + synthetic authenticated HTTP and WebSocket; no live DB or user conversations",
  status: "running",
  visualVerdict: "UNREVIEWED",
  faults,
  checks,
  captures,
  failure: null as string | null,
  wallMs: 0,
};
try {
  for (const [width, colorScheme] of [[1440, "light"], [768, "light"], [390, "dark"]] as const) {
    const context = await browser.newContext({
      viewport: { width, height: 1000 },
      colorScheme,
      reducedMotion: "reduce",
    });
    const page = await context.newPage();
    page.setDefaultTimeout(15000);
    page.on("pageerror", (error) => faults.push({ width, kind: "page", error: error.message }));
    page.on("console", (message) => {
      if (message.type() === "error") {
        faults.push({ width, kind: "console", error: message.text() });
      }
    });
    page.on("requestfailed", (request) => {
      if (request.failure()?.errorText !== "net::ERR_ABORTED") {
        faults.push({ width, kind: "request", url: request.url(), error: request.failure() });
      }
    });
    const conversation = {
      id: "chat-fixture",
      subject_id: "empty-subject",
      participant_account_id: "owner",
      last_user_message_id: null,
    };
    const messages: ChatMessage[] = [];
    const add = () => {
      const n = messages.length + 1;
      const message: ChatMessage = {
        id: `m${n}`,
        conversation_id: conversation.id,
        sequence: n * 3,
        created_at: new Date(Date.UTC(2026, 10, 1, 7, n)).toISOString(),
        sender: n % 2
          ? { kind: "subject", subject_id: conversation.subject_id }
          : { kind: "user", account_id: "owner" },
        text:
          `Message ${n}: **bounded history**\n\n保存時刻とidentityを保ち、古い→新しい順で表示します。`,
        operation_id: `op${n}`,
        reply_to: null,
        work_ref: null,
        last_user_message_id: null,
      };
      messages.push(message);
      return message;
    };
    for (let n = 0; n < 237; n++) add();
    const commands: MessagingCommand[] = [];
    let publish = () => {}, disconnect = () => {};
    const pending: { older?: () => void } = {};
    let holdOlder = false;
    await context.routeWebSocket("**/protocol/ws", (socket) => {
      const send = (value: unknown) => socket.send(JSON.stringify(value));
      let after = 0;
      const makePage = (rows: ChatMessage[], more = false): ChatMessagePage => ({
        conversation,
        messages: rows,
        has_more: more,
      });
      disconnect = () => socket.close();
      publish = () => {
        const rows = messages.filter((m) => m.sequence > after).slice(0, 100);
        if (rows.length) after = rows.at(-1)!.sequence;
        send({
          protocol_version: 2,
          frame: "messaging_event",
          message: { kind: "messages", subscription_id: "chat-sub", page: makePage(rows) },
        });
      };
      socket.onMessage((raw) => {
        const frame = JSON.parse(String(raw));
        if (frame.frame === "request" && frame.message.method === "subscribe_events") {
          send({
            protocol_version: 2,
            frame: "response",
            message: {
              result: "subscribed",
              payload: {
                request_id: frame.message.params.request_id,
                subscription_id: "workers",
                selector: { topic: "workspace_workers" },
                snapshot: { topic: "workers", data: { workers: [] } },
              },
            },
          });
          return;
        }
        if (frame.frame !== "messaging_request") return;
        const command = frame.message.command as MessagingCommand;
        commands.push(command);
        const respond = (response: MessagingResult) =>
          send({
            protocol_version: 2,
            frame: "messaging_response",
            message: { request_id: frame.message.request_id, result: response },
          });
        if (command.kind === "open") respond({ kind: "opened", conversation });
        else if (command.kind === "history") {
          const older = command.query.before_sequence !== null &&
            command.query.before_sequence !== undefined;
          const rows = messages.filter((m) =>
            older
              ? m.sequence < command.query.before_sequence!
              : m.sequence > (command.query.after_sequence ?? 0)
          );
          const limit = command.query.limit ?? 100;
          const response = {
            kind: "history" as const,
            page: makePage(older ? rows.slice(-limit) : rows.slice(0, limit), rows.length > limit),
          };
          if (holdOlder && older) {
            holdOlder = false;
            pending.older = () => respond(response);
          } else respond(response);
        } else if (command.kind === "subscribe") {
          if (mode === "after" && commands.filter((c) => c.kind === "subscribe").length === 1) {
            add(); // snapshotと購読の間の新着
          }
          const rows = messages.filter((m) => m.sequence > command.selector.after_sequence);
          after = rows.slice(0, 100).at(-1)?.sequence ?? command.selector.after_sequence;
          respond({
            kind: "subscribed",
            subscription_id: "chat-sub",
            selector: command.selector,
            page: makePage(rows.slice(0, 100), rows.length > 100),
          });
        }
      });
    });
    const response = await page.goto(`${base}/w/memory-review/subjektiv/empty-subject/chat`);
    assertEquals(response?.status(), 200);
    await page.getByText("Conversation connection: connected", { exact: true }).waitFor();
    const ids = () =>
      page.locator(".chat-message[data-message-id]").evaluateAll((rows) =>
        rows.map((row) => (row as HTMLElement).dataset.messageId)
      );
    const capture = async (stage: string) => {
      const path = join(output, `${width}-${colorScheme}-${stage}.png`);
      await page.screenshot({ path, fullPage: true });
      captures.push({
        width,
        colorScheme,
        stage,
        path,
        sha256: await sha256File(path),
        status: await page.title(),
        accessibility: await page.locator("body").ariaSnapshot(),
      });
    };
    if (mode === "before") {
      assertEquals(
        (commands.find((c) => c.kind === "subscribe") as { selector: { after_sequence: number } })
          .selector.after_sequence,
        0,
      );
      assertEquals(await ids(), messages.slice(0, 100).map((m) => m.id));
      await capture("oldest-initial");
      checks.push({ width, initial: "oldest 100, latest absent", commands });
    } else {
      assertEquals(commands.slice(0, 3).map((c) => c.kind), ["open", "history", "subscribe"]);
      assertEquals(await ids(), messages.slice(137).map((m) => m.id));
      assertEquals(commands.filter((c) => c.kind === "history").length, 1);
      await capture("latest-initial");
      const scroll = page.locator(".chat-scroll");
      await scroll.evaluate((element) => {
        element.scrollTop = 0;
      });
      const anchor = page.locator('[data-message-id="m138"]');
      const top = (await anchor.boundingBox())!.y;
      await capture("older-control");
      holdOlder = true;
      await page.getByRole("button", { name: "Load older messages", exact: true }).click();
      await page.getByRole("button", { name: "Loading older messages…", exact: true }).waitFor();
      add();
      publish();
      await page.locator('[data-message-id="m239"]').waitFor({ state: "attached" });
      assert(pending.older);
      pending.older();
      delete pending.older;
      await page.locator('[data-message-id="m38"]').waitFor({ state: "attached" });
      await page.waitForFunction(
        ({ top }) =>
          Math.abs(
            document.querySelector('[data-message-id="m138"]')!.getBoundingClientRect().top - top,
          ) < 2,
        { top },
      );
      const anchoredTop = (await anchor.boundingBox())!.y;
      assertEquals(await ids(), messages.slice(37).map((m) => m.id));
      await capture("older-anchored");
      await page.getByRole("button", { name: "Load older messages", exact: true }).click();
      await page.locator('[data-message-id="m1"]').waitFor({ state: "attached" });
      assertEquals(await ids(), messages.map((m) => m.id));
      assertEquals(
        await page.getByRole("button", { name: "Load older messages", exact: true }).count(),
        0,
      );
      disconnect();
      add();
      await page.locator('[data-message-id="m240"]').waitFor({ state: "attached" });
      assertEquals(await ids(), messages.map((m) => m.id));
      await page.reload();
      await page.getByText("Conversation connection: connected", { exact: true }).waitFor();
      assertEquals(await ids(), messages.slice(-100).map((m) => m.id));
      const timestamps = await page.locator(".chat-message time").evaluateAll((times) =>
        times.map((time) => time.getAttribute("datetime"))
      );
      assertEquals(timestamps, messages.slice(-100).map((m) => m.created_at));
      await capture("reload-tail");
      checks.push({
        width,
        initial: "latest bounded page + boundary arrival",
        anchoredTop,
        top,
        identities: (await ids()).length,
        timestamps: timestamps.length,
        commands,
      });
    }
    assertEquals(
      await page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1),
      false,
    );
    await context.close();
  }
  assertEquals(faults, []);
  result.status = "pass";
} catch (error) {
  result.status = "fail";
  result.failure = String(error);
  throw error;
} finally {
  result.wallMs = performance.now() - started;
  await Deno.writeTextFile(join(output, "review-context.json"), JSON.stringify(result, null, 2));
  await browser.close();
  await stopOwnedProcesses(processes);
}
console.log(
  JSON.stringify({
    status: result.status,
    contexts: checks.length,
    captures: captures.length,
    wallMs: result.wallMs,
    output,
  }),
);
