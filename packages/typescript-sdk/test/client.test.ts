import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import test from "node:test";
import { inspect } from "node:util";
import { gzipSync } from "node:zlib";

import { BrowserRuntimeClient, INTERFACE_VERSION, RuntimeClientError, type Capability, type CommandEnvelope, type EventOptions, type InterfaceErrorCode, type IssuePrincipalRequest } from "../src/index.js";

const TOKEN = "test-bearer-token";
const COMMAND_ID = "00000000-0000-4000-8000-000000000001";
const WORKFLOW_ID = "00000000-0000-4000-8000-000000000002";
const ATTEMPT_ID = "00000000-0000-4000-8000-000000000003";
const NEXT_ATTEMPT_ID = "00000000-0000-4000-8000-000000000004";
const SESSION_ID = "00000000-0000-4000-8000-000000000005";
const REFERENCE_ID = "00000000-0000-4000-8000-000000000006";
const CHECKPOINT_ID = "00000000-0000-4000-8000-000000000007";
const CORRELATION_ID = "00000000-0000-4000-8000-000000000008";
const PAGE_ID = "00000000-0000-4000-8000-000000000009";
const JOB_ID = "job_00000000-0000-4000-8000-000000000010";
const PRINCIPAL_ID = "00000000-0000-4000-8000-000000000011";
const ISSUED_BEARER = "issued-secret-bearer-0123456789";

test("shared reconciliation and event gap responses preserve evidence", async () => {
  const fixtures = JSON.parse(readFileSync(new URL("../../../../crates/bobby-browser-client/tests/fixtures/sdk-responses.json", import.meta.url), "utf8"));
  await withServer((request, response) => writeJson(response, 409, request.url === "/v1/commands" ? fixtures.command : request.url?.startsWith("/v1/recovery/") ? fixtures.recovery : fixtures.eventGap), async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    assert.deepEqual(await client.submit(envelope()), fixtures.command);
    assert.deepEqual(await client.recover(WORKFLOW_ID), fixtures.recovery);
    await assert.rejects(client.events(0)[Symbol.asyncIterator]().next(), (error: unknown) => error instanceof RuntimeClientError && error.kind === "http" && error.eventGap?.earliestAvailable === 9);
  });
});

test("shared SDK responses preserve locate ordinals and accept 0.28.0 inspection evidence", async () => {
  const fixtures = JSON.parse(readFileSync(new URL("../../../../crates/bobby-browser-client/tests/fixtures/sdk-responses.json", import.meta.url), "utf8"));
  const { locateMissWithOrdinal, legacyInspection } = fixtures;
  const legacyLocateMiss = structuredClone(locateMissWithOrdinal);
  delete legacyLocateMiss.evidence[0].record.candidates[0].ordinal;
  const invalidOrdinal = structuredClone(locateMissWithOrdinal);
  invalidOrdinal.evidence[0].record.candidates[0].ordinal = -1;

  for (const [status, outcome] of [
    [500, legacyLocateMiss],
    [500, locateMissWithOrdinal],
    [200, legacyInspection],
  ] as const) {
    await withServer((_request, response) => writeJson(response, status, outcome), async (baseUrl) => {
      const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
      assert.deepEqual(await client.submit(envelope()), outcome);
    });
  }
  await withServer((_request, response) => writeJson(response, 500, invalidOrdinal), async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    await assert.rejects(client.submit(envelope()), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  });
});

test("runtimeInfo accepts a base URL with a version suffix and trailing slashes", async () => {
  await withServer((request, response) => {
    assert.equal(request.url, "/prefix/v1/runtime");
    writeJson(response, 200, { version: "test", capabilities: [], active_sessions: 0, queued_jobs: 0, uptime_ms: 0 });
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl: `${baseUrl}/prefix/v1///`, bearerToken: TOKEN });
    assert.equal((await client.runtimeInfo()).version, "test");
  });
});

test("runtimeInfoForEngine sends and accepts the requested scope", async () => {
  await withServer((request, response) => {
    assert.equal(request.url, "/v1/runtime?engine=firefox");
    writeJson(response, 200, { engineScope: "firefox", version: "test", capabilities: [], active_sessions: 0, queued_jobs: 0, uptime_ms: 1 });
  }, async (baseUrl) => {
    const info = await new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN }).runtimeInfoForEngine("firefox");
    assert.equal(info.engineScope, "firefox");
  });
});

test("runtime info requests opt into lost sessions on either scope", async () => {
  const lostSessions = [{ sessionId: SESSION_ID, pageIds: [PAGE_ID] }];
  await withServer((request, response) => {
    const engineScope = request.url === "/v1/runtime?engine=firefox" ? "firefox" : undefined;
    writeJson(response, 200, {
      version: "test", capabilities: [], active_sessions: 0, queued_jobs: 0, uptime_ms: 1,
      engineScope,
      ...(request.headers["x-bobby-include-lost-sessions"] === "true" ? { lostSessions } : {}),
    });
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    assert.deepEqual((await client.runtimeInfo()).lostSessions, lostSessions);
    assert.deepEqual((await client.runtimeInfoForEngine("firefox")).lostSessions, lostSessions);
  });
});

async function withServer(
  handler: (request: IncomingMessage, response: ServerResponse) => void | Promise<void>,
  run: (baseUrl: string) => Promise<void>,
): Promise<void> {
  const server = createServer(handler);
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  if (!address || typeof address === "string") throw new Error("fixture server did not bind");
  try {
    await run(`http://127.0.0.1:${address.port}`);
  } finally {
    await new Promise<void>((resolve, reject) => server.close((error?: Error) => error ? reject(error) : resolve()));
  }
}

function writeJson(response: ServerResponse, status: number, body: unknown): void {
  response.writeHead(status, { "content-type": "application/json", "x-interface-version": INTERFACE_VERSION });
  response.end(JSON.stringify(body));
}

test("rejects JSON that exceeds the configured limit without Content-Length", async () => {
  await withServer((_request, response) => {
    response.writeHead(200, { "content-type": "application/json" });
    response.write("[]");
    response.end(" ".repeat(31));
  }, async (baseUrl) => {
    const options = { baseUrl, bearerToken: TOKEN, maxJsonResponseBytes: 32 };
    const client = new BrowserRuntimeClient(options);
    await assert.rejects(client.listSessions(), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol" && error.status === 200);
  });
});

test("rejects invalid JSON response limits before transport", () => {
  for (const maximum of [0, -1, 1.5, NaN, Infinity, 256 * 1024 * 1024 + 1]) {
    const options = { baseUrl: "https://runtime.invalid", bearerToken: TOKEN, maxJsonResponseBytes: maximum };
    assert.throws(() => new BrowserRuntimeClient(options), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  }
});

test("accepts an exact JSON byte budget", async () => {
  await withServer((_request, response) => {
    response.writeHead(200, { "content-type": "application/json" });
    response.write("[");
    response.end("]");
  }, async (baseUrl) => {
    assert.deepEqual(await new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN, maxJsonResponseBytes: 2 }).listSessions(), []);
  });
});

test("counts decompressed JSON bytes rather than trusting the compressed Content-Length", async () => {
  const compressed = gzipSync("[]" + " ".repeat(4096));
  assert.ok(compressed.byteLength < 64);
  await withServer((_request, response) => {
    response.writeHead(200, { "content-type": "application/json", "content-encoding": "gzip", "content-length": String(compressed.byteLength) });
    response.end(compressed);
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN, maxJsonResponseBytes: 64 });
    await assert.rejects(client.listSessions(), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol" && /byte limit/.test(error.message));
  });
});

