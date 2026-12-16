// @vitest-environment happy-dom
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import {
  browserSession,
  sessionMutation,
} from "#lib/workspace/auth/session-state.ts";
import { SESSION_CHANGED_EVENT } from "#lib/workspace/auth/hosting.ts";
import Activate from "./+page.svelte";
import Redeem from "../account/add-passkey/+page.svelte";
import {
  authUser,
  credentialFixture,
  registrationOptions,
} from "#lib/workspace/auth/api.test-fixtures.ts";
afterEach(() => {
  cleanup();
  browserSession.invalidate();
  vi.unstubAllGlobals();
});
function gate<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}
function confirmedSession() {
  return {
    actor: { ...authUser, auth_method: "browser_session" },
    authentication_reference: "fixture-authentication",
    session: { kind: "authenticated", expires_at: "2099-01-01T00:00:00Z" },
  };
}
function boundary(
  mode:
    | "success"
    | "pending"
    | "cancel"
    | "unknown"
    | "anonymous"
    | "bob"
    | "reference-mismatch"
    | "unavailable",
) {
  Object.defineProperty(window, "isSecureContext", {
    configurable: true,
    value: true,
  });
  const create = vi.fn(async () => {
    if (mode === "pending") return await new Promise<Credential>(() => {});
    if (mode === "cancel") throw new Error("private diagnostic");
    return credentialFixture();
  });
  vi.stubGlobal("navigator", { credentials: { create } });
  const fetcher = vi.fn<typeof fetch>(async (input) => {
    if (String(input) === "/api/auth/activation/options") {
      return Response.json(registrationOptions);
    }
    if (String(input) === "/api/auth/activation/complete") {
      if (mode === "unknown") throw new Error("private diagnostic");
      return Response.json({
        user: authUser,
        authentication_reference: "fixture-authentication",
      });
    }
    if (String(input) === "/api/auth/whoami") {
      if (mode === "unavailable") {
        return new Response("private diagnostic", { status: 503 });
      }
      if (mode === "anonymous") {
        return Response.json({
          actor: null,
          authentication_reference: null,
          session: { kind: "anonymous" },
        });
      }
      const confirmation = confirmedSession();
      if (mode === "bob") {
        confirmation.actor = {
          ...confirmation.actor,
          user_id: "user-bob",
          account_id: "account-bob",
          handle: "bob",
          display_name: "Bob",
        };
      }
      if (mode === "reference-mismatch") {
        confirmation.authentication_reference = "another-authentication";
      }
      return Response.json(confirmation);
    }
    throw new Error("Unexpected endpoint");
  });
  vi.stubGlobal("fetch", fetcher);
  return { fetcher, create };
}
async function submit() {
  await fireEvent.input(screen.getByLabelText("Account ID (handle)"), {
    target: { value: " ALICE " },
  });
  await fireEvent.input(screen.getByLabelText("Activation code"), {
    target: { value: "synthetic-input-only" },
  });
  await fireEvent.click(
    screen.getByRole("button", { name: "Register Passkey and activate" }),
  );
}
test("activation page shows signed in only after complete confirmation and clears code before browser prompt", async () => {
  const { fetcher } = boundary("success");
  const confirmation = gate<Response>();
  const started = gate<void>();
  const original = fetcher.getMockImplementation()!;
  fetcher.mockImplementation((input, init) => {
    if (String(input) === "/api/auth/whoami") {
      started.resolve();
      return confirmation.promise;
    }
    return original(input, init);
  });
  render(Activate);
  await submit();
  await started.promise;
  expect(screen.queryByText(/You are signed in/)).toBeNull();
  expect(screen.queryByRole("link", { name: "Open Account" })).toBeNull();
  expect((screen.getByLabelText("Activation code") as HTMLInputElement).value)
    .toBe("");
  confirmation.resolve(Response.json(confirmedSession()));
  await screen.findByText(/registration and activation confirmed/);
  expect(fetcher.mock.calls.map(([input]) => input)).toEqual([
    "/api/auth/activation/options",
    "/api/auth/activation/complete",
    "/api/auth/whoami",
  ]);
  expect(screen.queryByLabelText("Activation code")).toBeNull();
  expect(JSON.parse(String(fetcher.mock.calls[0][1]?.body)).handle).toBe(
    "alice",
  );
});
test("pending ceremony never exposes activation or workspace actions and explicit cancel clears the input", async () => {
  const { fetcher } = boundary("pending");
  render(Activate);
  await submit();
  await screen.findByText(/activation has not been confirmed/);
  expect((screen.getByLabelText("Activation code") as HTMLInputElement).value)
    .toBe("");
  expect(screen.queryByText(/You are signed in/)).toBeNull();
  await fireEvent.click(
    screen.getByRole("button", { name: "Cancel registration" }),
  );
  await screen.findByText(/Completion was not sent/);
  expect(fetcher.mock.calls.length).toBe(1);
  expect(
    (screen.getByLabelText("Activation code") as HTMLInputElement).disabled,
  ).toBe(false);
});
for (const mode of ["cancel", "unknown"] as const) {
  test(`${mode} does not claim active or echo diagnostics and distinguishes dispatch`, async () => {
    boundary(mode);
    render(Activate);
    await submit();
    await waitFor(() =>
      expect(screen.getByRole("alert").textContent).toContain(
        mode === "cancel" ? "completion was not sent" : "Do not register again",
      )
    );
    expect(screen.getByRole("alert").textContent).not.toContain(
      "private diagnostic",
    );
    expect(screen.queryByText(/You are signed in/)).toBeNull();
    expect((screen.getByLabelText("Activation code") as HTMLInputElement).value)
      .toBe("");
  });
}

