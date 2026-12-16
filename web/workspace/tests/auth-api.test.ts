declare const Deno: {
  test(name: string, fn: () => void | Promise<void>): void;
};

import {
  addPasskey,
  loadWhoami,
  loginWithPasskey,
  readBoundedAuthResponseJson,
  registerPasskey,
} from "../src/lib/workspace/auth/api.ts";

import {
  authDenial,
  authUser,
  credentialFixture,
  loginOptions,
  registrationOptions,
} from "../src/lib/workspace/auth/api.test-fixtures.ts";

function assertEquals(actual: unknown, expected: unknown): void {
  if (JSON.stringify(actual) !== JSON.stringify(expected)) {
    throw new Error(
      `expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`,
    );
  }
}

async function assertRejects(
  promise: Promise<unknown>,
  expectedMessage: string,
  forbiddenContent?: string,
): Promise<void> {
  try {
    await promise;
  } catch (error) {
    if (!(error instanceof Error) || error.message !== expectedMessage) {
      throw new Error("unexpected rejection");
    }
    if (
      forbiddenContent !== undefined && error.message.includes(forbiddenContent)
    ) {
      throw new Error("diagnostic leaked response content");
    }
    return;
  }
  throw new Error("expected rejection");
}

Deno.test("bounded auth response reader parses a valid JSON object", async () => {
  const response = new Response('{"status":"pending"}', {
    headers: { "content-type": "application/json" },
  });
  assertEquals(await readBoundedAuthResponseJson(response), {
    status: "pending",
  });
});

Deno.test("bounded auth response reader rejects declared and streamed oversize bodies", async () => {
  await assertRejects(
    readBoundedAuthResponseJson(
      new Response("{}", { headers: { "content-length": "262145" } }),
    ),
    "Invalid auth response: response body exceeds the size limit.",
  );

  const chunk = new Uint8Array(131_073);
  const response = new Response(
    new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(chunk);
        controller.enqueue(chunk);
        controller.close();
      },
    }),
  );
  await assertRejects(
    readBoundedAuthResponseJson(response),
    "Invalid auth response: response body exceeds the size limit.",
  );
});

Deno.test("auth requests do not expose non-success response content", async () => {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = () =>
    Promise.resolve(
      new Response('{"message":"access-secret"}', {
        status: 401,
        headers: { "content-type": "application/json" },
      }),
    );
  try {
    await assertRejects(
      loadWhoami(),
      "Auth request failed (401).",
      "access-secret",
    );
  } finally {
    globalThis.fetch = originalFetch;
  }
});

Deno.test("bounded auth response reader rejects invalid JSON without echoing content", async () => {
  const sensitive = "access-secret";
  await assertRejects(
    readBoundedAuthResponseJson(new Response(`{${sensitive}`)),
    "Invalid auth response: response body is not valid JSON.",
    sensitive,
  );
});

async function withBrowserBoundary(
  fetcher: typeof fetch,
  run: (calls: { create: number; get: number }) => Promise<void>,
) {
  const descriptors = new Map(
    ["fetch", "window", "navigator"].map((key) => [
      key,
      Object.getOwnPropertyDescriptor(globalThis, key),
    ]),
  );
  const calls = { create: 0, get: 0 };
  Object.defineProperties(globalThis, {
    fetch: { configurable: true, writable: true, value: fetcher },
    window: {
      configurable: true,
      value: { location: { origin: "https://yoi.example" } },
    },
    navigator: {
      configurable: true,
      value: {
        credentials: {
          create: (options: CredentialCreationOptions) => {
            calls.create++;
            assertEquals([
              ...new Uint8Array(options.publicKey!.challenge as ArrayBuffer),
            ], [1, 2, 3]);
            assertEquals([
              ...new Uint8Array(options.publicKey!.user.id as ArrayBuffer),
            ], [4, 5, 6]);
            return Promise.resolve(credentialFixture());
          },
          get: (options: CredentialRequestOptions) => {
            calls.get++;
            assertEquals(options.publicKey!.allowCredentials, []);
            return Promise.resolve(credentialFixture(true));
          },
        },
      },
    },
  });
  try {
    await run(calls);
  } finally {
    for (const [key, descriptor] of descriptors) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
  }
}