test("oversized declared responses cancel without pulling their bodies", async () => {
  let cancelled = false;
  let pulls = 0;
  const body = new ReadableStream<Uint8Array>({
    pull(controller) { pulls += 1; controller.enqueue(new TextEncoder().encode("[]")); },
    cancel() { cancelled = true; },
  }, { highWaterMark: 0 });
  const client = new BrowserRuntimeClient({
    baseUrl: "https://runtime.invalid", bearerToken: TOKEN, maxJsonResponseBytes: 2,
    fetch: async () => new Response(body, { headers: { "content-type": "application/json", "content-length": "3" } }),
  });
  await assert.rejects(client.listSessions(), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  assert.equal(pulls, 0);
  assert.equal(cancelled, true);
});

test("oversized error JSON is bounded and does not expose its payload", async () => {
  await withServer((_request, response) => {
    response.writeHead(503, { "content-type": "application/json" });
    response.write(JSON.stringify({ error: { message: TOKEN } }));
    response.end(" ".repeat(32));
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN, maxJsonResponseBytes: 32 });
    await assert.rejects(client.listSessions(), (error: unknown) => {
      assert.ok(error instanceof RuntimeClientError);
      assert.equal(error.kind, "protocol");
      assert.equal(error.status, 503);
      assert.match(error.message, /byte limit/);
      assert.doesNotMatch(String(error), new RegExp(TOKEN));
      return true;
    });
  });
});

test("caller abort and deadline cancel stalled JSON without waiting for cancellation hooks", async () => {
  for (const kind of ["aborted", "deadline"] as const) {
    let cancelled = false;
    const body = new ReadableStream<Uint8Array>({
      start(controller) { controller.enqueue(new Uint8Array([91])); },
      cancel() { cancelled = true; return new Promise<void>(() => {}); },
    });
    const tracked = trackedAbortController();
    const client = new BrowserRuntimeClient({
      baseUrl: "https://runtime.invalid", bearerToken: TOKEN,
      fetch: async () => new Response(body, { headers: { "content-type": "application/json" } }),
    });
    const result = client.listSessions({ timeoutMs: kind === "deadline" ? 20 : 10_000, signal: tracked.controller.signal });
    const timer = kind === "aborted" ? setTimeout(() => tracked.controller.abort(), 10) : undefined;
    try {
      await rejectsPromptly(result, (error) => error instanceof RuntimeClientError && error.kind === kind);
      assert.equal(cancelled, true);
      assert.equal(tracked.counts().added, tracked.counts().removed);
    } finally { if (timer !== undefined) clearTimeout(timer); }
  }
});

test("JSON consumption checks elapsed deadlines before timer callbacks can run", async () => {
  const originalNow = Date.now;
  let now = originalNow();
  Date.now = () => now;
  try {
    const body = new ReadableStream<Uint8Array>({
      pull(controller) {
        now += 101;
        controller.enqueue(new Uint8Array([91, 93]));
        controller.close();
      },
    }, { highWaterMark: 0 });
    const client = new BrowserRuntimeClient({
      baseUrl: "https://runtime.invalid", bearerToken: TOKEN,
      fetch: async () => new Response(body, { headers: { "content-type": "application/json" } }),
    });
    await assert.rejects(client.listSessions({ timeoutMs: 100 }), (error: unknown) => error instanceof RuntimeClientError && error.kind === "deadline");
  } finally { Date.now = originalNow; }
});

test("formSnapshot performs a bounded direct page read and validates the canonical response", async () => {
  await withServer((request, response) => {
    assert.equal(request.method, "GET");
    assert.equal(request.url, `/v1/sessions/${SESSION_ID}/pages/${PAGE_ID}/forms?maxControls=7`);
    writeJson(response, 200, { schemaVersion: 1, pageId: PAGE_ID, forms: [], unownedControls: [], truncated: false });
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    const snapshot = await client.formSnapshot(SESSION_ID, PAGE_ID, { maxControls: 7 });
    assert.equal(snapshot.pageId, PAGE_ID);
  });
});

function envelope(): CommandEnvelope {
  return {
    schemaVersion: 2,
    commandId: COMMAND_ID,
    workflowId: WORKFLOW_ID,
    attemptId: ATTEMPT_ID,
    sessionId: SESSION_ID,
    pageId: null,
    deadline: new Date(Date.now() + 10_000).toISOString(),
    command: {
      kind: "primitive",
      input: { kind: "inspect", input: { selector: null, target: null, includeHtml: false } },
    },
  };
}

function trackedAbortController(): { controller: AbortController; counts: () => { added: number; removed: number } } {
  const controller = new AbortController();
  const signal = controller.signal;
  const add = signal.addEventListener.bind(signal);
  const remove = signal.removeEventListener.bind(signal);
  let added = 0;
  let removed = 0;
  Object.defineProperty(signal, "addEventListener", { configurable: true, value(type: "abort", listener: EventListenerOrEventListenerObject, options?: boolean | AddEventListenerOptions) {
    if (type === "abort") added += 1;
    return add(type, listener, options);
  } });
  Object.defineProperty(signal, "removeEventListener", { configurable: true, value(type: "abort", listener: EventListenerOrEventListenerObject, options?: boolean | EventListenerOptions) {
    if (type === "abort") removed += 1;
    return remove(type, listener, options);
  } });
  return { controller, counts: () => ({ added, removed }) };
}

async function rejectsPromptly(promise: Promise<unknown>, validate: (error: unknown) => boolean): Promise<void> {
  const started = Date.now();
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<never>((_resolve, reject) => { timer = setTimeout(() => reject(new Error("operation did not reject promptly")), 200); });
  try { await assert.rejects(Promise.race([promise, timeout]), (error: unknown) => validate(error)); }
  finally { if (timer !== undefined) clearTimeout(timer); }
  assert.ok(Date.now() - started < 200, "operation did not reject promptly");
}

test("preserves reconciliation metadata without exposing the bearer token", async () => {
  await withServer((request, response) => {
    assert.equal(request.headers.authorization, `Bearer ${TOKEN}`);
    writeJson(response, 409, { error: {
      code: "idempotencyConflict", layer: "interface", message: "reconcile", correlationId: CORRELATION_ID,
      commandId: COMMAND_ID, retryable: false, retryAfterMs: null, reconciliationRequired: true, requiredCapability: null,
    } });
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    await assert.rejects(client.submit(envelope()), (error: unknown) => {
      assert.ok(error instanceof RuntimeClientError);
      const runtimeError = error as RuntimeClientError;
      assert.equal(runtimeError.code, "idempotencyConflict");
      assert.equal(runtimeError.reconciliationRequired, true);
      assert.equal(runtimeError.commandId, COMMAND_ID);
      assert.doesNotMatch(runtimeError.message, new RegExp(TOKEN));
      assert.doesNotMatch(String(runtimeError), new RegExp(TOKEN));
      return true;
    });
  });
});

test("listSessions returns the broker session array", async () => {
  const time = new Date().toISOString();
  const session = { id: SESSION_ID, profile: "default", proxy: null, page_ids: [], created_at: time, last_used_at: time, execution_policy: { javascriptEvaluation: false, visionAssist: false, fingerprint: false, humanize: false, passwordManager: false } };
  await withServer((request, response) => {
    assert.equal(request.method, "GET");
    assert.equal(request.url, "/v1/sessions");
    writeJson(response, 200, [session]);
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    const sessions = await client.listSessions();
    assert.equal(sessions.length, 1);
    assert.equal(sessions[0]?.id, SESSION_ID);
  });
});

test("createSession returns the session's password manager policy", async () => {
  const time = new Date().toISOString();
  const executionPolicy = { javascriptEvaluation: false, visionAssist: false, fingerprint: false, humanize: false, passwordManager: true };
  await withServer((request, response) => {
    assert.equal(request.method, "POST");
    assert.equal(request.url, "/v1/sessions");
    writeJson(response, 200, { id: SESSION_ID, profile: "default", proxy: null, page_ids: [], created_at: time, last_used_at: time, execution_policy: executionPolicy });
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    const session = await client.createSession({ profile: "default", proxy: null, executionPolicy: { passwordManager: true } });
    assert.deepEqual(session.execution_policy, executionPolicy);
  });
});

