// @vitest-environment happy-dom
import { cleanup, fireEvent, render, screen } from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import AdditionCodeIssuer from "./AdditionCodeIssuer.svelte";
import { authDenial, authUser, whoamiPayload } from "./api.test-fixtures.ts";

const path = "/api/auth/passkeys/addition-code";
const confirmed = "Code revoked. Existing passkeys and sessions are unchanged.";
const unknown = /The result could not be confirmed/;
const owner = {
  ...authUser,
  authenticationReference: "fixture-authentication",
};
const destination = "https://example.test";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

test.each(["503", "response-lost", "400", "403", "new-session"] as const)(
  "revocation followed by %s: the read does not rewrite the operation result",
  async (scenario) => {
    let reads = 0;
    let writes = 0;
    let whoamiReads = 0;
    const fetcher = vi.fn<typeof fetch>().mockImplementation(
      async (input, init) => {
        if (input === "/api/auth/whoami") {
          ++whoamiReads;
          return Response.json({
            ...whoamiPayload({ ...authUser, auth_method: "browser_session" }),
            authentication_reference:
              scenario === "new-session" && whoamiReads >= 5
                ? "fixture-next-session"
                : "fixture-authentication",
          });
        }
        if (input === `${path}/revoke` && init?.method === "POST") {
          writes++;
          if (scenario === "response-lost") {
            throw new TypeError("fixture response lost");
          }
          return Response.json({ revoked: true });
        }
        if (input !== path || init?.method !== "GET") {
          throw new Error("Unexpected request");
        }
        reads++;
        if (reads === 2 && scenario === "503") {
          return new Response(null, { status: 503 });
        }
        if (reads === 2 && (scenario === "400" || scenario === "403")) {
          return new Response(null, { status: Number(scenario) });
        }
        return Response.json({
          user: authUser,
          public_urls: [destination],
          active: writes === 0
            ? {
              issuance_id: "fixture-code",
              target_origin: destination,
              expires_at: "2099-01-01T00:00:00Z",
            }
            : null,
        });
      },
    );
    vi.stubGlobal("fetch", fetcher);
    const { container } = render(AdditionCodeIssuer, {
      owner,
      verify: async () => {},
    });
    container.querySelector("details")!.open = true;
    await fireEvent.click(
      await screen.findByRole("button", { name: "Revoke active code" }),
    );
    if (scenario === "new-session") {
      await screen.findByText(/signed-in account or session changed/);
      expect(reads).toBe(1);
    } else if (scenario === "400" || scenario === "403") {
      await screen.findByText(/Could not confirm access to code status/);
      expect(reads).toBe(2);
    } else {
      await screen.findByText(
        scenario === "503" ? /Could not refresh code status/ : unknown,
      );
      expect(screen.queryByText(confirmed) !== null).toBe(scenario === "503");
      await fireEvent.click(
        screen.getByRole("button", { name: "Refresh code status" }),
      );
      await screen.findByRole("button", { name: "Generate addition code" });
      if (scenario === "503") {
        expect(screen.queryByText(/Could not refresh code status/)).toBeNull();
      }
      if (scenario === "response-lost") {
        expect(screen.getByText(unknown)).toBeTruthy();
      }
      expect(reads).toBe(scenario === "503" ? 3 : 2);
    }
    expect(screen.queryByText(confirmed) !== null).toBe(scenario === "503");
    expect(screen.queryByRole("button", { name: "Revoke active code" }))
      .toBeNull();
    expect(writes).toBe(1);
  },
);

test.each(
  [
    ["lost", false],
    ["lost", true],
    ["rejected", false],
    ["rejected", true],
  ] as const,
)(
  "%s: refresh preserves the notice only for the same session (changed=%s)",
  async (outcome, changed) => {
    let reference = owner.authenticationReference;
    let reads = 0;
    let writes = 0;
    vi.stubGlobal("fetch", async (input: string, init: RequestInit) => {
      if (input === "/api/auth/whoami") {
        return Response.json({
          ...whoamiPayload({ ...authUser, auth_method: "browser_session" }),
          authentication_reference: reference,
        });
      }
      if (input === `${path}/revoke` && init.method === "POST") {
        writes++;
        if (outcome === "lost") throw new TypeError("Fixture response lost");
        return Response.json(authDenial("passkey_activation_required"), {
          status: 400,
        });
      }
      if (input !== path || init.method !== "GET") {
        throw new Error("Unexpected request");
      }
      reads++;
      return Response.json({
        user: authUser,
        public_urls: [destination],
        active: writes === 0
          ? {
            issuance_id: "fixture-code",
            target_origin: destination,
            expires_at: "2099-01-01T00:00:00Z",
          }
          : null,
      });
    });
    const { container } = render(AdditionCodeIssuer, {
      owner,
      verify: async () => {},
    });
    container.querySelector("details")!.open = true;
    await fireEvent.click(
      await screen.findByRole("button", { name: "Revoke active code" }),
    );
    const notice = outcome === "lost"
      ? unknown
      : /revocation request was rejected/;
    await screen.findByText(notice);
    if (changed) reference = "fixture-next-session";
    await fireEvent.click(
      screen.getByRole("button", { name: "Refresh code status" }),
    );
    if (changed) {
      await screen.findByText(/signed-in account or session changed/);
      expect(screen.queryByText(notice)).toBeNull();
    } else {
      await screen.findByRole("button", { name: "Generate addition code" });
      expect(screen.getByText(notice)).toBeTruthy();
    }
    expect(screen.queryByText(confirmed)).toBeNull();
    expect(reads).toBe(changed ? 1 : 2);
    expect(writes).toBe(1);
  },
);
