/// <reference lib="dom" />
// 本番Web buildとmultiplexerを使い、外側のHTTP/WebSocketとSubject返信だけを合成する。
import { assert, assertEquals } from "@std/assert";
import { dirname, fromFileUrl, join, resolve } from "@std/path";
import { chromium } from "playwright";
import { sha256File } from "../src/artifacts.ts";
import { startOwnedProcesses, stopOwnedProcesses } from "../src/processes.ts";
import { freePort } from "./memory_document_harness.ts";
import type {
  ChatMessage,
  ChatUserMessageRequest,
  MessagingCommand,
  MessagingResult,
} from "#lib/generated/chat-api.ts";

const root = resolve(dirname(fromFileUrl(import.meta.url)), "../../..");
const mode = Deno.args[0];
if (mode !== "before" && mode !== "after") throw new Error("usage: chat_ui_review.ts before|after");
const output = join(root, "target/web-ux/t889", mode);
const executablePath = Deno.args.find(arg => arg.startsWith("--chromium="))?.slice("--chromium=".length);
const hashText = async (text: string) =>
  Array.from(new Uint8Array(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text))))
    .map(byte => byte.toString(16).padStart(2, "0")).join("");
async function git(...args: string[]) {
  const command = await new Deno.Command("git", { cwd: root, args, stdout: "piped", stderr: "piped" }).output();
  assert(command.success, new TextDecoder().decode(command.stderr));
  return new TextDecoder().decode(command.stdout);
}
const source = {
  sha: (await git("rev-parse", "HEAD")).trim(),
  tree: (await git("rev-parse", "HEAD^{tree}")).trim(),
  diffSha256: await hashText(await git("diff", "--binary", "HEAD")),
  untracked: await Promise.all((await git("ls-files", "--others", "--exclude-standard", "-z"))
    .split("\0").filter(Boolean).map(async path => ({ path, sha256: await sha256File(join(root, path)) }))),
  harnessSha256: await sha256File(fromFileUrl(import.meta.url)),
};
await Deno.mkdir(output, { recursive: true });
const build = join(root, "web/workspace/build");
const buildIndexSha256 = await sha256File(join(build, "index.html"));
const port = await freePort(), base = `http://127.0.0.1:${port}`;
const owned = await startOwnedProcesses(
  [{
    id: "chat-fixture",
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
  executablePath,
}).catch(async error => {
  await stopOwnedProcesses(owned);
  throw error;
});
const captures: unknown[] = [], faults: unknown[] = [], timestampChecks: unknown[] = [];
const counts = { contexts: 0, timestampCheckpoints: 0, identityRows: 0, geometryRows: 0, captures: 0 };
const started = performance.now();
const result = {
  evidence: "production Web + synthetic authenticated HTTP and multiplexer WebSocket; no live conversation/DB; does not prove Backend persistence",
  source,
  buildIndexSha256,
  browser: { executablePath, version: browser.version() },
  runtime: Deno.version,
  timestampWire: mode === "before" ? "created_at omitted (old build)" : "required string|null",
  mode,
  status: "running",
  visualVerdict: "UNREVIEWED",
  counts,
  timestampChecks,
  captures,
  faults,
  failure: null as string | null,
  wallClockMs: 0,
};
try {
  for (const colorScheme of ["light", "dark"] as const) {
    for (const width of [1440, 768, 390]) {
      const locale = colorScheme === "light" ? "en-US" : "ja-JP";
      const timezoneId = colorScheme === "light" ? "America/New_York" : "Asia/Tokyo";
      const context = await browser.newContext({
        viewport: { width, height: 1000 },
        locale,
        timezoneId,
        colorScheme,
        reducedMotion: "reduce",
      });
      const page = await context.newPage();
      page.setDefaultTimeout(15000);
      page.on(
        "pageerror",
        (e) => faults.push({ kind: "pageerror", message: e.message, width, colorScheme }),
      );
      page.on("console", (e) => {
        if (e.type() === "error") {
          faults.push({ kind: "console", message: e.text(), width, colorScheme });
        }
      });
      page.on("requestfailed", request => {
        const error = request.failure()?.errorText;
        if (error !== "net::ERR_ABORTED") faults.push({ kind: "requestfailed", url: request.url(), error, width, colorScheme });
      });
      const conversation = {
        id: "chat-fixture",
        subject_id: "empty-subject",
        participant_account_id: "owner",
        last_user_message_id: null as string | null,
      };
      const messages: ChatMessage[] = [];
      const posts: ChatUserMessageRequest[] = [];
      const add = (text: string, own = false, operation = `op-${messages.length}`,
        createdAt: string | null = new Date(Date.UTC(2026, 10, 1, 7, messages.length)).toISOString()) => {
        const id = `message-${messages.length + 1}`;
        if (own) {
          conversation.last_user_message_id = id;
        }
        const message: ChatMessage = {
          id,
          conversation_id: conversation.id,
          sequence: messages.length + 1,
          created_at: createdAt,
          sender: own
            ? { kind: "user", account_id: "owner" }
            : { kind: "subject", subject_id: "empty-subject" },
          text,
          operation_id: operation,
          reply_to: null,
          work_ref: null,
          last_user_message_id: conversation.last_user_message_id,
        };
        messages.push(message);
        return message;
      };
      add("履歴を **チャットバブル** にしたい。\n自分は右、相手は左に。", true, "history-user", "2026-11-01T05:30:00.000Z");
      add(
        '## 表示の共有\nMarkdown、複数行、コードを表示します。\n\n- 既存の描画を再利用\n- 過去ログ閲覧中は追従しない\n\n```typescript\nconst greeting = "こんにちは";\nconsole.log(greeting);\n```',
        false, "history-subject", "2026-11-01T06:30:00.000Z",
      );
      add("長い識別子も画面幅からはみ出さないようにしてください。\n" + "own_long_value_".repeat(24), true);
      add(
        "identifier_" + "long_value_".repeat(24) +
          "\n\n[安全なリンク](https://example.com) と `inline code`。",
      );
      const stableTimes = new Map<string, unknown>();
      const checkTimestamps = async (stage: string, expected = messages) => {
        if (mode !== "after") return;
        for (const message of expected) {
          await page.locator(`.chat-message[data-message-id="${message.id}"]`).waitFor({ state: "attached" });
        }
        const observed = await page.evaluate((expected) => {
          const rows = Array.from(document.querySelectorAll<HTMLElement>(".chat-message"));
          const history = document.querySelector<HTMLElement>(".chat-scroll")!;
          return {
            locale: navigator.language,
            timezoneId: Intl.DateTimeFormat().resolvedOptions().timeZone,
            pageOverflow: document.documentElement.scrollWidth - innerWidth,
            historyOverflow: history.scrollWidth - history.clientWidth,
            savedIds: rows.filter(row => !row.hasAttribute("data-local")).map(row => row.dataset.messageId),
            local: rows.filter(row => row.hasAttribute("data-local")).map(row => ({
              id: row.dataset.messageId, timeCount: row.querySelectorAll("time").length,
            })),
            rows: expected.map(message => {
              const row = rows.find(row => row.dataset.messageId === message.id)!;
              const line = row.querySelector<HTMLElement>(".chat-message-row");
              const bubble = row.querySelector<HTMLElement>(".chat-bubble")!;
              const times = row.querySelectorAll("time");
              const time = times[0];
              const date = message.created_at === null ? null : new Date(message.created_at);
              const valid = date !== null && Number.isFinite(date.getTime());
              const offset = valid ? new Intl.DateTimeFormat(undefined, { timeZoneName: "longOffset" })
                .formatToParts(date).find(part => part.type === "timeZoneName")?.value : null;
              const full = valid ? `${date.toLocaleString()} (${offset})` : null;
              const b = bubble.getBoundingClientRect(), t = time?.getBoundingClientRect();
              const r = row.getBoundingClientRect();
              const own = row.classList.contains("own");
              return {
                id: message.id, created_at: message.created_at, own, timeCount: times.length,
                identityCount: rows.filter(row => row.dataset.messageId === message.id).length,
                expected: valid ? {
                  datetime: message.created_at,
                  short: date.toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" }),
                  title: full, aria: full,
                } : null,
                actual: time ? { datetime: time.getAttribute("datetime"), short: time.textContent,
                  title: time.getAttribute("title"), aria: time.getAttribute("aria-label") } : null,
                geometry: {
                  siblings: !!line && bubble.parentElement === line && (!time || time.parentElement === line),
                  order: !time || (own ? time.nextElementSibling === bubble : bubble.nextElementSibling === time),
                  gap: t ? (own ? b.left - t.right : t.left - b.right) : null,
                  left: b.left - r.left, right: r.right - b.right,
                  overflow: Math.max(r.left - b.left, b.right - r.right,
                    t ? r.left - t.left : 0, t ? t.right - r.right : 0,
                    bubble.scrollWidth - bubble.clientWidth),
                },
              };
            }),
          };
        }, expected.map(({ id, created_at }) => ({ id, created_at })));
        assertEquals(observed.locale, locale);
        assertEquals(observed.timezoneId, timezoneId);
        assertEquals(observed.savedIds, expected.map(message => message.id), `${stage}: saved identity/order`);
        assert(observed.pageOverflow <= 1 && observed.historyOverflow <= 1, JSON.stringify(observed));
        for (const row of observed.rows) {
          assertEquals(row.identityCount, 1, `${stage}: duplicate identity ${row.id}`);
          assertEquals(row.actual, row.expected, `${stage}: ${row.id}`);
          assertEquals(row.timeCount, row.expected ? 1 : 0, `${stage}: ${row.id}`);
          assertEquals(row.own, expected.find(message => message.id === row.id)!.sender.kind === "user");
          const identity = { created_at: row.created_at, ...row.actual };
          if (stableTimes.has(row.id)) assertEquals(identity, stableTimes.get(row.id), `${stage}: identity changed ${row.id}`);
          else stableTimes.set(row.id, identity);
          const g = row.geometry;
          assert(g.siblings && g.order && g.overflow <= 1, `${stage}: ${row.id} ${JSON.stringify(g)}`);
          assert(row.own ? g.right < 2 : g.left < 2, `${stage}: bubble alignment ${row.id}`);
          if (g.gap !== null) assert(g.gap > 0, `${stage}: overlapping/missing gap ${row.id}`);
        }
        for (const local of observed.local) assertEquals(local.timeCount, 0, `${stage}: local timestamp fabricated`);
        if (colorScheme === "light") {
          const first = observed.rows.find(row => row.id === "message-1")!;
          const second = observed.rows.find(row => row.id === "message-2")!;
          assertEquals(first.actual?.short, second.actual?.short);
          assert(first.actual?.short?.includes("01:30"));
          assert(first.actual?.title?.includes("GMT-04:00"));
          assert(second.actual?.title?.includes("GMT-05:00"));
          assert(first.actual?.title !== second.actual?.title);
        }
        timestampChecks.push({ stage, width, colorScheme, locale: observed.locale,
          timezoneId: observed.timezoneId, pageOverflow: observed.pageOverflow,
          historyOverflow: observed.historyOverflow, local: observed.local,
          identities: observed.rows.map(row => ({ id: row.id, created_at: row.created_at, ...row.actual })),
          geometry: observed.rows.map(row => ({ id: row.id, own: row.own, ...row.geometry })),
        });
        counts.timestampCheckpoints++;
        counts.identityRows += observed.rows.length;
        counts.geometryRows += observed.rows.length;
        console.log("timestamp identity/Intl/geometry pass", stage, width, colorScheme,
          observed.rows.map(row => `${row.id}=${row.created_at}`).join(", "));
      };
      let loseAck = false;
      let withheldId: string | null = null;
      let subscriptions = 0, historyRequests = 0;
      let hasMore = false;
      let publish: () => void = () => {};
      await context.routeWebSocket("**/protocol/ws", (socket) => {
        const send = (frame: unknown) => socket.send(JSON.stringify(frame,
          (key, value) => mode === "before" && key === "created_at" ? undefined : value));
        publish = () =>
          send({
            protocol_version: 2,
            frame: "messaging_event",
            message: {
              kind: "messages",
              subscription_id: "chat-sub",
              page: { conversation, messages: messages.filter(m => m.id !== withheldId), has_more: hasMore },
            },
          });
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
          let response: MessagingResult;
          if (command.kind === "open") response = { kind: "opened", conversation };
          else if (command.kind === "subscribe") {
            subscriptions++;
            response = {
              kind: "subscribed",
              subscription_id: "chat-sub",
              selector: command.selector,
              page: {
                conversation,
                messages: messages.filter((m) => m.sequence > command.selector.after_sequence && m.id !== withheldId),
                has_more: hasMore,
              },
            };
          } else if (command.kind === "history") {
            historyRequests++;
            hasMore = false;
            response = {
              kind: "history",
              page: {
                conversation,
                messages: messages.filter((m) => m.sequence > (command.query.after_sequence ?? 0) && m.id !== withheldId),
                has_more: false,
              },
            };
          } else if (command.kind === "post") {
            posts.push(command.request);
            const message = messages.find((m) => m.operation_id === command.request.operation_id) ??
              add(command.request.text, true, command.request.operation_id);
            response = {
              kind: "saved",
              response: {
                message,
                delivery: { state: "accepted", runtime_id: "fixture", worker_id: "fixture" },
              },
            };
            if (loseAck) {
              loseAck = false;
              // ACK消失後、明示retryの保存応答までlocal pendingを残す。
              withheldId = message.id;
              socket.close();
              return;
            }
            withheldId = null;
          } else return;
          send({
            protocol_version: 2,
            frame: "messaging_response",
            message: { request_id: frame.message.request_id, result: response },
          });
          if (command.kind === "post") publish();
        });
      });
      const response = await page.goto(`${base}/w/memory-review/subjektiv/empty-subject/chat`);
      assertEquals(response?.status(), 200);
      await page.getByRole("textbox").waitFor();
      await page.getByText("Conversation connection: connected").waitFor();
      if (mode === "after") {
        assertEquals(await page.locator(".chat-message.own").count(), 2);
        assertEquals(await page.locator(".chat-message:not(.own)").count(), 2);
        assertEquals(await page.locator('.chat-message').getByText('You', { exact: true }).count(), 0);
        assertEquals(await page.locator('.chat-author').count(), 0);
        assertEquals(await page.getByRole('listitem', { name: 'You', exact: true }).count(), 2);
        assert(await page.locator(".chat-bubble strong").count() > 0);
        assert(await page.locator(".chat-bubble pre code").count() > 0);
        assertEquals(await page.getByRole("button", { name: /cancel/i }).count(), 0);
        const geometry = await page.locator(".chat-message").evaluateAll((rows) =>
          rows.map((row) => {
            const outer = row.getBoundingClientRect(),
              bubble = row.querySelector(".chat-bubble")!.getBoundingClientRect();
            return {
              own: row.classList.contains("own"),
              left: bubble.left - outer.left,
              right: outer.right - bubble.right,
            };
          })
        );
        assert(geometry.every((row) => row.own ? row.right < 2 : row.left < 2));
        const layout = await page.evaluate(() => {
          const history = document.querySelector('.chat-scroll')!.getBoundingClientRect();
          const main = document.querySelector('.app-shell__main')!.getBoundingClientRect();
          const shell = document.querySelector('.subject-conversation .composer-input-shell')!;
          const send = document.querySelector('.subject-conversation .composer-send-button')!;
          return { historyHeight: history.height, availableHeight: main.height,
            composerBottom: shell.getBoundingClientRect().bottom,
            radius: getComputedStyle(shell).borderRadius,
            sendWidth: send.getBoundingClientRect().width,
            sendHeight: send.getBoundingClientRect().height,
            pageOverflow: document.querySelector('.app-shell__main')!.scrollHeight > document.querySelector('.app-shell__main')!.clientHeight + 1 };
        });
        assert(layout.historyHeight > layout.availableHeight * .6, JSON.stringify(layout));
        assert(layout.composerBottom <= 1000 && !layout.pageOverflow, JSON.stringify(layout));
        assertEquals(layout.radius, '18px');
        assertEquals(layout.sendWidth, layout.sendHeight);
        assertEquals(await page.locator('.body-controls').getAttribute('open'), null);
        await page.getByText('Subject controls', { exact: true }).click();
        await page.getByRole('button', { name: 'Start Subject', exact: true }).waitFor();
        assertEquals(await page.getByRole('button', { name: 'Refresh body state', exact: true }).count(), 0);
        assertEquals(await page.getByText('Request diagnostics', { exact: true }).count(), 0);
        await page.getByText('Subject controls', { exact: true }).click();
      }
      await checkTimestamps("initial-history");
      await page.locator(".subject-conversation").scrollIntoViewIfNeeded();
      await page.locator(".chat-scroll").evaluate(node => { node.scrollTop = 0; });
      const path = join(output, `${width}-${colorScheme}.png`);
      await page.screenshot({ path, fullPage: true });
      captures.push({
        width,
        colorScheme,
        path,
        sha256: await sha256File(path),
        documentStatus: response?.status(),
        accessibility: await page.locator(".subject-conversation").ariaSnapshot(),
        overflow: await page.evaluate(() => document.documentElement.scrollWidth > innerWidth),
      });
      if (mode === "after") {
        await page.locator('.chat-scroll').evaluate(node => { node.scrollTop = node.scrollHeight; });
        const longPath = join(output, `${width}-${colorScheme}-long-both-sides.png`);
        await page.screenshot({ path: longPath, fullPage: true });
        captures.push({ width, colorScheme, state: "long-both-sides", path: longPath, sha256: await sha256File(longPath) });
        // 次pageは通知で予告するだけにし、本番のLoad newer messages操作で初めて返す。
        hasMore = true;
        publish();
        await page.getByRole("button", { name: "Load newer messages", exact: true }).waitFor();
        add("追加pageのユーザー発言", true);
        add("追加pageのSubject返信");
        add("保存時刻が欠けた履歴（null）", true, "missing-time", null);
        add("不正な保存時刻の履歴（表示なし）", false, "invalid-time", "invalid timestamp");
        const previousHistoryRequests = historyRequests;
        await page.getByRole("button", { name: "Load newer messages", exact: true }).click();
        await page.getByRole("button", { name: "Load newer messages", exact: true }).waitFor({ state: "detached" });
        assertEquals(historyRequests, previousHistoryRequests + 1);
        await checkTimestamps("load-newer-page");
        const beforeRefresh = historyRequests;
        await page.getByRole("button", { name: "Refresh history", exact: true }).click();
        await page.getByRole("button", { name: "Refresh history", exact: true }).waitFor();
        assertEquals(historyRequests, beforeRefresh + 1);
        await checkTimestamps("refresh-history");
        await page.locator('.chat-scroll').evaluate(node => { node.scrollTop = node.scrollHeight; });
        const editor = page.getByRole("textbox");
        const shell = page.locator('.subject-conversation .composer-input-shell');
        const shellState = () => shell.evaluate(node => {
          const style = getComputedStyle(node);
          const rect = node.getBoundingClientRect();
          const probe = document.createElement('span');
          probe.style.color = 'var(--line)';
          node.append(probe);
          const lineColor = getComputedStyle(probe).color;
          probe.remove();
          return { border: style.borderTopColor, shadow: style.boxShadow, lineColor, width: rect.width, height: rect.height };
        });
        const unfocused = await shellState();
        assertEquals(unfocused.border, 'rgba(0, 0, 0, 0)');
        assertEquals(unfocused.shadow, 'none');
        await editor.focus();
        const focused = await shellState();
        assertEquals(focused.border, focused.lineColor);
        assertEquals(focused.shadow, 'none');
        assertEquals([focused.width, focused.height], [unfocused.width, unfocused.height]);
        const focusPath = join(output, `${width}-${colorScheme}-focus.png`);
        await page.screenshot({ path: focusPath, fullPage: true });
        captures.push({ width, colorScheme, state: 'composer-focused', path: focusPath, sha256: await sha256File(focusPath) });
        await page.getByRole('region', { name: 'Conversation history', exact: true }).focus();
        assertEquals(await shellState(), unfocused);
        const text = "  日本語の長い貼り付け\n" + "full paste 日本語\n".repeat(80);
        await editor.evaluate((node, value) => {
          const data = new DataTransfer();
          data.setData("text/plain", value);
          node.dispatchEvent(
            new ClipboardEvent("paste", { clipboardData: data, bubbles: true, cancelable: true }),
          );
        }, text);
        await page.getByRole("button", { name: "Send message", exact: true }).click();
        await page.locator('.chat-message').filter({ hasText: '日本語の長い貼り付け' }).locator('.chat-delivery').getByText('delivered', { exact: true }).waitFor();
        assertEquals(posts[0]?.text, text);
        await checkTimestamps("new-user-saved");
        await editor.fill("next draft");
        await page.waitForFunction(() =>
          Object.keys(sessionStorage).some((key) =>
            key.startsWith("yoi.conversation-draft:") &&
            sessionStorage.getItem(key) === JSON.stringify("next draft")
          )
        );
        console.log("draft persisted", width, colorScheme);
        const subscriptionsBeforeReload = subscriptions;
        await page.reload();
        await page.getByRole("textbox").waitFor();
        await page.waitForFunction(() =>
          document.querySelector("[contenteditable=true]")?.textContent === "next draft"
        );
        console.log("draft restored", width, colorScheme);
        await page.getByText("Conversation connection: connected").waitFor();
        assert(subscriptions > subscriptionsBeforeReload);
        await checkTimestamps("reload");
        const scroll = page.locator(".chat-scroll");
        const beforeJumpHeight = await scroll.evaluate(node => node.clientHeight);
        await scroll.evaluate((node) => {
          node.scrollTop = 0;
          node.dispatchEvent(new Event("scroll"));
        });
        await page.getByRole("button", { name: "Jump to latest" }).waitFor();
        assertEquals(await scroll.evaluate(node => node.clientHeight), beforeJumpHeight);
        const jumpBox = await page.getByRole('button', { name: 'Jump to latest' }).boundingBox();
        const scrollBox = (await scroll.boundingBox())!;
        assert(jumpBox && jumpBox.width === 36 && jumpBox.height === 36);
        assert(jumpBox.y >= scrollBox.y && jumpBox.y + jumpBox.height <= scrollBox.y + scrollBox.height);
        const jumpPath = join(output, `${width}-${colorScheme}-jump.png`);
        await page.screenshot({ path: jumpPath, fullPage: true });
        captures.push({ width, colorScheme, state: 'reading-history', path: jumpPath, sha256: await sha256File(jumpPath) });
        if (width === 390) {
          await page.setViewportSize({ width, height: 600 });
          const compact = await page.locator('.subject-conversation .composer-input-shell').boundingBox();
          assert(compact && compact.y + compact.height <= 600);
          assert(await scroll.evaluate(node => node.clientHeight) > 200);
          const compactPath = join(output, `${width}-${colorScheme}-short.png`);
          await page.screenshot({ path: compactPath, fullPage: true });
          captures.push({ width, height: 600, colorScheme, state: 'short-viewport', path: compactPath, sha256: await sha256File(compactPath) });
          await page.setViewportSize({ width, height: 1000 });
        }
        add("new reply while reading history");
        publish();
        await page.getByText("new reply while reading history", { exact: true }).waitFor();
        assertEquals(await scroll.evaluate((node) => node.scrollTop), 0);
        await checkTimestamps("live-subject-while-reading");
        await page.getByRole("button", { name: "Jump to latest" }).click();
        await page.waitForFunction(() => {
          const n = document.querySelector(".chat-scroll")!;
          return n.scrollHeight - n.scrollTop - n.clientHeight < 2;
        });
        await editor.fill(":cancel");
        await editor.press("Control+Enter");
        await page.waitForFunction(() =>
          document.querySelector("[contenteditable=true]")?.textContent === ""
        );
        assertEquals(posts.at(-1)?.text, ":cancel");
        loseAck = true;
        const subscriptionsBeforeLoss = subscriptions;
        await editor.fill("ACK loss retains this exact input");
        await page.getByRole("button", { name: "Send message", exact: true }).click();
        await page.getByRole("button", { name: "Retry message" }).waitFor();
        const retained = structuredClone(posts.at(-1)!);
        const savedBeforeRetry = structuredClone(messages.find(message => message.operation_id === retained.operation_id)!);
        const localRow = page.locator(`.chat-message[data-message-id="local:${retained.operation_id}"]`);
        assertEquals(await localRow.count(), 1);
        assertEquals(await localRow.locator("time").count(), 0);
        await editor.fill("editable next draft while outcome is unknown");
        assert(await page.getByRole("button", { name: "Send message", exact: true }).isDisabled());
        await page.getByText("Conversation connection: connected").waitFor();
        assert(subscriptions > subscriptionsBeforeLoss, "ACK-loss socket must actually reconnect/resubscribe");
        assertEquals(await localRow.locator("time").count(), 0);
        await checkTimestamps("reconnect-pending-no-time", messages.filter(message => message.id !== withheldId));
        timestampChecks.push({ stage: "ACK-loss-saved-but-undisclosed", width, colorScheme,
          id: savedBeforeRetry.id, operationId: retained.operation_id, created_at: savedBeforeRetry.created_at,
          localId: `local:${retained.operation_id}`, localTimeCount: 0, subscriptions });
        if (width === 390) {
          const path = join(output, `${width}-${colorScheme}-unknown.png`);
          await page.screenshot({ path, fullPage: true });
          captures.push({
            width,
            colorScheme,
            state: "saved-but-ACK-lost",
            path,
            sha256: await sha256File(path),
            accessibility: await page.locator(".subject-conversation").ariaSnapshot(),
          });
        }
        await page.getByRole("button", { name: "Retry message" }).click();
        await page.locator('.chat-message').filter({ hasText: retained.text }).locator('.chat-delivery').getByText('delivered', { exact: true }).waitFor();
        assertEquals(await page.getByRole('button', { name: 'Retry message' }).count(), 0);
        assertEquals(await page.getByText('Runtime accepted this input. Processing and replies are not confirmed.', { exact: true }).count(), 0);
        const deliveredPath = join(output, `${width}-${colorScheme}-delivered.png`);
        await page.screenshot({ path: deliveredPath, fullPage: true });
        captures.push({ width, colorScheme, state: 'delivered', path: deliveredPath, sha256: await sha256File(deliveredPath) });
        assertEquals(posts.at(-1), retained);
        assertEquals(messages.find(message => message.operation_id === retained.operation_id), savedBeforeRetry);
        assertEquals(await localRow.count(), 0);
        await checkTimestamps("retry-same-saved-identity");
        assertEquals(
          messages.filter((message) => message.operation_id === retained.operation_id).length,
          1,
        );
        assertEquals(await editor.textContent(), "editable next draft while outcome is unknown");
      }
      const editor = page.getByRole('textbox');
      for (const text of ['Earlier unanswered input', 'Latest unanswered input']) {
        await editor.fill(text);
        await page.getByRole('button', { name: 'Send message', exact: true }).click();
        await page.locator('.chat-message').filter({ hasText: text }).getByText('delivered', { exact: true }).waitFor();
      }
      if (mode === 'after') assertEquals(await page.getByText('delivered', { exact: true }).count(), 1);
      for (const state of ['awaiting-reply', 'reply-received']) {
        if (state === 'reply-received') {
          add('Reply to the latest input');
          publish();
          await page.getByText('Reply to the latest input', { exact: true }).waitFor();
          if (mode === 'after') assertEquals(await page.getByText('delivered', { exact: true }).count(), 0);
        }
        await checkTimestamps(state);
        const path = join(output, `${width}-${colorScheme}-${state}.png`);
        await page.screenshot({ path, fullPage: true });
        captures.push({ width, colorScheme, state, path, sha256: await sha256File(path),
          accessibility: await page.locator('.subject-conversation').ariaSnapshot() });
      }
      counts.contexts++;
      await context.close();
    }
  }
  assertEquals(faults, []);
  assertEquals(counts.contexts, 6);
  assertEquals(captures.length, mode === "after" ? 46 : 18);
  result.status = "pass";
} catch (error) {
  result.status = "fail";
  result.failure = error instanceof Error ? error.stack ?? error.message : String(error);
  throw error;
} finally {
  counts.captures = captures.length;
  result.wallClockMs = Math.round(performance.now() - started);
  await Deno.writeTextFile(join(output, "review-context.json"), JSON.stringify(result, null, 2));
  await browser.close();
  await stopOwnedProcesses(owned);
}