test("job helpers submit, read, and cancel through the typed HTTP contract", async () => {
  const time = new Date().toISOString();
  const requests: Array<{ method: string | undefined; url: string | undefined; idempotencyKey: string | undefined; body: unknown }> = [];
  let call = 0;
  await withServer(async (request, response) => {
    const chunks: Buffer[] = [];
    for await (const chunk of request) chunks.push(Buffer.from(chunk));
    requests.push({
      method: request.method,
      url: request.url,
      idempotencyKey: request.headers["idempotency-key"] as string | undefined,
      body: chunks.length === 0 ? undefined : JSON.parse(Buffer.concat(chunks).toString("utf8")),
    });
    call += 1;
    if (call === 1) return writeJson(response, 201, { jobId: JOB_ID, status: "pending" });
    if (call === 2) return writeJson(response, 200, {
      id: JOB_ID, name: "echo", priority: "high", status: "completed", payload: { hello: "world" },
      createdAt: time, startedAt: time, completedAt: time, retryCount: 0, maxRetries: 1,
      result: { jobId: JOB_ID, success: true, output: { hello: "world" }, error: null, completedAt: time },
      error: null, timeoutMs: 5_000, correlationId: CORRELATION_ID,
    });
    response.writeHead(204);
    response.end();
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    const submitted = await client.submitJob(
      { name: "echo", payload: { hello: "world" }, priority: "high", maxRetries: 1, timeoutMs: 5_000 },
      { idempotencyKey: "echo-1" },
    );
    assert.equal(submitted.jobId, JOB_ID);
    assert.equal((await client.jobStatus(JOB_ID)).status, "completed");
    await client.cancelJob(JOB_ID);
  });
  assert.deepEqual(requests, [
    { method: "POST", url: "/v1/jobs", idempotencyKey: "echo-1", body: { name: "echo", payload: { hello: "world" }, priority: "high", maxRetries: 1, timeoutMs: 5_000 } },
    { method: "GET", url: `/v1/jobs/${JOB_ID}`, idempotencyKey: undefined, body: undefined },
    { method: "DELETE", url: `/v1/jobs/${JOB_ID}`, idempotencyKey: undefined, body: undefined },
  ]);
});