for (const purpose of ["registration", "addition"] as const) {
  Deno.test(`${purpose} adapter uses only its own options and complete routes with session credentials`, async () => {
    const requests: { path: string; init: RequestInit }[] = [];
    await withBrowserBoundary(async (input, init) => {
      requests.push({ path: String(input), init: init! });
      return Response.json(
        String(input) === "/api/auth/whoami"
          ? {
            actor: { ...authUser, auth_method: "browser_session" },
            authentication_reference: "fixture-authentication",
            session: {
              kind: "authenticated",
              expires_at: "2099-01-01T00:00:00Z",
            },
          }
          : String(input).endsWith("/options")
          ? registrationOptions
          : {
            user: authUser,
            authentication_reference: "fixture-authentication",
          },
      );
    }, async (calls) => {
      const user = purpose === "registration"
        ? await registerPasskey("alice", "Alice")
        : await addPasskey();
      assertEquals(user, {
        user: authUser,
        authentication_reference: "fixture-authentication",
      });
      assertEquals(calls, { create: 1, get: 0 });
    });
    assertEquals(requests.map(({ path }) => path), [
      ...(purpose === "addition" ? ["/api/auth/whoami"] : []),
      `/api/auth/passkeys/${purpose}/options`,
      `/api/auth/passkeys/${purpose}/complete`,
    ]);
    for (const { path, init } of requests) {
      assertEquals(
        init.method ?? "GET",
        path.endsWith("/whoami") ? "GET" : "POST",
      );
      assertEquals(init.credentials, "same-origin");
      assertEquals(init.headers, { "content-type": "application/json" });
    }
    const ceremony = requests.filter(({ path }) => !path.endsWith("/whoami"));
    assertEquals(
      JSON.parse(String(ceremony[0].init.body)),
      purpose === "registration"
        ? {
          handle: "alice",
          display_name: "Alice",
          browser_origin: "https://yoi.example",
        }
        : {
          expected_user_id: authUser.user_id,
          expected_account_id: authUser.account_id,
          expected_authentication_reference: "fixture-authentication",
          browser_origin: "https://yoi.example",
        },
    );
    const complete = JSON.parse(String(ceremony[1].init.body));
    assertEquals(Object.keys(complete).sort(), ["challenge_id", "credential"]);
    assertEquals(complete.challenge_id, registrationOptions.challenge_id);
    assertEquals(complete.credential.response.attestationObject, "AQID");
    assertEquals(complete.credential.response.transports, ["internal"]);
  });
}

Deno.test("addition rejects expired-session completion without falling back to registration", async () => {
  const paths: string[] = [];
  await withBrowserBoundary(async (input) => {
    paths.push(String(input));
    if (String(input).endsWith("/whoami")) {
      return Response.json({
        actor: { ...authUser, auth_method: "browser_session" },
        authentication_reference: "fixture-authentication",
        session: { kind: "authenticated", expires_at: "2099-01-01T00:00:00Z" },
      });
    }
    return String(input).endsWith("/options")
      ? Response.json(registrationOptions)
      : Response.json(
        authDenial(
          "auth_required",
          "addition credential has expired or been revoked",
        ),
        { status: 403 },
      );
  }, async () => {
    await assertRejects(
      addPasskey(),
      "Passkey complete: session-changed (rejected).",
    );
  });
  assertEquals(paths, [
    "/api/auth/whoami",
    "/api/auth/passkeys/addition/options",
    "/api/auth/passkeys/addition/complete",
  ]);
});

Deno.test("existing-handle registration rejection never starts WebAuthn or retries addition", async () => {
  const paths: string[] = [];
  await withBrowserBoundary(async (input) => {
    paths.push(String(input));
    return Response.json(
      authDenial("auth_handle_exists", "handle is already registered"),
      { status: 400 },
    );
  }, async (calls) => {
    await assertRejects(
      registerPasskey("alice"),
      "Passkey options: rejected (not-sent).",
    );
    assertEquals(calls, { create: 0, get: 0 });
  });
  assertEquals(paths, ["/api/auth/passkeys/registration/options"]);
});

Deno.test("login omits account selection and serializes the assertion", async () => {
  const requests: { path: string; init: RequestInit }[] = [];
  await withBrowserBoundary(async (input, init) => {
    requests.push({ path: String(input), init: init! });
    return Response.json(
      requests.length === 1 ? loginOptions : {
        user: authUser,
        authentication_reference: "fixture-authentication",
      },
    );
  }, async (calls) => {
    assertEquals(await loginWithPasskey(), {
      user: authUser,
      authentication_reference: "fixture-authentication",
    });
    assertEquals(calls, { create: 0, get: 1 });
  });
  assertEquals(requests.map(({ path }) => path), [
    "/api/auth/passkeys/login/options",
    "/api/auth/passkeys/login/complete",
  ]);
  assertEquals(JSON.parse(String(requests[0].init.body)), {
    browser_origin: "https://yoi.example",
  });
  const complete = JSON.parse(String(requests[1].init.body));
  assertEquals(complete.challenge_id, loginOptions.challenge_id);
  assertEquals(complete.credential.response.signature, "AQID");
  assertEquals(complete.credential.response.userHandle, null);
  assertEquals(requests.map(({ init }) => init.credentials), [
    "same-origin",
    "same-origin",
  ]);
});

