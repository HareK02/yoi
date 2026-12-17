/// <reference lib="dom" />
import { assert, assertEquals } from "jsr:@std/assert@1.0.19";
import { chromium } from "npm:playwright@1.59.1";
import {
  startOwnedProcesses,
  stopOwnedProcesses,
} from "../../../../tools/web-ux/src/processes.ts";
import type { ConfigState } from "../../src/lib/workspace/console/worker-config.ts";

// Real built Console, generated frame validation, history projection and input controls.
// Only the external API/Worker are synthetic; no Runtime, model or live service runs.
Deno.test("Worker model settings in the actual isolated Console", async () => {
  const before = Deno.args.includes("--before");
  const executableFlag = Deno.args.indexOf("--browser-executable");
  const executablePath = executableFlag < 0
    ? undefined
    : Deno.args[executableFlag + 1];
  const root = new URL("../../../../", import.meta.url).pathname;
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
        `${root}web/workspace/build`,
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
            let config: ConfigState = {
              key: "core.model",
              state_sequence: 0,
              effective: first,
              pending: null,
              failure: null,
            };
            let writable = true;
            let mode: "accept" | "hold" | "reject" | "failure" | "timeout" =
              "accept";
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
              value: first,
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
                        model: config.effective,
                        context_window: config.effective === second
                          ? 32000
                          : 200000,
                        context_usage: {
                          tokens: config.effective === second ? 1800 : 2400,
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
                if (
                  typeof config.pending !== "string" || config.failure !== null
                ) return;
                const entry = {
                  ...applied[0],
                  entry_id: `config-live-${config.state_sequence}`,
                  timestamp: Date.now(),
                  previous: String(config.effective),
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
                      value_schema: { type: "string" },
                      writable,
                      apply_at: "run_boundary",
                      choices: [{ label: "First model", value: first }, {
                        label: "Second model · long catalog reference",
                        value: second,
                      }],
                    }],
                  });
                } else if (method.method === "config_get") {
                  result({ kind: "value", state: config });
                } else if (method.method === "config_set") {
                  assertEquals(method.params.key, "core.model");
                  assertEquals(
                    method.params.expected_state_sequence,
                    config.state_sequence,
                  );
                  assert([first, second].includes(method.params.value));
                  if (mode === "timeout") return;
                  if (mode === "reject") {
                    result({
                      kind: "rejected",
                      code: "conflict",
                      message:
                        "Another UI updated the model. Refresh before selecting again.",
                    });
                    return;
                  }
                  // Hold only the receipt: the Worker can apply the setting before the reply arrives.
                  config = {
                    ...config,
                    state_sequence: config.state_sequence + 1,
                    pending: method.params.value === config.effective
                      ? null
                      : method.params.value,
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
                  if (method.method === "submit") apply();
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
            const refresh = page.getByRole("button", {
              name: "Refresh model settings",
              exact: true,
            });
            async function waitForModel(value: string) {
              await page.waitForFunction((value) => {
                const select = document.querySelector<HTMLSelectElement>(
                  ".composer-model-select",
                );
                return select?.value === value && !select.disabled &&
                  !select.title.includes("Pending:");
              }, value);
            }
            const picker = page.getByRole("combobox", {
              name: "Model for this Worker",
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
            if (!before) {
              await picker.waitFor();
              await waitForModel(first);
              assertEquals(await refresh.count(), 0);
              assert(
                trace.includes("config_list") && trace.includes("config_get"),
              );
              await page.getByText("Model applied", { exact: true }).waitFor();
            }
            await capture("idle");
            if (!before) {
              mode = "hold";
              await picker.selectOption(second);
              await page.waitForFunction(
                (text) =>
                  document.querySelector(".composer-model-select")
                    ?.getAttribute("title") === text,
                `Requesting ${second}…`,
              );
              async function submit(text: string) {
                const count = trace.filter((method) =>
                  method === "submit"
                ).length;
                await page.locator(".cm-content").click();
                await page.keyboard.type(text);
                await page.keyboard.press("Control+Enter");
                await page.waitForFunction(() =>
                  document.querySelector(".cm-content")?.textContent === ""
                );
                assertEquals(
                  trace.filter((method) => method === "submit").length,
                  count + 1,
                );
              }
              await submit("Send while the setting reply is pending.");
              assert(!trace.includes("config_set_result"));
              await capture("submitted-before-setting-reply");
              assert(release);
              (release as () => void)();
              await waitForModel(second);
              assertEquals(
                trace.filter((method) => method === "submit").length,
                1,
              );
              assert(
                trace.indexOf("config_set") < trace.indexOf("submit") &&
                  trace.indexOf("submit") < trace.indexOf("config_set_result"),
              );
              await page.getByText(`${first} → ${second}`, { exact: true })
                .waitFor();
              assertEquals(
                await page.getByText("Model applied", { exact: true }).count(),
                2,
              );
              await page.waitForFunction(
                (model) =>
                  document.querySelector(".worker-model")?.textContent
                    ?.includes(model),
                second,
              );
              const footer = page.getByLabel("Worker model and context", {
                exact: true,
              });
              assert(
                (await footer.locator(".worker-context").getAttribute("title"))
                  ?.includes("1.8k / 32.0k (6%)"),
              );
              await capture("applied-history");

              // Running selection stays usable and does not pause/cancel the Worker.
              mode = "accept";
              emit({
                event: "worker_state",
                data: {
                  snapshot: {
                    state_sequence: Date.now(),
                    last_command_id: 0,
                    flow: { kind: "none" },
                    state: {
                      kind: "busy",
                      state: { kind: "run", state: "running" },
                    },
                  },
                },
              });
              await page.getByRole("button", {
                name: "Cancel current turn",
                exact: true,
              }).waitFor();
              assert(await picker.isEnabled());
              await picker.selectOption(first);
              await page.waitForFunction(
                (text) =>
                  document.querySelector(".composer-model-select")
                    ?.getAttribute("title") === text,
                `Current: ${second} · Pending: ${first}`,
              );
              await capture("running-pending");
              // Apply/preparation publications are unsolicited (no request receipt).
              // A failed boundary may have no ConfigApplied event or snapshot.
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
              await modelAlert.getByText("Unsolicited preparation failure", {
                exact: false,
              }).waitFor();
              await capture("unsolicited-failure");
              config = {
                ...config,
                state_sequence: config.state_sequence + 1,
                failure: null,
              };
              emit({
                event: "config_result",
                data: {
                  request_id: "",
                  result: { kind: "value", state: config },
                },
              });
              await modelAlert.getByText("Unsolicited preparation failure", {
                exact: false,
              }).waitFor({ state: "hidden" });
              await page.waitForFunction(() =>
                !(document.querySelector(
                  ".composer-model-select",
                ) as HTMLSelectElement).disabled
              );
              await page.evaluate(() =>
                (document.activeElement as HTMLElement)?.blur()
              );
              await page.keyboard.press("Control+c");
              await page.getByRole("button", {
                name: "Cancel current turn",
                exact: true,
              }).waitFor({ state: "hidden" });
              assert(trace.includes("pause"));
              // Reselect effective to cancel pending, then choose again before Continue.
              await picker.selectOption(second);
              await waitForModel(second);
              mode = "hold";
              release = null;
              await picker.selectOption(first);
              await page.waitForFunction(
                (text) =>
                  document.querySelector(".composer-model-select")
                    ?.getAttribute("title") === text,
                `Requesting ${first}…`,
              );
              await page.locator(".cm-content").click();
              await page.keyboard.press("Enter");
              await page.getByText("Model applied", { exact: true }).nth(2)
                .waitFor();
              assertEquals(
                trace.filter((method) => method === "resume").length,
                1,
              );
              await capture("continued-before-setting-reply");
              assert(release);
              (release as () => void)();
              await waitForModel(first);
              assertEquals(
                trace.filter((method) => method === "resume").length,
                1,
              );
              await page.getByText("Model applied", { exact: true }).nth(2)
                .waitFor();
              assertEquals(
                await page.getByText("Model applied", { exact: true }).count(),
                3,
              );

              emit({
                event: "worker_state",
                data: {
                  snapshot: {
                    state_sequence: Date.now(),
                    last_command_id: 0,
                    flow: { kind: "none" },
                    state: { kind: "idle" },
                  },
                },
              });
              await page.getByRole("button", {
                name: "Cancel current turn",
                exact: true,
              }).waitFor({ state: "hidden" });
              mode = "reject";
              await picker.selectOption(second);
              await modelAlert.getByText("conflict:", { exact: false })
                .waitFor();
              await submit("Send after the model change was rejected.");
              await refresh.waitFor();
              assertEquals(await modelAlert.count(), 1);
              await capture("rejected");
              mode = "accept";
              await refresh.click();
              await page.waitForFunction(() =>
                !(document.querySelector(
                  ".composer-model-select",
                ) as HTMLSelectElement).disabled
              );
              mode = "failure";
              await picker.selectOption(second);
              await modelAlert.getByText("Model application failed:", {
                exact: false,
              }).waitFor();
              await submit("Send despite a model application failure.");
              await capture("application-failure");

              // One full timeout case, not a repeated ten-second matrix.
              if (width === 1440 && theme === "light") {
                mode = "accept";
                await picker.selectOption(first);
                await page.waitForFunction(() =>
                  !(document.querySelector(
                    ".composer-model-select",
                  ) as HTMLSelectElement).disabled
                );
                mode = "timeout";
                await picker.selectOption(second);
                await modelAlert.getByText("Configuration result unknown.", {
                  exact: false,
                }).waitFor({ timeout: 15000 });
                await submit("Send after a configuration timeout.");
                await capture("unknown");
                mode = "accept";
              }
              config = { ...config, pending: null, failure: null };
              writable = false;
              await refresh.click();
              await picker.waitFor({ state: "hidden" });
              await refresh.waitFor({ state: "hidden" });
              await modelAlert.waitFor({ state: "hidden" });
              await capture("read-only");
              writable = true;
              await page.reload();
              await picker.waitFor();
              await waitForModel(first);
              assertEquals(await refresh.count(), 0);
              await page.getByText("Model applied", { exact: true }).nth(2)
                .waitFor();
              assertEquals(
                await page.getByText("Model applied", { exact: true }).count(),
                3,
              );
              await page.getByRole("switch", { name: "Overview", exact: true })
                .click();
              await page.getByText("Model applied", { exact: true }).nth(2)
                .waitFor();
              assertEquals(
                await page.getByText("Model applied", { exact: true }).count(),
                3,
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