test("job helpers reject invalid inputs and malformed nested responses", async () => {
  let calls = 0;
  const offline = new BrowserRuntimeClient({
    baseUrl: "https://runtime.invalid",
    bearerToken: TOKEN,
    fetch: async () => { calls += 1; throw new Error("unexpected transport"); },
  });
  await assert.rejects(offline.submitJob({ name: "   " }), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  await assert.rejects(offline.jobStatus("not-a-job"), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  await assert.rejects(offline.cancelJob("job_../escape"), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  assert.equal(calls, 0);

  await withServer((_request, response) => writeJson(response, 200, {
    id: JOB_ID, name: "echo", priority: "normal", status: "completed", payload: null,
    createdAt: new Date().toISOString(), startedAt: null, completedAt: new Date().toISOString(),
    retryCount: 0, maxRetries: 3,
    result: { jobId: JOB_ID, success: true, output: null, error: null, completedAt: "bad-time" },
    error: null, timeoutMs: null, correlationId: null,
  }), async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    await assert.rejects(client.jobStatus(JOB_ID), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  });
});

test("issuePrincipal posts the request and revokePrincipal deletes the principal", async () => {
  const input: IssuePrincipalRequest = { principalId: PRINCIPAL_ID, capabilities: ["session:read", "page:read"], expiresAt: "2030-01-01T00:00:00.000Z" };
  const answer = { bearer: ISSUED_BEARER, ...input };
  const requests: Array<{ method: string | undefined; url: string | undefined; idempotencyKey: string | undefined; body: unknown }> = [];
  await withServer(async (request, response) => {
    const chunks: Buffer[] = [];
    for await (const chunk of request) chunks.push(Buffer.from(chunk));
    requests.push({
      method: request.method,
      url: request.url,
      idempotencyKey: request.headers["idempotency-key"] as string | undefined,
      body: chunks.length === 0 ? undefined : JSON.parse(Buffer.concat(chunks).toString("utf8")),
    });
    if (request.method === "POST") return writeJson(response, 201, answer);
    response.writeHead(204);
    response.end();
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    assert.deepEqual(await client.issuePrincipal(input, { idempotencyKey: "issue-1" }), answer);
    await client.revokePrincipal(PRINCIPAL_ID);
  });
  assert.deepEqual(requests, [
    { method: "POST", url: "/v1/principals", idempotencyKey: "issue-1", body: input },
    { method: "DELETE", url: `/v1/principals/${PRINCIPAL_ID}`, idempotencyKey: undefined, body: undefined },
  ]);
});

test("principal calls reject invalid input before any request", async () => {
  const input: IssuePrincipalRequest = { principalId: PRINCIPAL_ID, capabilities: ["session:read"], expiresAt: "2030-01-01T00:00:00Z" };
  let requests = 0;
  await withServer((_request, response) => { requests += 1; writeJson(response, 201, { bearer: ISSUED_BEARER, ...input }); }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    const protocol = (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol";
    await assert.rejects(client.issuePrincipal({ ...input, principalId: "not-a-uuid" }), protocol);
    await assert.rejects(client.issuePrincipal({ ...input, capabilities: [] }), protocol);
    await assert.rejects(client.issuePrincipal({ ...input, capabilities: ["session:unknown" as Capability] }), protocol);
    await assert.rejects(client.issuePrincipal({ ...input, expiresAt: "tomorrow" }), protocol);
    await assert.rejects(client.revokePrincipal("not-a-uuid"), protocol);
  });
  assert.equal(requests, 0);
});

test("a malformed issue response never exposes the returned bearer", async () => {
  const input: IssuePrincipalRequest = { principalId: PRINCIPAL_ID, capabilities: ["session:read"], expiresAt: "2030-01-01T00:00:00Z" };
  const answer = { bearer: ISSUED_BEARER, ...input };
  for (const [status, body] of [
    [200, answer],
    [201, { ...answer, principalId: SESSION_ID }],
    [201, { ...answer, extra: true }],
  ] as const) {
    await withServer((_request, response) => writeJson(response, status, body), async (baseUrl) => {
      const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
      await assert.rejects(client.issuePrincipal(input), (error: unknown) => {
        assert.ok(error instanceof RuntimeClientError);
        assert.equal(error.kind, "protocol");
        for (const text of [error.message, inspect(error), JSON.stringify(error)]) assert.ok(!text.includes(ISSUED_BEARER));
        return true;
      });
    });
  }
});

test("context helpers encode inputs and validate response shapes", async () => {
  const answer = { target: { role: "textbox", accessibleName: "Email" }, confidence: 0.9, observedAt: { kind: "persisted" }, source: "observed" } as const;
  const requests: string[] = [];
  await withServer((request, response) => {
    requests.push(request.url ?? "");
    if (request.url?.startsWith("/v1/context/ask?")) writeJson(response, 200, { answer, hit: true });
    else if (request.url?.startsWith("/v1/context/neighbors?")) writeJson(response, 200, { neighbors: null, hit: false, reason: "notRemembered", nextStep: "a11y_snapshot" });
    else writeJson(response, 200, { site: null });
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    assert.equal((await client.contextAsk(SESSION_ID, PAGE_ID, "Email address")).answer?.target.accessibleName, "Email");
    assert.equal((await client.contextNeighbors(SESSION_ID, PAGE_ID, "Next & continue")).neighbors, null);
    assert.equal((await client.contextSite("https://example.test/a b")).site, null);
  });
  assert.deepEqual(requests, [
    `/v1/context/ask?sessionId=${SESSION_ID}&pageId=${PAGE_ID}&description=Email+address`,
    `/v1/context/neighbors?sessionId=${SESSION_ID}&pageId=${PAGE_ID}&description=Next+%26+continue`,
    "/v1/context/site/https%3A%2F%2Fexample.test%2Fa%20b",
  ]);
});

test("context helpers reject invalid input before transport", async () => {
  let calls = 0;
  const client = new BrowserRuntimeClient({
    baseUrl: "https://runtime.invalid",
    bearerToken: TOKEN,
    fetch: async () => { calls += 1; throw new Error("unexpected transport"); },
  });
  await assert.rejects(client.contextAsk("bad", PAGE_ID, "Email"), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  await assert.rejects(client.contextNeighbors(SESSION_ID, PAGE_ID, ""), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  await assert.rejects(client.contextSite(""), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  assert.equal(calls, 0);
});

test("context helpers preserve context capability errors", async () => {
  const client = new BrowserRuntimeClient({
    baseUrl: "https://runtime.invalid",
    bearerToken: TOKEN,
    fetch: async () => new Response(JSON.stringify({ error: {
      code: "missingCapability", layer: "interface", message: "denied", correlationId: CORRELATION_ID,
      commandId: null, retryable: false, retryAfterMs: null, reconciliationRequired: false, requiredCapability: "context:read",
    } }), { status: 403, headers: { "content-type": "application/json" } }),
  });
  await assert.rejects(client.contextSite("https://example.test"), (error: unknown) => error instanceof RuntimeClientError && error.requiredCapability === "context:read");
});

test("recoveryStatus returns the checkpoint status", async () => {
  const time = new Date().toISOString();
  const checkpoint = {
    schemaVersion: 1, checkpointId: CHECKPOINT_ID, workflowId: WORKFLOW_ID, attemptId: ATTEMPT_ID,
    sessionId: SESSION_ID, pageId: "00000000-0000-4000-8000-000000000009",
    restartUrl: "https://example.test", currentUrl: "https://example.test",
    cursor: null, boundaryCommandId: null, recoveryClass: "replayable",
    invariants: [], replayableInputs: [], evidence: [], recoveryHistory: [], recoveryReceipts: [], createdAt: time,
  };
  await withServer((request, response) => {
    assert.equal(request.method, "GET");
    assert.equal(request.url, `/v1/recovery/${WORKFLOW_ID}`);
    writeJson(response, 200, { workflowId: WORKFLOW_ID, checkpoint, receipts: [] });
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    const status = await client.recoveryStatus(WORKFLOW_ID);
    assert.equal(status.checkpoint.workflowId, WORKFLOW_ID);
    await assert.rejects(client.recoveryStatus("not-a-uuid"), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  });
});

test("deleteSession sends DELETE and accepts 204", async () => {
  await withServer((request, response) => {
    assert.equal(request.method, "DELETE");
    assert.equal(request.url, `/v1/sessions/${SESSION_ID}`);
    response.writeHead(204);
    response.end();
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    await client.deleteSession(SESSION_ID);
    await assert.rejects(client.deleteSession("not-a-uuid"), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  });
});

test("does not retry a POST command after a transport failure", async () => {
  let requests = 0;
  await withServer((request) => {
    requests += 1;
    request.socket.destroy();
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    await assert.rejects(client.submit(envelope()), RuntimeClientError);
  });
  assert.equal(requests, 1);
});

test("retries safe event polling transport failures and ends on an event gap", async () => {
  let requests = 0;
  await withServer((request, response) => {
    requests += 1;
    if (requests === 1) {
      request.socket.destroy();
      return;
    }
    writeJson(response, 409, {
      error: { code: "invalidRequest", layer: "interface", message: "event history has a cursor gap", correlationId: CORRELATION_ID, commandId: null, retryable: false, retryAfterMs: null, reconciliationRequired: false, requiredCapability: null },
      gap: { reason: "historyLost", earliestAvailable: 9 },
    });
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    await assert.rejects(async () => {
      for await (const _event of client.events(0, { maxTransportRetries: 1, retryDelayMs: 0 })) {
        // An EventGap must terminate before yielding an event.
      }
    }, (error: unknown) => error instanceof RuntimeClientError && error.eventGap?.earliestAvailable === 9);
  });
  assert.equal(requests, 2);
});

test("rejects a malformed structured error instead of assigning it typed metadata", async () => {
  await withServer((_request, response) => {
    writeJson(response, 409, { error: {
      code: "notAContractCode", layer: "interface", message: "bad", correlationId: CORRELATION_ID,
      commandId: null, retryable: false, retryAfterMs: null, reconciliationRequired: false, requiredCapability: null,
    } });
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    await assert.rejects(client.submit(envelope()), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol" && error.code === undefined);
  });
});

test("streams artifact bytes and rejects a digest mismatch at stream completion", async () => {
  const bytes = new TextEncoder().encode("artifact");
  const digest = "c7c5c1d70c5dec4416ab6158afd0b223ef40c29b1dc1f97ed9428b94d4cadb1c";
  await withServer((_request, response) => {
    response.writeHead(200, { "content-type": "application/octet-stream", "content-length": String(bytes.byteLength) });
    response.end(bytes);
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    const stream = await client.artifact({ referenceId: REFERENCE_ID, artifactId: COMMAND_ID, bytes: bytes.byteLength, sha256: digest, mediaType: "application/octet-stream" });
    const reader = stream.getReader();
    let received = "";
    while (true) {
      const next = await reader.read();
      if (next.done) break;
      received += new TextDecoder().decode(next.value);
    }
    assert.equal(received, "artifact");

    const bad = await client.artifact({ referenceId: REFERENCE_ID, artifactId: COMMAND_ID, bytes: bytes.byteLength, sha256: "00".repeat(32), mediaType: "application/octet-stream" });
    const badReader = bad.getReader();
    await assert.rejects(badReader.read(), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol" && error.message === "Artifact verification failed");
  });
});

test("rejects a command outcome whose HTTP status does not match its variant", async () => {
  await withServer((_request, response) => writeJson(response, 200, { status: "policyDenied", commandId: COMMAND_ID, error: { code: "policyDenied", message: "denied", layer: "workflow", retryable: false } }), async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    await assert.rejects(client.submit(envelope()), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  });
});

test("a completed pressKey outcome carries keyPress evidence", async () => {
  const command: CommandEnvelope = { ...envelope(), pageId: PAGE_ID, command: { kind: "primitive", input: { kind: "pressKey", input: { key: "Tab", modifiers: ["shift"] } } } };
  const outcome = (focused: unknown) => ({ status: "completed", commandId: COMMAND_ID, evidence: [{ kind: "keyPress", key: "Tab", modifiers: ["shift"], focused }] });
  const answers = [outcome({ tag: "input", role: "textbox", name: "Last name" }), outcome({ role: "textbox" })];
  await withServer((_request, response) => writeJson(response, 200, answers.shift()), async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    assert.deepEqual(await client.submit(command), outcome({ tag: "input", role: "textbox", name: "Last name" }));
    await assert.rejects(client.submit(command), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  });
});

test("enforces the broker status table for every command outcome variant", async () => {
  const cases = [
    [200, { status: "completed", commandId: COMMAND_ID, evidence: [] }],
    [503, { status: "retryableFailure", commandId: COMMAND_ID, error: { code: "internal", message: "x", layer: "workflow", retryable: true } }],
    [409, { status: "needsReconciliation", commandId: COMMAND_ID, error: { code: "internal", message: "x", layer: "workflow", retryable: false }, evidence: [] }],
    [403, { status: "policyDenied", commandId: COMMAND_ID, error: { code: "policyDenied", message: "x", layer: "workflow", retryable: false } }],
    [429, { status: "resourceExhausted", commandId: COMMAND_ID, error: { code: "resourceExhausted", message: "x", layer: "workflow", retryable: true }, retryAfterMs: 1 }],
    [422, { status: "failed", commandId: COMMAND_ID, error: { code: "invalidRequest", message: "x", layer: "workflow", retryable: false } }],
    [500, { status: "failed", commandId: COMMAND_ID, error: { code: "internal", message: "x", layer: "workflow", retryable: false } }],
    [200, { status: "restarted", commandId: COMMAND_ID, priorAttemptId: ATTEMPT_ID, attemptId: NEXT_ATTEMPT_ID, reason: "x", evidence: [] }],
  ] as const;
  for (const [status, outcome] of cases) {
    await withServer((_request, response) => writeJson(response, status, outcome), async (baseUrl) => {
      const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
      assert.equal((await client.submit(envelope())).status, outcome.status);
    });
    await withServer((_request, response) => writeJson(response, 418, outcome), async (baseUrl) => {
      const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
      await assert.rejects(client.submit(envelope()), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
    });
  }
});

test("enforces the broker status table for every recovery decision variant", async () => {
  const cases = [
    [200, { status: "resumed", checkpointId: CHECKPOINT_ID, attemptId: ATTEMPT_ID, evidence: [] }],
    [409, { status: "needsReconciliation", checkpointId: CHECKPOINT_ID, attemptId: ATTEMPT_ID, reason: "x", evidence: [] }],
    [200, { status: "restarted", checkpointId: CHECKPOINT_ID, lineage: { workflowId: WORKFLOW_ID, abandonedAttemptId: ATTEMPT_ID, attemptId: NEXT_ATTEMPT_ID, reason: "x" }, evidence: [] }],
  ] as const;
  for (const [status, decision] of cases) {
    await withServer((_request, response) => writeJson(response, status, decision), async (baseUrl) => {
      const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
      assert.equal((await client.recover(WORKFLOW_ID)).status, decision.status);
    });
    await withServer((_request, response) => writeJson(response, 418, decision), async (baseUrl) => {
      const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
      await assert.rejects(client.recover(WORKFLOW_ID), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
    });
  }
});

test("rejects an over-limit artifact reference before issuing a request", async () => {
  let requests = 0;
  await withServer((_request, response) => { requests += 1; response.end(); }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN, maxArtifactBytes: 1 });
    await assert.rejects(client.artifact({ referenceId: REFERENCE_ID, artifactId: COMMAND_ID, bytes: 2, sha256: "00".repeat(32), mediaType: "application/octet-stream" }), RuntimeClientError);
  });
  assert.equal(requests, 0);
});

test("rejects invalid artifact UUIDs, IDs, digests, and numeric bounds before fetch", async () => {
  let requests = 0;
  const client = new BrowserRuntimeClient({
    baseUrl: "https://runtime.invalid",
    bearerToken: TOKEN,
    fetch: async () => { requests += 1; return new Response(); },
  });
  for (const bytes of [Number.NaN, Number.POSITIVE_INFINITY, -1, 0.5, Number.MAX_SAFE_INTEGER + 1]) {
    await assert.rejects(client.artifact({ referenceId: REFERENCE_ID, artifactId: COMMAND_ID, bytes, sha256: "00".repeat(32), mediaType: "application/octet-stream" }), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  }
  for (const reference of [
    { referenceId: "not-a-uuid", artifactId: COMMAND_ID, bytes: 0, sha256: "00".repeat(32), mediaType: "application/octet-stream" },
    { referenceId: REFERENCE_ID, artifactId: "not/an/artifact", bytes: 0, sha256: "00".repeat(32), mediaType: "application/octet-stream" },
    { referenceId: REFERENCE_ID, artifactId: COMMAND_ID, bytes: 0, sha256: "AA".repeat(32), mediaType: "application/octet-stream" },
  ]) await assert.rejects(client.artifact(reference), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  assert.equal(requests, 0);
});

test("requires exact artifact content length and compares media-type essence on both sides", async () => {
  const bytes = new TextEncoder().encode("artifact");
  const reference = { referenceId: REFERENCE_ID, artifactId: COMMAND_ID, bytes: bytes.byteLength, sha256: "c7c5c1d70c5dec4416ab6158afd0b223ef40c29b1dc1f97ed9428b94d4cadb1c", mediaType: "application/octet-stream; profile=binary" };
  const headerCases: Array<Record<string, string>> = [
    { "content-type": "application/octet-stream" },
    { "content-type": "application/octet-stream", "content-length": String(bytes.byteLength + 1) },
    { "content-type": "text/plain", "content-length": String(bytes.byteLength) },
  ];
  for (const headers of headerCases) {
    const client = new BrowserRuntimeClient({ baseUrl: "https://runtime.invalid", bearerToken: TOKEN, fetch: async () => new Response(bytes, { status: 200, headers }) });
    await assert.rejects(client.artifact(reference), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  }

  const client = new BrowserRuntimeClient({ baseUrl: "https://runtime.invalid", bearerToken: TOKEN, fetch: async () => new Response(bytes, { status: 200, headers: { "content-type": "Application/Octet-Stream; charset=binary", "content-length": String(bytes.byteLength) } }) });
  const result = await new Response(await client.artifact(reference)).bytes();
  assert.deepEqual(result, bytes);
});

test("keeps the deadline active while a JSON body stalls after headers", async () => {
  await withServer((_request, response) => {
    response.writeHead(200, { "content-type": "application/json" });
    response.write("{");
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    await assert.rejects(client.runtimeInfo({ timeoutMs: 15 }), (error: unknown) => error instanceof RuntimeClientError && error.kind === "deadline");
  });
});

test("caller abort remains active through a stalled JSON body and releases its listener", async () => {
  const tracked = trackedAbortController();
  await withServer((_request, response) => {
    response.writeHead(200, { "content-type": "application/json" });
    response.write("{");
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    const operation = client.runtimeInfo({ signal: tracked.controller.signal, timeoutMs: 10_000 });
    setTimeout(() => tracked.controller.abort(), 15);
    await rejectsPromptly(operation, (error) => error instanceof RuntimeClientError && error.kind === "aborted");
  });
  assert.deepEqual(tracked.counts(), { added: 1, removed: 1 });
});

test("deadline during a delayed artifact chunk rejects before exposing bytes", async () => {
  const bytes = new TextEncoder().encode("artifact");
  await withServer((_request, response) => {
    response.writeHead(200, { "content-type": "application/octet-stream", "content-length": String(bytes.byteLength) });
    response.flushHeaders();
    setTimeout(() => response.end(bytes), 250);
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    const stream = await client.artifact({ referenceId: REFERENCE_ID, artifactId: COMMAND_ID, bytes: bytes.byteLength, sha256: "c7c5c1d70c5dec4416ab6158afd0b223ef40c29b1dc1f97ed9428b94d4cadb1c", mediaType: "application/octet-stream" }, { timeoutMs: 20 });
    let exposed = 0;
    await rejectsPromptly(stream.getReader().read().then((chunk) => { exposed += chunk.value?.byteLength ?? 0; return chunk; }), (error) => error instanceof RuntimeClientError && error.kind === "deadline");
    assert.equal(exposed, 0);
  });
});

test("caller abort during artifact body read rejects before exposing bytes and releases listeners", async () => {
  const tracked = trackedAbortController();
  const bytes = new TextEncoder().encode("artifact");
  await withServer((_request, response) => {
    response.writeHead(200, { "content-type": "application/octet-stream", "content-length": String(bytes.byteLength) });
    response.flushHeaders();
    setTimeout(() => response.end(bytes), 250);
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    const stream = await client.artifact({ referenceId: REFERENCE_ID, artifactId: COMMAND_ID, bytes: bytes.byteLength, sha256: "c7c5c1d70c5dec4416ab6158afd0b223ef40c29b1dc1f97ed9428b94d4cadb1c", mediaType: "application/octet-stream" }, { signal: tracked.controller.signal, timeoutMs: 10_000 });
    let exposed = 0;
    const read = stream.getReader().read().then((chunk) => { exposed += chunk.value?.byteLength ?? 0; return chunk; });
    setTimeout(() => tracked.controller.abort(), 15);
    await rejectsPromptly(read, (error) => error instanceof RuntimeClientError && error.kind === "aborted");
    assert.equal(exposed, 0);
  });
  assert.deepEqual(tracked.counts(), { added: 1, removed: 1 });
});

test("caller abort and deadline reject while artifact hashing remains blocked", async () => {
  const bytes = new TextEncoder().encode("artifact");
  for (const kind of ["aborted", "deadline"] as const) {
    const tracked = trackedAbortController();
    let hashing!: () => void;
    const hashingStarted = new Promise<void>((resolve) => { hashing = resolve; });
    let settleDigest!: (value: ArrayBuffer) => void;
    let rejectDigest!: (error: Error) => void;
    const hashGate = new Promise<ArrayBuffer>((resolve, reject) => { settleDigest = resolve; rejectDigest = reject; });
    Object.defineProperty(crypto.subtle, "digest", { configurable: true, value: async () => { hashing(); return hashGate; } });
    let exposed = 0;
    let unhandled = 0;
    const onUnhandled = () => { unhandled += 1; };
    process.on("unhandledRejection", onUnhandled);
    try {
      const client = new BrowserRuntimeClient({
        baseUrl: "https://runtime.invalid",
        bearerToken: TOKEN,
        fetch: async () => new Response(bytes, { status: 200, headers: { "content-type": "application/octet-stream", "content-length": String(bytes.byteLength) } }),
      });
      const stream = await client.artifact(
        { referenceId: REFERENCE_ID, artifactId: COMMAND_ID, bytes: bytes.byteLength, sha256: "c7c5c1d70c5dec4416ab6158afd0b223ef40c29b1dc1f97ed9428b94d4cadb1c", mediaType: "application/octet-stream" },
        kind === "aborted" ? { signal: tracked.controller.signal, timeoutMs: 10_000 } : { timeoutMs: 20 },
      );
      const read = stream.getReader().read().then((chunk) => { exposed += chunk.value?.byteLength ?? 0; return chunk; });
      await hashingStarted;
      if (kind === "aborted") tracked.controller.abort();
      await rejectsPromptly(read, (error) => error instanceof RuntimeClientError && error.kind === kind);
      assert.equal(exposed, 0);
      if (kind === "aborted") rejectDigest(new Error(`late digest ${TOKEN}`));
      else settleDigest(new ArrayBuffer(32));
      await new Promise<void>((resolve) => setImmediate(resolve));
      assert.equal(unhandled, 0);
    } finally {
      settleDigest(new ArrayBuffer(32));
      process.removeListener("unhandledRejection", onUnhandled);
      Reflect.deleteProperty(crypto.subtle, "digest");
    }
    if (kind === "aborted") assert.deepEqual(tracked.counts(), { added: 1, removed: 1 });
  }
});

test("deadline and caller abort interrupt event retry backoff without leaked listeners", async () => {
  const transportFailure: typeof fetch = async () => { throw new Error("transport"); };
  const deadlineClient = new BrowserRuntimeClient({ baseUrl: "https://runtime.invalid", bearerToken: TOKEN, fetch: transportFailure });
  await rejectsPromptly(deadlineClient.events(0, { timeoutMs: 20, retryDelayMs: 10_000, maxTransportRetries: 1 })[Symbol.asyncIterator]().next(), (error) => error instanceof RuntimeClientError && error.kind === "deadline");

  const tracked = trackedAbortController();
  const callerClient = new BrowserRuntimeClient({ baseUrl: "https://runtime.invalid", bearerToken: TOKEN, fetch: transportFailure });
  const next = callerClient.events(0, { signal: tracked.controller.signal, timeoutMs: 10_000, retryDelayMs: 10_000, maxTransportRetries: 1 })[Symbol.asyncIterator]().next();
  setTimeout(() => tracked.controller.abort(), 15);
  await rejectsPromptly(next, (error) => error instanceof RuntimeClientError && error.kind === "aborted");
  assert.deepEqual(tracked.counts(), { added: 1, removed: 1 });
});

test("rejects out-of-context and oversized event batches without rewinding the iterator", async () => {
  const fixtures = [
    [{ events: [{ cursor: 1, kind: "old", payload: null }], latestAvailable: 10 }, { limit: 100 }],
    [{ events: [{ cursor: 11, kind: "one", payload: null }, { cursor: 12, kind: "two", payload: null }], latestAvailable: 12 }, { limit: 1 }],
  ] as const;
  for (const [payload, options] of fixtures) {
    let requests = 0;
    const client = new BrowserRuntimeClient({
      baseUrl: "https://runtime.invalid",
      bearerToken: TOKEN,
      fetch: async () => { requests += 1; return new Response(JSON.stringify(payload), { status: 200, headers: { "content-type": "application/json" } }); },
    });
    await assert.rejects(client.events(10, options)[Symbol.asyncIterator]().next(), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
    assert.equal(requests, 1);
  }
});

test("rejects invalid SDK resource and event options before network access", async () => {
  const invalidArtifactMaximums = [0, -1, 0.5, Number.NaN, Number.POSITIVE_INFINITY, 256 * 1024 * 1024 + 1];
  for (const maxArtifactBytes of invalidArtifactMaximums) {
    assert.throws(() => new BrowserRuntimeClient({ baseUrl: "https://runtime.invalid", bearerToken: TOKEN, maxArtifactBytes }), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  }

  let requests = 0;
  const client = new BrowserRuntimeClient({ baseUrl: "https://runtime.invalid", bearerToken: TOKEN, fetch: async () => { requests += 1; throw new Error("must not fetch"); } });
  const invalid: Array<{ cursor: number; options: EventOptions }> = [
    { cursor: -1, options: {} },
    { cursor: 0.5, options: {} },
    { cursor: Number.NaN, options: {} },
    { cursor: Number.POSITIVE_INFINITY, options: {} },
    { cursor: 0, options: { limit: 0 } },
    { cursor: 0, options: { limit: 257 } },
    { cursor: 0, options: { limit: 1.5 } },
    { cursor: 0, options: { limit: Number.NaN } },
    { cursor: 0, options: { maxTransportRetries: -1 } },
    { cursor: 0, options: { maxTransportRetries: 11 } },
    { cursor: 0, options: { maxTransportRetries: 0.5 } },
    { cursor: 0, options: { maxTransportRetries: Number.POSITIVE_INFINITY } },
    { cursor: 0, options: { retryDelayMs: -1 } },
    { cursor: 0, options: { retryDelayMs: 60_001 } },
    { cursor: 0, options: { retryDelayMs: 0.5 } },
    { cursor: 0, options: { retryDelayMs: Number.NaN } },
  ];
  for (const fixture of invalid) {
    await assert.rejects(client.events(fixture.cursor, fixture.options)[Symbol.asyncIterator]().next(), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  }
  assert.equal(requests, 0);
});

test("sanitizes artifact body and digest failures into typed protocol errors", async () => {
  const source = new ReadableStream<Uint8Array>({ pull(controller) { controller.error(new Error(`body source leaked ${TOKEN}`)); } });
  const client = new BrowserRuntimeClient({
    baseUrl: "https://runtime.invalid",
    bearerToken: TOKEN,
    fetch: async () => new Response(source, { status: 200, headers: { "content-type": "application/octet-stream", "content-length": "8" } }),
  });
  const stream = await client.artifact({ referenceId: REFERENCE_ID, artifactId: COMMAND_ID, bytes: 8, sha256: "00".repeat(32), mediaType: "application/octet-stream" });
  await assert.rejects(stream.getReader().read(), (error: unknown) => {
    assert.ok(error instanceof RuntimeClientError);
    assert.equal(error.kind, "protocol");
    const surfaces = [String(error), error.message, error.stack ?? "", inspect(error, { showHidden: true }), JSON.stringify(error), JSON.stringify(Object.fromEntries(Object.entries(error)))];
    for (const surface of surfaces) assert.doesNotMatch(surface, new RegExp(TOKEN));
    assert.equal("cause" in error, false);
    return true;
  });
});

test("interface errors carry the runtime's reason with the bearer redacted", async () => {
  await withServer((request, response) => {
    request.resume();
    writeJson(response, 422, { error: {
      code: "invalidRequest",
      layer: "interface",
      message: `command deadline must be live and no later than the request deadline (${TOKEN})`,
      correlationId: CORRELATION_ID,
      commandId: null,
      retryable: false,
      retryAfterMs: null,
      reconciliationRequired: false,
      requiredCapability: null,
    } });
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    await assert.rejects(client.createSession({ profile: "default", proxy: null }), (error: unknown) => {
      assert.ok(error instanceof RuntimeClientError);
      assert.match(error.message, /422 invalidRequest: command deadline must be live/);
      assert.doesNotMatch(error.message, new RegExp(TOKEN));
      return true;
    });
  });
});

test("preserves the structured InterfaceError metadata matrix for recover and artifact", async () => {
  const cases = [
    { status: 401, code: "authenticationFailed", retryable: false, retryAfterMs: null, reconciliationRequired: false },
    { status: 403, code: "missingCapability", retryable: false, retryAfterMs: null, reconciliationRequired: false },
    { status: 409, code: "idempotencyConflict", retryable: false, retryAfterMs: null, reconciliationRequired: true },
    { status: 429, code: "resourceExhausted", retryable: true, retryAfterMs: 250, reconciliationRequired: false },
  ] as const;
  for (const fixture of cases) await withServer((request, response) => {
    const recover = request.url?.startsWith("/v1/recovery") ?? false;
    writeJson(response, fixture.status, { error: {
      code: fixture.code,
      layer: "interface",
      message: `failure ${TOKEN}`,
      correlationId: CORRELATION_ID,
      commandId: fixture.status === 409 ? COMMAND_ID : null,
      retryable: fixture.retryable,
      retryAfterMs: fixture.retryAfterMs,
      reconciliationRequired: fixture.reconciliationRequired,
      requiredCapability: fixture.status === 403 ? (recover ? "recovery:write" : "artifact:read") : null,
    } });
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    const operations = [
      ["recovery:write", () => client.recover(WORKFLOW_ID)],
      ["artifact:read", () => client.artifact({ referenceId: REFERENCE_ID, artifactId: COMMAND_ID, bytes: 0, sha256: "00".repeat(32), mediaType: "application/octet-stream" })],
    ] as const;
    for (const [capability, operation] of operations) await assert.rejects(operation(), (caught: unknown) => {
      assert.ok(caught instanceof RuntimeClientError);
      assert.equal(caught.status, fixture.status);
      assert.equal(caught.code, fixture.code);
      assert.equal(caught.correlationId, CORRELATION_ID);
      assert.equal(caught.commandId, fixture.status === 409 ? COMMAND_ID : null);
      assert.equal(caught.retryable, fixture.retryable);
      assert.equal(caught.retryAfterMs, fixture.retryAfterMs);
      assert.equal(caught.reconciliationRequired, fixture.reconciliationRequired);
      assert.equal(caught.requiredCapability, fixture.status === 403 ? capability : null);
      assert.doesNotMatch(caught.message, new RegExp(TOKEN));
      return true;
    });
  });
});

test("enforces the complete InterfaceError HTTP status table and rejects error envelopes at 200", async () => {
  const cases: Array<[InterfaceErrorCode, number]> = [
    ["authenticationFailed", 401], ["tokenExpired", 401],
    ["missingCapability", 403], ["malformedScope", 403],
    ["artifactDenied", 404], ["notFound", 404],
    ["deadlineExceeded", 408], ["idempotencyConflict", 409],
    ["resourceExhausted", 429], ["internal", 500],
    ["invalidRequest", 422], ["unsupportedInterfaceVersion", 422],
    ["invalidIdempotencyKey", 422], ["unsupportedOperation", 422],
  ];
  const payload = (code: InterfaceErrorCode) => ({ error: { code, layer: "interface", message: "x", correlationId: CORRELATION_ID, commandId: null, retryable: false, retryAfterMs: null, reconciliationRequired: false, requiredCapability: null } });
  for (const [code, status] of cases) {
    const accepted = new BrowserRuntimeClient({ baseUrl: "https://runtime.invalid", bearerToken: TOKEN, fetch: async () => new Response(JSON.stringify(payload(code)), { status, headers: { "content-type": "application/json" } }) });
    await assert.rejects(accepted.runtimeInfo(), (error: unknown) => error instanceof RuntimeClientError && error.kind === "http" && error.code === code && error.status === status);
    const wrong = new BrowserRuntimeClient({ baseUrl: "https://runtime.invalid", bearerToken: TOKEN, fetch: async () => new Response(JSON.stringify(payload(code)), { status: 200, headers: { "content-type": "application/json" } }) });
    await assert.rejects(wrong.runtimeInfo(), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol" && error.code === undefined);
  }
  const extraEnvelope = new BrowserRuntimeClient({ baseUrl: "https://runtime.invalid", bearerToken: TOKEN, fetch: async () => new Response(JSON.stringify({ ...payload("internal"), unexpected: true }), { status: 500, headers: { "content-type": "application/json" } }) });
  await assert.rejects(extraEnvelope.runtimeInfo(), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
});

test("matches broker status precedence for reconciliation and invalidRequest body limits", async () => {
  const error = (code: InterfaceErrorCode, reconciliationRequired = false) => ({
    error: {
      code,
      layer: "interface",
      message: "x",
      correlationId: CORRELATION_ID,
      commandId: null,
      retryable: false,
      retryAfterMs: null,
      reconciliationRequired,
      requiredCapability: null,
    },
  });
  const cases: Array<{ code: InterfaceErrorCode; reconciliationRequired: boolean; accepted: number[]; rejected: number[] }> = [
    { code: "authenticationFailed", reconciliationRequired: true, accepted: [409], rejected: [401] },
    { code: "internal", reconciliationRequired: true, accepted: [409], rejected: [500] },
    { code: "invalidRequest", reconciliationRequired: true, accepted: [409], rejected: [413, 422] },
    { code: "invalidRequest", reconciliationRequired: false, accepted: [413, 422], rejected: [409, 500] },
  ];
  for (const fixture of cases) {
    for (const status of fixture.accepted) {
      const client = new BrowserRuntimeClient({
        baseUrl: "https://runtime.invalid",
        bearerToken: TOKEN,
        fetch: async () => new Response(JSON.stringify(error(fixture.code, fixture.reconciliationRequired)), { status, headers: { "content-type": "application/json" } }),
      });
      await assert.rejects(client.runtimeInfo(), (caught: unknown) => caught instanceof RuntimeClientError && caught.kind === "http" && caught.code === fixture.code && caught.status === status && caught.reconciliationRequired === fixture.reconciliationRequired);
    }
    for (const status of fixture.rejected) {
      const client = new BrowserRuntimeClient({
        baseUrl: "https://runtime.invalid",
        bearerToken: TOKEN,
        fetch: async () => new Response(JSON.stringify(error(fixture.code, fixture.reconciliationRequired)), { status, headers: { "content-type": "application/json" } }),
      });
      await assert.rejects(client.runtimeInfo(), (caught: unknown) => caught instanceof RuntimeClientError && caught.kind === "protocol" && caught.code === undefined);
    }
  }
});

test("accepts only the broker EventGap InterfaceError envelope at 409", async () => {
  const brokerError = {
    code: "invalidRequest",
    layer: "interface",
    message: "event history has a cursor gap",
    correlationId: CORRELATION_ID,
    commandId: null,
    retryable: false,
    retryAfterMs: null,
    reconciliationRequired: false,
    requiredCapability: null,
  } as const;
  const gap = { reason: "historyLost", earliestAvailable: 9 } as const;
  const accepted = new BrowserRuntimeClient({
    baseUrl: "https://runtime.invalid",
    bearerToken: TOKEN,
    fetch: async () => new Response(JSON.stringify({ error: brokerError, gap }), { status: 409, headers: { "content-type": "application/json" } }),
  });
  await assert.rejects(accepted.events(0)[Symbol.asyncIterator]().next(), (caught: unknown) => caught instanceof RuntimeClientError && caught.kind === "http" && caught.code === "invalidRequest" && caught.eventGap?.earliestAvailable === 9);

  const rejected = [
    { ...brokerError, code: "idempotencyConflict" },
    { ...brokerError, layer: "browser" },
    { ...brokerError, message: "gap" },
    { ...brokerError, commandId: COMMAND_ID },
    { ...brokerError, retryable: true, retryAfterMs: 1 },
    { ...brokerError, reconciliationRequired: true },
    { ...brokerError, requiredCapability: "event:read" },
  ];
  for (const eventGapError of rejected) {
    const client = new BrowserRuntimeClient({
      baseUrl: "https://runtime.invalid",
      bearerToken: TOKEN,
      fetch: async () => new Response(JSON.stringify({ error: eventGapError, gap }), { status: 409, headers: { "content-type": "application/json" } }),
    });
    await assert.rejects(client.events(0)[Symbol.asyncIterator]().next(), (caught: unknown) => caught instanceof RuntimeClientError && caught.kind === "protocol" && caught.code === undefined);
  }
});

test("redacts the bearer token from all RuntimeClientError metadata and serialization surfaces", async () => {
  const scenarios = [
    { token: CORRELATION_ID, status: 409, error: { code: "idempotencyConflict", message: `secret ${CORRELATION_ID}`, correlationId: CORRELATION_ID, commandId: CORRELATION_ID, requiredCapability: null } },
    { token: "read", status: 403, error: { code: "missingCapability", message: "read denied", correlationId: CORRELATION_ID, commandId: null, requiredCapability: "artifact:read" } },
    { token: "internal", status: 500, error: { code: "internal", message: "internal failure", correlationId: CORRELATION_ID, commandId: null, requiredCapability: null } },
    { token: "http", status: 500, error: { code: "internal", message: "http failure", correlationId: CORRELATION_ID, commandId: null, requiredCapability: null } },
  ] as const;
  for (const scenario of scenarios) {
    const body = { error: { ...scenario.error, layer: "interface", retryable: false, retryAfterMs: null, reconciliationRequired: scenario.status === 409 } };
    const client = new BrowserRuntimeClient({ baseUrl: "https://runtime.invalid", bearerToken: scenario.token, fetch: async () => new Response(JSON.stringify(body), { status: scenario.status, headers: { "content-type": "application/json" } }) });
    await assert.rejects(client.runtimeInfo(), (error: unknown) => {
      assert.ok(error instanceof RuntimeClientError);
      const surfaces = [String(error), error.message, error.stack ?? "", inspect(error, { showHidden: true }), JSON.stringify(error), JSON.stringify(Object.fromEntries(Object.entries(error)))];
      for (const surface of surfaces) assert.equal(surface.includes(scenario.token), false, surface);
      return true;
    });
  }
});

test("RuntimeClientError metadata exposes exact contract types", () => {
  const error = new RuntimeClientError({ kind: "protocol", message: "x" });
  const code: InterfaceErrorCode | undefined = error.code;
  const requiredCapability: Capability | null | undefined = error.requiredCapability;
  assert.equal(code, undefined);
  assert.equal(requiredCapability, undefined);
});

test("client rejects malformed nested fixtures from every JSON response family", async () => {
  const time = "2026-07-17T12:34:56Z";
  const malformedCheckpoint = {
    schemaVersion: 1,
    checkpointId: CHECKPOINT_ID,
    workflowId: WORKFLOW_ID,
    attemptId: ATTEMPT_ID,
    sessionId: SESSION_ID,
    pageId: COMMAND_ID,
    restartUrl: "https://example.test/",
    currentUrl: "https://example.test/",
    cursor: null,
    boundaryCommandId: null,
    recoveryClass: "replayable",
    invariants: [],
    replayableInputs: [],
    evidence: [],
    recoveryHistory: [{ recordedAt: "not-a-time", decision: { status: "resumed", checkpointId: CHECKPOINT_ID, attemptId: ATTEMPT_ID, evidence: [] } }],
    recoveryReceipts: [],
    createdAt: time,
  };
  const validError = { code: "invalidRequest", layer: "interface", message: "event history has a cursor gap", correlationId: CORRELATION_ID, commandId: null, retryable: false, retryAfterMs: null, reconciliationRequired: false, requiredCapability: null };
  const cases: Array<[string, number, unknown, (client: BrowserRuntimeClient) => Promise<unknown>]> = [
    ["RuntimeInfo", 200, { version: "1", capabilities: [], active_sessions: 0.5, queued_jobs: 0, uptime_ms: 0 }, (client) => client.runtimeInfo()],
    ["SessionState", 200, { id: SESSION_ID, profile: "default", proxy: null, page_ids: ["bad"], created_at: time, last_used_at: time, execution_policy: { javascriptEvaluation: false, visionAssist: false, fingerprint: false, humanize: false, passwordManager: false } }, (client) => client.createSession({ profile: "default", proxy: null })],
    ["PageState", 200, { id: COMMAND_ID, session_id: SESSION_ID, url: null, mode: "document", ready_state: "complete", pending_requests: 0 }, (client) => client.openPage({ session_id: SESSION_ID })],
    ["CommandOutcome", 200, { status: "completed", commandId: COMMAND_ID, evidence: [{ kind: "screenshot", artifactId: "a", mediaType: "image/png", width: 1, height: 1, bytes: 1, sha256: "BAD" }] }, (client) => client.submit(envelope())],
    ["WorkflowCheckpoint", 200, malformedCheckpoint, (client) => client.checkpoint({ checkpoint: malformedCheckpoint as never })],
    ["RecoveryDecision", 200, { status: "restarted", checkpointId: CHECKPOINT_ID, lineage: { workflowId: WORKFLOW_ID, abandonedAttemptId: "bad", attemptId: ATTEMPT_ID, reason: "x" } }, (client) => client.recover(WORKFLOW_ID)],
    ["EventBatch", 200, { events: [{ cursor: Number.MAX_SAFE_INTEGER + 1, kind: "x", payload: null }], latestAvailable: 0 }, async (client) => client.events(0)[Symbol.asyncIterator]().next()],
    ["EventGap", 409, { error: validError, gap: { reason: "historyLost", earliestAvailable: -1 } }, async (client) => client.events(0)[Symbol.asyncIterator]().next()],
  ];
  for (const [family, status, payload, operation] of cases) {
    const client = new BrowserRuntimeClient({
      baseUrl: "https://runtime.invalid",
      bearerToken: TOKEN,
      fetch: async () => new Response(JSON.stringify(payload), { status, headers: { "content-type": "application/json" } }),
    });
    await assert.rejects(operation(client), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol", family);
  }
});

test("resolveJob validates evidence and binds receipts to the requested job", async () => {
  const input = { decision: "effectAbsent", evidenceSha256: "a".repeat(64) } as const;
  let call = 0;
  await withServer(async (request, response) => {
    assert.equal(request.method, "POST");
    assert.equal(request.url, `/v1/jobs/${JOB_ID}/resolution`);
    call += 1;
    writeJson(response, 200, { ...input, jobId: call === 1 ? JOB_ID : `job_${CORRELATION_ID}`, actor: CORRELATION_ID, resolvedAt: new Date().toISOString(), provenance: "operatorAttested" });
  }, async (baseUrl) => {
    const client = new BrowserRuntimeClient({ baseUrl, bearerToken: TOKEN });
    await assert.rejects(client.resolveJob(JOB_ID, { ...input, evidenceSha256: "bad" }));
    assert.equal(call, 0);
    assert.equal((await client.resolveJob(JOB_ID, input)).provenance, "operatorAttested");
    await assert.rejects(client.resolveJob(JOB_ID, input), (error: unknown) => error instanceof RuntimeClientError && error.kind === "protocol");
  });
});