for (
  const mode of [
    "anonymous",
    "bob",
    "reference-mismatch",
    "unavailable",
  ] as const
) {
  test(
    "activation " + mode +
      " confirmation never claims signed in after successful completion",
    async () => {
      const { fetcher, create } = boundary(mode);
      const changed = vi.fn();
      window.addEventListener(SESSION_CHANGED_EVENT, changed);
      try {
        render(Activate);
        await submit();
        await screen.findByRole("alert");
        expect(fetcher.mock.calls.map(([input]) => input)).toEqual([
          "/api/auth/activation/options",
          "/api/auth/activation/complete",
          "/api/auth/whoami",
        ]);
        expect(create).toHaveBeenCalledOnce();
        expect(screen.getByRole("alert").textContent).toContain(
          "Passkey login",
        );
        expect(screen.getByRole("alert").textContent).not.toContain(
          "private diagnostic",
        );
        expect(screen.queryByText(/You are signed in/)).toBeNull();
        expect(screen.queryByRole("link", { name: "Open Account" })).toBeNull();
        expect(
          (screen.getByLabelText("Activation code") as HTMLInputElement).value,
        ).toBe("");
        expect(changed).not.toHaveBeenCalled();
      } finally {
        window.removeEventListener(SESSION_CHANGED_EVENT, changed);
      }
    },
  );
}

test("logout during the activation prompt fences a late credential before completion", async () => {
  const { fetcher, create } = boundary("success");
  const credential = gate<Credential>();
  create.mockReturnValueOnce(credential.promise);
  render(Activate);
  await submit();
  await waitFor(() => expect(create).toHaveBeenCalledOnce());
  sessionMutation("logout");
  credential.resolve(credentialFixture());
  await screen.findByRole("alert");
  expect(fetcher.mock.calls.map(([input]) => input)).toEqual([
    "/api/auth/activation/options",
  ]);
  expect(screen.queryByText(/You are signed in/)).toBeNull();
  expect(screen.queryByRole("link", { name: "Open Account" })).toBeNull();
});

for (const phase of ["prompt", "confirmation"] as const) {
  for (const reason of ["logout", "authentication"] as const) {
    test(`activation UI rejects shared ${reason} stamp during ${phase} before event delivery`, async () => {
      const { create, fetcher } = boundary("success");
      const started = gate<void>();
      const pending = gate<void>();
      const request = fetcher.getMockImplementation()!;
      if (phase === "prompt") {
        create.mockImplementation(async () => {
          started.resolve();
          await pending.promise;
          return credentialFixture();
        });
      } else {fetcher.mockImplementation(async (input, init) => {
          if (String(input) === "/api/auth/whoami") {
            started.resolve();
            await pending.promise;
          }
          return await request(input, init);
        });}
      render(Activate);
      await submit();
      await started.promise;
      const generation = browserSession.authenticationGeneration;
      localStorage.setItem(
        "yoi.browser-auth-generation",
        JSON.stringify({ id: crypto.randomUUID(), reason }),
      );
      expect(browserSession.authenticationGeneration).toBe(generation);
      pending.resolve();
      await screen.findByRole("alert");
      expect(screen.queryByRole("link", { name: "Open Account" })).toBeNull();
      expect(screen.queryByText(/You are signed in/)).toBeNull();
      expect(
        fetcher.mock.calls.filter(([path]) =>
          path === "/api/auth/activation/complete"
        ),
      ).toHaveLength(phase === "prompt" ? 0 : 1);
    });
  }
}

for (const activation of [true, false]) {
  test(`cancel after ${activation ? "activation" : "redemption"} commit keeps saved but ignores a late matching session`, async () => {
    const { fetcher } = boundary("success");
    const started = gate<void>(), confirmation = gate<Response>();
    const original = fetcher.getMockImplementation()!;
    fetcher.mockImplementation((input, init) => {
      const path = String(input);
      if (path.endsWith("whoami")) {
        started.resolve();
        return confirmation.promise;
      }
      return original(
        path.replace("passkeys/addition-code", "activation"),
        init,
      );
    });
    if (activation) {
      render(Activate);
      await submit();
    } else {
      render(Redeem);
      for (const id of ["addition-handle", "addition-code"]) {
        await fireEvent.input(document.getElementById(id)!, {
          target: { value: "alice" },
        });
      }
      await fireEvent.click(
        screen.getByRole("button", { name: "Add passkey to existing account" }),
      );
    }
    await started.promise;
    await fireEvent.click(
      screen.getByRole("button", {
        name: activation ? "Cancel registration" : "Stop waiting",
      }),
    );
    expect(screen.getByRole("alert").textContent).toContain("Passkey saved");
    const late = Response.json(confirmedSession());
    const read = vi.spyOn(late.body!, "getReader");
    confirmation.resolve(late);
    await waitFor(() => {
      expect(read).toHaveBeenCalledOnce();
      expect(late.body!.locked).toBe(false);
    });
    expect(screen.getByRole("alert").textContent).toContain(
      "Do not register again",
    );
    expect(screen.queryByText(/You are signed in/)).toBeNull();
    expect(
      fetcher.mock.calls.filter(([path]) => String(path).endsWith("/complete")),
    ).toHaveLength(1);
  });
}
