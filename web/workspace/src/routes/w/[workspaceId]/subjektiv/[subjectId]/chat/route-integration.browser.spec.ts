// @vitest-environment happy-dom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import PageContent from "./PageContent.svelte";
import { browserSession } from "#lib/workspace/auth/session-state.ts";
import { authUser } from "#lib/workspace/auth/api.test-fixtures.ts";
import type { MessagingCommand, MessagingResult } from '#lib/generated/chat-api.ts';
const messaging = vi.hoisted(() => ({ request: vi.fn<(command: MessagingCommand) => Promise<MessagingResult>>() }));
vi.mock('#lib/workspace/multiplexer.ts', () => ({ workspaceMultiplexer: () => ({
  subscribe: () => ({ close: vi.fn() }),
  connectMessaging(listener: { onStatus(status: string): void }) {
    queueMicrotask(() => listener.onStatus('open'));
    return { request: (command: MessagingCommand) => messaging.request(command), close: vi.fn() };
  },
}) }));

const calls: string[] = [];
function routeData(
  workspaceId = "w",
  subjectId = "subject-a",
  accountId = authUser.account_id,
) {
  return {
    workspaceId,
    subjectId,
    accountId,
    subject: {
      data: { id: subjectId, role: `Companion ${subjectId}`, state: "active" },
      error: null,
    },
  };
}
beforeEach(() => {
  calls.length = 0;
  localStorage.clear();
  sessionStorage.clear();
  browserSession.snapshot = {
    kind: "ready",
    value: {
      actor: { ...authUser, auth_method: "browser_session" },
      authentication_reference: "route-integration-fixture",
      session: { kind: "authenticated", expires_at: "2099-01-01T00:00:00Z" },
    },
  };
  messaging.request.mockReset();
  messaging.request.mockImplementation(async command => {
    const conversation = { id: 'conversation', subject_id: 'subject-a', participant_account_id: authUser.account_id, last_user_message_id: null };
    if (command.kind === 'open') return { kind: 'opened', conversation };
    if (command.kind === 'history') return { kind: 'history', page: { conversation, messages: [], has_more: false } };
    if (command.kind === 'subscribe') return { kind: 'subscribed', subscription_id: 'sub', selector: command.selector, page: { conversation, messages: [], has_more: false } };
    throw new Error('unexpected messaging command');
  });
  vi.stubGlobal("fetch", (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(String(input), "https://fixture.invalid");
    calls.push(`${init?.method ?? "GET"} ${url.pathname}`);
    if (url.pathname.endsWith("/body")) {
      return Promise.resolve(Response.json({
        workspace_id: "w",
        subject_id: "subject-a",
        current: null,
        observation: { kind: "absent" },
        can_start: true,
        can_stop: true,
      }));
    }
    throw new Error(`unexpected HTTP request ${url.pathname}`);
  });
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  sessionStorage.clear();
  localStorage.clear();
});

test("canonical chat keeps Subject controls collapsed and independent from the conversation", async () => {
  const ui = render(PageContent, { data: routeData() } as never);
  await screen.findByRole("textbox", { name: "Message to Companion subject-a" });
  const disclosure = ui.container.querySelector('details.body-controls')!;
  expect(disclosure.hasAttribute('open')).toBe(false);
  await fireEvent.click(screen.getByText('Subject controls'));
  await screen.findByRole("button", { name: "Start Subject" });
  expect(
    screen.getByRole("link", { name: "← Subject details" }).getAttribute(
      "href",
    ),
  ).toBe("/w/w/subjektiv/subject-a");
  const body = screen.getByRole("region", { name: "Subject controls" })
    .closest("section")!;
  const conversation = screen.getByRole("textbox").closest("section")!;
  expect(disclosure.contains(body)).toBe(true);
  expect(disclosure.contains(conversation)).toBe(false);
  expect(body.contains(conversation)).toBe(false);
  expect(calls).toContain("GET /api/w/w/subjektiv/subjects/subject-a/body");
  expect(messaging.request.mock.calls.map(([command]) => command.kind)).toEqual(['open', 'history', 'subscribe']);
  expect(messaging.request).toHaveBeenCalledWith({
    kind: 'history',
    selector: { subject_id: 'subject-a', conversation_id: 'conversation', after_sequence: 0 },
    query: { after_sequence: null, before_sequence: Number.MAX_SAFE_INTEGER, limit: 100 },
  });
  expect(calls.some((call) => call.includes('/chat/conversations'))).toBe(false);
  expect(calls.some((call) => /\/body\/(start|stop)/.test(call))).toBe(false);
});

test("auth-generation change removes both children even when the account snapshot is preserved", async () => {
  render(PageContent, { data: routeData() } as never);
  await screen.findByRole("textbox");
  browserSession.invalidate(true);
  await screen.findByRole("alert");
  expect(screen.queryByRole("textbox")).toBeNull();
  expect(screen.queryByRole("region", { name: "Subject controls" }))
    .toBeNull();
  expect(screen.getByRole("alert").textContent).toContain("Reopen this page");
});

test("route reuse with an unconfirmed account never mounts controls or reads the new Subject", async () => {
  const view = render(PageContent, { data: routeData() } as never);
  await screen.findByRole("textbox");
  calls.length = 0;
  await view.rerender(
    {
      data: routeData(
        "other/workspace",
        "other/subject",
        "unconfirmed-account",
      ),
    } as never,
  );
  await waitFor(() => expect(screen.queryByRole("textbox")).toBeNull());
  expect(screen.queryByRole("region", { name: "Subject controls" }))
    .toBeNull();
  expect(
    screen.getByRole("link", { name: "← Subject details" }).getAttribute(
      "href",
    ),
  ).toBe("/w/other%2Fworkspace/subjektiv/other%2Fsubject");
  expect(calls.some((call) => call.includes("other"))).toBe(false);
});