Deno.test("only an explicit saved completion distinguishes registration from login; no replay", async () => {
  const saved = "passkey_saved_session_unconfirmed";
  for (
    const [phase, status, code, expected] of [
      [
        "complete",
        500,
        saved,
        "complete: session-unconfirmed (saved-session-unconfirmed)",
      ],
      ["complete", 503, saved, "complete: transport (unknown)"],
      [
        "complete",
        500,
        "passkey_completion_unknown",
        "complete: transport (unknown)",
      ],
      ["complete", 400, saved, "complete: invalid-response (unknown)"],
      ["complete", 0, null, "complete: transport (unknown)"],
      ["options", 500, saved, "options: transport (not-sent)"],
    ] as const
  ) {
    let completions = 0;
    await withBrowserBoundary(async (input) => {
      if (String(input).endsWith("/complete")) completions++;
      if (!String(input).endsWith(`/${phase}`)) {
        return Response.json(registrationOptions);
      }
      if (!status) throw new Error("private diagnostic");
      return Response.json({
        error: code,
        message: `${saved}: private diagnostic`,
        diagnostics: [],
      }, { status });
    }, async () => {
      await assertRejects(
        registerPasskey("alice"),
        `Passkey ${expected}.`,
        "private diagnostic",
      );
      assertEquals(completions, phase === "complete" ? 1 : 0);
    });
  }
});

for (const login of [false, true]) {
  Deno.test(`${login ? "login" : "registration"} needs a matching Server refusal, not a status, message, or other ceremony`, async () => {
    const code = login
      ? "webauthn_login_verification_failed"
      : "webauthn_registration_verification_failed";
    const valid = authDenial(code);
    const other = login
      ? "webauthn_registration_verification_failed"
      : "webauthn_login_verification_failed";
    const status = 400;
    const headers = { "content-type": "application/json" };
    const success = { user: authUser, authentication_reference: "fixture" };
    for (
      const [response, reason] of [
        [Response.json(valid, { status }), "rejected (rejected)"],
        [
          Response.json(
            authDenial(
              login ? "unknown_passkey_credential" : "auth_handle_exists",
            ),
            { status },
          ),
          "rejected (rejected)",
        ],
        [
          Response.json(authDenial("expired_passkey_challenge"), { status }),
          "rejected (rejected)",
        ],
        [
          Response.json({
            error: "passkey_saved_session_unconfirmed",
            message: "private diagnostic",
            diagnostics: [],
          }, { status: 500 }),
          login
            ? "transport (unknown)"
            : "session-unconfirmed (saved-session-unconfirmed)",
        ],
        [Response.json(valid, { status: 503 }), "transport (unknown)"],
        [null, "transport (unknown)"],
        ...[
          Response.json(valid, { status, headers: { "content-length": "1" } }),
          new Response(null, { status }),
          new Response("<html>private diagnostic</html>", { status: 403 }),
          new Response("{", { status, headers }),
          new Response(new Uint8Array([255]), { status, headers }),
          Response.json({ ...valid, diagnostics: [] }, { status }),
          Response.json({ ...valid, message: valid.message + "!" }, { status }),
          Response.json({ ...valid, error: "Forbidden" }, { status }),
          Response.json({ ...valid, extra: true }, { status }),
          Response.json({
            ...valid,
            diagnostics: [{ ...valid.diagnostics[0], severity: "warning" }],
          }, { status }),
          Response.json({
            ...valid,
            diagnostics: valid.diagnostics.concat(valid.diagnostics),
          }, { status }),
          Response.json(authDenial(other), { status }),
          Response.json(authDenial(code + "_similar"), { status }),
          Response.json(valid, { status: 403 }),
          Response.json(valid, {
            status,
            headers: { "content-type": "text/html" },
          }),
          Response.json(valid, {
            status,
            headers: { "content-length": "262145" },
          }),
          Response.json(authDenial(code, "x".repeat(132000)), { status }),
          Response.json(success, { status: 202 }),
          Response.json({ ...success, extra: 1 }),
        ].map((r) => [r, "invalid-response (unknown)"] as const),
      ] as const
    ) {
      let count = 0;
      await withBrowserBoundary(async (input) => {
        if (String(input).endsWith("/options")) {
          return Response.json(login ? loginOptions : registrationOptions);
        }
        count++;
        if (!response) throw new Error("private diagnostic");
        return response;
      }, async () => {
        await assertRejects(
          login ? loginWithPasskey() : registerPasskey("alice"),
          `Passkey complete: ${reason}.`,
          "private diagnostic",
        );
        assertEquals(count, 1);
      });
    }
    await withBrowserBoundary(
      async () => Response.json(valid, { status }),
      async (calls) => {
        await assertRejects(
          login ? loginWithPasskey() : registerPasskey("alice"),
          "Passkey options: invalid-response (not-sent).",
        );
        assertEquals(calls, { create: 0, get: 0 });
      },
    );
  });
}
