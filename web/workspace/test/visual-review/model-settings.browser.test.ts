/// <reference lib="dom" />
import { assert, assertEquals } from "jsr:@std/assert@1.0.19";
import { chromium } from "npm:playwright@1.59.1";
import {
  startOwnedProcesses,
  stopOwnedProcesses,
} from "../../../../tools/web-ux/src/processes.ts";
import type {
  ConfigState,
  ModelPair,
} from "../../src/lib/workspace/console/worker-config.ts";

// Real built Console, generated frame validation, history projection and input controls.
// Only the external API/Worker are synthetic; no Runtime, model or live service runs.
Deno.test("Worker model settings in the actual isolated Console", async () => {
  const before = Deno.args.includes("--before");
  const executableFlag = Deno.args.indexOf("--browser-executable");
  const executablePath = executableFlag < 0
    ? undefined
    : Deno.args[executableFlag + 1];
  const root = new URL("../../../../", import.meta.url).pathname;
  const build = Deno.args.find((arg) => arg.startsWith("--build="))?.slice(
    "--build=".length,
  ) ?? `${root}web/workspace/build`;
  const output = `${root}web/workspace/target/web-ux/model-settings/${
    before ? "before" : "after"
  }`;
  await Deno.mkdir(output, { recursive: true });
  const listener = Deno.listen({ hostname: "127.0.0.1", port: 0 });
  const port = (listener.addr as Deno.NetAddr).port;
  listener.close();
  const base = `http://127.0.0.1:${port}`;
  const processes = await startOwnedProcesses(
    [{
      id: "model-console-fixture",
      command: Deno.execPath(),
      args: [
        "run",
        "--allow-net",
        "--allow-read",
        `${root}tools/web-ux/browser-tests/console_live_fixture_server.ts`,
        String(port),
        build,
      ],
      readyUrl: `${base}/health`,
      readyTimeoutMs: 10000,
    }],
    import.meta.filename!,
    `${output}/process-logs`,
    [],
  );
  const records: unknown[] = [];
  try {
    const browser = await chromium.launch({ headless: true, executablePath });
    try {
      for (const theme of ["light", "dark"] as const) {
        for (const width of [1440, 768, 390]) {
          const context = await browser.newContext({
            viewport: { width, height: 900 },
            colorScheme: theme,
            reducedMotion: "reduce",
          });
          try {
            const page = await context.newPage();
            page.setDefaultTimeout(5000);
            const errors: string[] = [];
            const expected: string[] = [];
            const trace: string[] = [];
            const first = "catalog/first";
            const second =
              "catalog/team/models/second-with-a-long-public-catalog-reference";
            const submits: unknown[] = [];
            let config: ConfigState & {
              effective: ModelPair;
              pending: ModelPair | null;
            } = {
              key: "core.model",
              state_sequence: 0,
              effective: { ref: first, reasoning: "high" },
              pending: null,
              failure: null,
            };
            let writable = true;
            let holdRead = false;
            let mode: "accept" | "hold" | "reject" | "failure" = "accept";
            let release: (() => void) | null = null;
            let emit: (event: unknown) => void = () => {
              throw new Error("Fixture socket not ready");
            };
            let publishGreeting: () => void = () => {
              throw new Error("Fixture snapshot not ready");
            };
            const applied = [{
              kind: "config_applied",
              entry_id: "config-history-1",
              timestamp: 2,
              provenance: "legacy_unknown",
              key: "core.model",
              previous: "catalog/legacy",
              value: config.effective,
            }];
            page.on("pageerror", (error) => errors.push(String(error)));
            page.on("console", (message) => {
              if (message.type() === "error") {
                errors.push(
                  `${message.text()} ${JSON.stringify(message.location())}`,
                );
              }
            });
            page.on("requestfailed", (request) => {
              if (
                request.method() === "GET" &&
                request.failure()?.errorText === "net::ERR_ABORTED"
              ) {
                expected.push(
                  `superseded GET ${new URL(request.url()).pathname}`,
                );
              } else {errors.push(
                  `${request.method()} ${request.url()} ${request.failure()?.errorText}`,
                );}
            });
            await page.route(
              "**/ticket-mentions?*",
              (route) =>
                route.fulfill({
                  json: {
                    workspace_id: "console-live-review",
                    items: [],
                    next_cursor: null,
                  },
                }),
            );
            await page.route("**/session/history?*", async (route) => {
              const response = await route.fetch();
              const body = await response.json();
              if (!before) {
                body.page.turns[0].entries.splice(1, 0, applied[0]);
                body.page.turns[0].entries.push(...applied.slice(1));
              }
              await route.fulfill({ json: body });
            });
            await page.routeWebSocket("**/protocol/ws", (socket) => {
              const server = socket.connectToServer();
              let subscription = "";
              const frame = (event: unknown) => ({
                protocol_version: 2,
                frame: "event",
                message: {
                  event: "event",
                  data: {
                    subscription_id: subscription,
                    payload: {
                      event: "worker_protocol",
                      data: { worker_id: "worker-a", event },
                    },
                  },
                },
              });
              emit = (event) => socket.send(JSON.stringify(frame(event)));
              server.onMessage((message) => {
                const incoming = JSON.parse(String(message));
                const snapshot = incoming.message?.payload?.snapshot;
                if (snapshot?.topic === "worker_protocol") {
                  subscription = incoming.message.payload.subscription_id;
                  const initial = snapshot.data.events.find((
                    event: { event: string },
                  ) => event.event === "snapshot");
                  const originalEntries = initial.data.session.entries;
                  const update = () => ({
                    ...initial,
                    data: {
                      ...initial.data,
                      greeting: {
                        ...initial.data.greeting,
                        model: config.effective.ref,
                        reasoning:
                          typeof config.effective.reasoning === "string"
                            ? {
                              kind: "effort",
                              effort: config.effective.reasoning,
                            }
                            : typeof config.effective.reasoning === "number"
                            ? {
                              kind: "budget_tokens",
                              budget_tokens: config.effective.reasoning,
                            }
                            : null,
                        context_window: config.effective.ref === second
                          ? 32000
                          : 200000,
                        context_usage: {
                          tokens: config.effective.ref === second ? 1800 : 2400,
                          source: "estimated",
                        },
                      },
                      session: {
                        ...initial.data.session,
                        entries: before ? originalEntries : [
                          ...originalEntries.slice(0, 1),
                          applied[0],
                          ...originalEntries.slice(1),
                          ...applied.slice(1),
                        ],
                      },
                    },
                  });
                  snapshot.data.events = [update()];
                  publishGreeting = () =>
                    emit({
                      event: "greeting",
                      data: { greeting: update().data.greeting },
                    });
                }
                socket.send(JSON.stringify(incoming));
              });
              const apply = () => {
                if (!config.pending || config.failure !== null) return;
                const entry = {
                  ...applied[0],
                  entry_id: `config-live-${config.state_sequence}`,
                  timestamp: Date.now(),
                  previous: config.effective.ref,
                  value: config.pending,
                };
                applied.push(entry);
                config = {
                  ...config,
                  state_sequence: config.state_sequence + 1,
                  effective: config.pending,
                  pending: null,
                  failure: null,
                };
                emit({ event: "session_entry_committed", data: { entry } });
                publishGreeting();
              };
              socket.onMessage((message) => {
                const outgoing = JSON.parse(String(message));
                if (outgoing.frame !== "worker_protocol") {
                  server.send(message);
                  return;
                }
                const method = outgoing.message.method;
                trace.push(method.method);
                const result = (result: unknown) =>
                  emit({
                    event: "config_result",
                    data: { request_id: method.params.request_id, result },
                  });
                if (method.method === "config_list") {
                  result({
                    kind: "listed",
                    settings: [{
                      key: "core.model",
                      owner: "core",
                      value_schema: { type: "object" },
                      writable,
                      apply_at: "run_boundary",
                      choices: [{
                        label: "First model",
                        value: first,
                        metadata: {
                          efforts: ["low", "medium", "high"],
                          budget_tokens: false,
                        },
                      }, {
                        label: "Second model · long catalog reference",
                        value: second,
                        metadata: {
                          efforts: ["custom", "high"],
                          budget_tokens: false,
                        },
                      }, {
                        label: "Plain",
                        value: "catalog/plain",
                        metadata: { efforts: [], budget_tokens: false },
                      }, {
                        label: "Budget",
                        value: "catalog/budget",
                        metadata: { efforts: [], budget_tokens: true },
                      }],
                    }],
                  });
                } else if (method.method === "config_get") {
                  if (holdRead) {
                    release = () => result({ kind: "value", state: config });
                  } else result({ kind: "value", state: config });
                } else if (method.method === "config_set") {
                  assertEquals(method.params.key, "core.model");
                  assertEquals(
                    method.params.expected_state_sequence,
                    config.state_sequence,
                  );
                  assert(
                    [first, second, "catalog/plain"].includes(
                      method.params.value.ref,
                    ),
                  );
                  assertEquals(Object.keys(method.params.value).sort(), [
                    "reasoning",
                    "ref",
                  ]);
                  if (mode === "reject") {
                    result({
                      kind: "rejected",
                      code: "conflict",
                      message:
                        "Another UI updated the model. Refresh before selecting again.",
                    });
                    return;
                  }
                  // Hold the receipt, not the accepted write. A run can apply
                  // the pair first and a later read must win over the receipt.
                  const value = method.params.value;
                  config = {
                    ...config,
                    state_sequence: config.state_sequence + 1,
                    pending: value.ref === config.effective.ref &&
                        value.reasoning === config.effective.reasoning
                      ? null : value,
                    failure: mode === "failure"
                      ? "Model client preparation failed; no new-model request was made."
                      : null,
                  };
                  const accepted = config;
                  const respond = () => {
                    trace.push("config_set_result");
                    result({ kind: "value", state: accepted });
                  };
                  if (mode === "hold") release = respond;
                  else respond();
                } else if (
                  method.method === "resume" || method.method === "pause"
                ) {
                  if (method.method === "resume") apply();
                  emit({
                    event: "worker_state",
                    data: {
                      snapshot: {
                        state_sequence: Date.now(),
                        last_command_id: method.params.command.command_id,
                        flow: { kind: "none" },
                        state: {
                          kind: "busy",
                          state: {
                            kind: "run",
                            state: method.method === "pause"
                              ? "paused"
                              : "running",
                          },
                        },
                      },
                    },
                  });
                } else {
                  if (method.method === "submit") {
                    submits.push(method.params);
                    if (submits.length === 1) return;
                    apply();
                  }
                  server.send(message);
                }
              });
            });
            const response = await page.goto(
              `${base}/w/console-live-review/workers/W-901-console-live-fixture/console`,
            );
            assertEquals(response?.status(), 200);
            await page.locator(".cm-content[contenteditable=true]").waitFor();
            await page.getByText("Ready. Choose a Feature", { exact: false })
              .waitFor();
            const modelAlert = page.locator(".workspace-alert.error").filter({
              hasText: "Model settings",
            });
            async function capture(state: string) {
              if (!before) {
                assertEquals(
                  await page.locator("#worker-model-status").count(),
                  0,
                );
              }
              const filename = `${theme}-${width}-${state}.png`;
              await page.screenshot({
                path: `${output}/${filename}`,
                fullPage: true,
              });
              const sha256 = Array.from(
                new Uint8Array(
                  await crypto.subtle.digest(
                    "SHA-256",
                    await Deno.readFile(`${output}/${filename}`),
                  ),
                ),
              ).map((v) => v.toString(16).padStart(2, "0")).join("");
              const overflow = await page.evaluate(() =>
                document.documentElement.scrollWidth > innerWidth
              );
              records.push({
                theme,
                width,
                state,
                filename,
                sha256,
                browser: browser.version(),
                documentStatus: response?.status(),
                errors: [...errors],
                expected: [...expected],
                trace: [...trace],
                overflow,
                accessibility: await page.locator("body").ariaSnapshot(),
              });
              assert(!overflow, "Page must not overflow horizontally");
            }
            const editor = page.locator(".cm-content");
            const panel = page.getByRole("dialog", {
              name: "Worker model settings",
            });
            const trigger = page.getByRole("button", {
              name: /Model for this Worker/,
            });
            const chooser = panel.locator(".chooser[aria-disabled=false]");
            const slider = panel.getByRole("slider");
            const pending = panel.getByText(/Pending ·/);
            async function open() {
              await trigger.click();
              await chooser.waitFor();
            }
            async function select(ref: string) {
              await chooser.click();
              await panel.locator(".choices button").filter({ hasText: ref })
                .click();
            }
            async function submit() {
              await editor.click();
              await page.keyboard.type("Send now");
              await page.keyboard.press("Control+Enter");
              await page.waitForFunction(() =>
                document.querySelector(".cm-content")?.textContent === ""
              );
            }
            await trigger.waitFor();
            await capture("idle");
            if (!before) {
              await page.getByText("Model applied", { exact: true }).waitFor();
              await editor.click();
              await page.keyboard.type("Keep this draft");
              const bounds = await editor.boundingBox();
              await open();
              assertEquals(await editor.boundingBox(), bounds);
              assertEquals(await slider.getAttribute("max"), "3");
              await capture("panel");
              await chooser.press("Enter");
              await page.keyboard.press("ArrowDown");
              await capture("choices");
              await page.keyboard.press("Enter");
              await pending.waitFor();
              assertEquals(config.pending, { ref: second, reasoning: "high" });
              assertEquals(await slider.getAttribute("max"), "2");
              await slider.press("ArrowLeft");
              await pending.waitFor();
              assertEquals(config.pending, {
                ref: second,
                reasoning: "custom",
              });
              await capture("effort-only");
              await select(first);
              await pending.waitFor();
              assertEquals(config.pending, { ref: first, reasoning: null });
              const box = await slider.boundingBox();
              assert(box);
              await page.mouse.move(box.x + 8, box.y + box.height / 2);
              await page.mouse.down();
              await page.mouse.move(
                box.x + box.width * 0.67,
                box.y + box.height / 2,
                { steps: 10 },
              );
              await panel.getByText("Effort · medium").waitFor();
              assertEquals(trace.filter((m) => m === "config_set").length, 3);
              await capture("drag");
              await page.mouse.up();
              await pending.waitFor();
              assertEquals(trace.filter((m) => m === "config_set").length, 4);
              assertEquals(config.pending, { ref: first, reasoning: "medium" });
              await page.keyboard.press("Escape");
              await panel.waitFor({ state: "hidden" });
              assert(
                await trigger.evaluate((el) => document.activeElement === el),
              );
              assertEquals(await editor.innerText(), "Keep this draft");
              assertEquals(await editor.boundingBox(), bounds);
              await open();
              await panel.getByText("Effort · medium").waitFor();
              await select("catalog/plain");
              await pending.waitFor();
              assertEquals(await slider.count(), 0);
              await capture("unsupported");
              mode = "hold";
              const receipts = trace.filter((m) => m === "config_set_result").length;
              await select(second);
              await panel.getByText("Requesting…").waitFor();
              await capture("requesting-before-submit");
              await editor.click();
              await page.keyboard.press("Control+Enter");
              const retry = page.getByRole("button", {
                name: "Retry admission",
              });
              await retry.click();
              await retry.waitFor({ state: "hidden" });
              assertEquals(submits.length, 2);
              assertEquals(submits[1], submits[0]);
              assertEquals(trace.filter((m) => m === "config_set_result").length, receipts);
              assertEquals(config.effective, { ref: second, reasoning: null });
              await capture("submitted-before-setting-reply");
              assert(release);
              (release as () => void)();
              await page.getByText("Model applied", { exact: true }).nth(1)
                .waitFor();
              await open();
              assertEquals(await chooser.getAttribute("aria-label"), `Choose model: ${second}`);
              assertEquals(await pending.count(), 0);
              mode = "accept";
              emit({
                event: "worker_state",
                data: { snapshot: {
                  state_sequence: Date.now(),
                  last_command_id: 0,
                  flow: { kind: "none" },
                  state: { kind: "busy", state: { kind: "run", state: "running" } },
                } },
              });
              await page.getByRole("button", { name: "Cancel current turn" }).waitFor();
              await select("catalog/plain");
              await pending.waitFor();
              await capture("running-pending");
              config = {
                ...config,
                state_sequence: config.state_sequence + 1,
                failure: "Unsolicited preparation failure",
              };
              emit({
                event: "config_result",
                data: {
                  request_id: "",
                  result: { kind: "value", state: config },
                },
              });
              await modelAlert.getByText("Unsolicited preparation failure", { exact: false }).waitFor();
              await capture("unsolicited-failure");
              emit({
                event: "worker_state",
                data: {
                  snapshot: {
                    state_sequence: Date.now(),
                    last_command_id: 0,
                    flow: { kind: "none" },
                    state: {
                      kind: "busy",
                      state: { kind: "run", state: "paused" },
                    },
                  },
                },
              });
              mode = "hold";
              release = null;
              const receiptsBeforeContinue = trace.filter((m) => m === "config_set_result").length;
              await select(first);
              await panel.getByText("Requesting…").waitFor();
              await capture("paused-before-continue");
              await editor.click();
              await page.keyboard.press("Enter");
              await page.getByRole("button", { name: "Cancel current turn" })
                .waitFor();
              assertEquals(trace.filter((m) => m === "resume").length, 1);
              assertEquals(trace.filter((m) => m === "config_set_result").length, receiptsBeforeContinue);
              assertEquals(config.effective, { ref: first, reasoning: null });
              await capture("continued-before-setting-reply");
              assert(release);
              (release as () => void)();
              mode = "reject";
              await open();
              assertEquals(await pending.count(), 0);
              await select(second);
              await modelAlert.getByText(/Another UI updated/).waitFor();
              await chooser.waitFor();
              assertEquals(
                await chooser.getAttribute("aria-label"),
                `Choose model: ${first}`,
              );
              await capture("rejected");
              emit({
                event: "worker_state",
                data: { snapshot: {
                  state_sequence: Date.now(),
                  last_command_id: 0,
                  flow: { kind: "none" },
                  state: { kind: "idle" },
                } },
              });
              await page.getByRole("button", { name: "Cancel current turn" })
                .waitFor({ state: "hidden" });
              await submit();
              assertEquals(submits.length, 3);
              await open();
              mode = "failure";
              await select(second);
              await modelAlert.getByText(/Model client preparation failed/).waitFor();
              await capture("application-failure");
              await submit();
              assertEquals(submits.length, 4);
              await page.reload();
              await open();
              assertEquals(
                await chooser.getAttribute("aria-label"),
                `Choose model: ${second}`,
              );
              await capture("reconnected");
              if (width === 1440 && theme === "light") {
                mode = "hold";
                await select(first);
                await page.getByText(/Configuration result unknown/).waitFor({
                  timeout: 15000,
                });
                await chooser.waitFor();
                await capture("timeout");
                await submit();
                assertEquals(submits.length, 5);
                assert(release);
                (release as () => void)();
                await open();
                await chooser.waitFor();
                assertEquals(await chooser.getAttribute("aria-label"), `Choose model: ${first}`);
              }
              if (width === 768 && theme === "dark") {
                await submit();
                assertEquals(submits.length, 5);
                holdRead = true;
                release = null;
                await trigger.click();
                await panel.getByText("Reading…").waitFor();
                await submit();
                assertEquals(submits.length, 6);
                assert(release);
                holdRead = false;
                (release as () => void)();
              }
              config = {
                ...config,
                effective: { ref: first, reasoning: 4096 },
                pending: null,
                failure: null,
                state_sequence: config.state_sequence + 1,
              };
              mode = "accept";
              await page.reload();
              await page.getByText("Ready. Choose a Feature", { exact: false })
                .waitFor();
              await editor.click();
              await page.keyboard.type(":rewind");
              await page.keyboard.press("Control+Enter");
              const rewind = page.getByRole("button", {
                name: "Rewind to selected input",
              });
              await rewind.waitFor();
              await trigger.press("Enter");
              await chooser.waitFor();
              await capture("legacy-budget");
              await chooser.press("Enter");
              await panel.locator(".choices").waitFor();
              await page.keyboard.press("ArrowDown");
              await page.keyboard.press("Escape");
              await panel.locator(".choices").waitFor({ state: "hidden" });
              await chooser.press("Enter");
              await panel.locator(".choices").waitFor();
              await page.keyboard.press("ArrowDown");
              await page.keyboard.press("Enter");
              await pending.waitFor();
              assertEquals(config.pending, { ref: second, reasoning: null });
              await page.keyboard.press("Escape");
              await panel.waitFor({ state: "hidden" });
              await rewind.waitFor();
              assert(!trace.includes("rewind_to"));
              config = {
                ...config,
                pending: null,
                state_sequence: config.state_sequence + 1,
              };
              await page.reload();
              await open();
              await panel.getByText("Token budget: 4096", { exact: true })
                .waitFor();
              await slider.press("ArrowRight");
              await pending.waitFor();
              assertEquals(config.pending, { ref: first, reasoning: "low" });
              await capture("budget-to-effort");
              writable = false;
              config = {
                ...config,
                effective: { ref: "catalog/budget", reasoning: -1 },
                pending: null,
                failure: null,
                state_sequence: config.state_sequence + 1,
              };
              await page.reload();
              await trigger.click();
              await panel.getByText("Read-only").waitFor();
              await panel.getByText("Dynamic token budget").waitFor();
              assert(
                (await trigger.innerText()).includes("dynamic token budget"),
              );
              assertEquals(await slider.count(), 0);
              await capture("read-only");
              await page.getByRole("switch", { name: "Overview", exact: true })
                .click();
              await page.getByText("Model applied", { exact: true }).nth(2)
                .waitFor();
              assertEquals(
                await page.getByText("Model applied", { exact: true }).count(),
                applied.length,
              );
              await capture("reconnected-normal-history");
            }
            assertEquals(errors, []);
          } catch (error) {
            const failedPage = context.pages()[0];
            const filename = `${theme}-${width}-failure.png`;
            if (failedPage) {
              await failedPage.screenshot({
                path: `${output}/${filename}`,
                fullPage: true,
              });
            }
            records.push({
              theme,
              width,
              filename,
              failure: String(error),
              accessibility: await failedPage?.locator("body").ariaSnapshot(),
            });
            throw error;
          } finally {
            await context.close();
          }
        }
      }
    } finally {
      await browser.close();
    }
  } finally {
    await Deno.writeTextFile(
      `${output}/review-context.json`,
      JSON.stringify(records, null, 2),
    );
    await stopOwnedProcesses(processes);
  }
});
