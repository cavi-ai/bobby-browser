# @cavi-ai/bobby-browser

Typed client for the [Bobby Browser](https://cavi-ai.xyz/products/bobby-browser/)
runtime: a browser automation runtime with authenticated, capability-scoped
control surfaces. Every call carries a bearer token, a deadline, and a
correlation id, and authentication fails closed.

```bash
npm install @cavi-ai/bobby-browser
```

Requires Node 24+ and a running runtime (`bobby serve`).
Upgrade the runtime and SDK together so the SDK can validate the runtime's response shapes.

## Quick start

```ts
import { BrowserRuntimeClient } from "@cavi-ai/bobby-browser";
import { randomUUID } from "node:crypto";

const client = new BrowserRuntimeClient({
  baseUrl: "http://127.0.0.1:7777",
  bearerToken: process.env.AUTOMATION_RUNTIME_TOKEN!,
});

const session = await client.createSession(
  { profile: "default", proxy: null },
  { idempotencyKey: randomUUID() },
);
const page = await client.openPage(
  { session_id: session.id },
  { idempotencyKey: randomUUID() },
);

const outcome = await client.submit(
  {
    schemaVersion: 2,
    commandId: randomUUID(),
    workflowId: randomUUID(),
    attemptId: randomUUID(),
    sessionId: session.id,
    pageId: page.id,
    deadline: new Date(Date.now() + 60_000).toISOString(),
    command: {
      kind: "primitive",
      input: {
        kind: "navigate",
        input: { url: "https://example.com", waitUntil: "domContentLoaded", timeoutMs: 30_000 },
      },
    },
  },
  { idempotencyKey: randomUUID() },
);

console.log(outcome.status);
await client.deleteSession(session.id);
```

## Intents

Intent helpers describe a goal instead of a selector. The runtime resolves the
target, acts, and returns verification evidence; an action without evidence
fails closed.

```ts
import { fillEnvelope } from "@cavi-ai/bobby-browser";

const meta = {
  commandId: randomUUID(),
  workflowId: randomUUID(),
  attemptId: randomUUID(),
  sessionId: session.id,
  pageId: page.id,
  deadline: new Date(Date.now() + 60_000).toISOString(),
};

await client.submit(
  fillEnvelope(
    meta,
    "enter the applicant email",
    { kind: "setText", value: "a@example.com", clearFirst: true },
    { role: "textbox", nearText: { kind: "exact", value: "Email address" } },
  ),
  { idempotencyKey: randomUUID() },
);
```

Envelope helpers: `locateEnvelope`, `fillEnvelope`, `submitAndVerifyEnvelope`,
`waitForStateEnvelope`, `followEnvelope`, `dismissObstructionEnvelope`,
`extractEnvelope`, and `intentEnvelope` for multi-field forms built with
`completeFormRuntimeCommand`.

`intentHintsFromAccessibilityTarget` turns a target from an accessibility
snapshot into hints, carrying the ordinal that disambiguates repeated
role/name pairs.

## Client surface

| Method | Purpose |
|---|---|
| `runtimeInfo` | Runtime-wide capabilities, health, and counters |
| `runtimeInfoForEngine` | Capabilities scoped to one engine, with runtime-wide health and counters |
| `createSession` / `listSessions` / `deleteSession` | Session lifecycle |
| `sessionCapabilities` | Which features an owned session can use now, and why not |
| `openPage` | Open a page in an owned session |
| `formSnapshot` | Read a page's form controls without mutating it |
| `submit` | Submit a `CommandEnvelope`, primitive or intent |
| `workflowRun` | Run a named workflow, or resume a stopped file workflow |
| `contextAsk` / `contextNeighbors` / `contextSite` | Read site memory |
| `checkpoint` / `recoveryStatus` / `recover` | Workflow checkpoint and recovery |
| `events` | Async-iterate retained events from a cursor |
| `submitJob` / `jobStatus` / `cancelJob` / `resolveJob` | Scheduler jobs |
| `issuePrincipal` / `revokePrincipal` | Issue and revoke scoped principals |
| `artifact` | Stream a digest-verified artifact |

For operations that support replay, reuse the same `idempotencyKey` when
retrying. `issuePrincipal` ignores the key, so retrying issuance can create
another live credential.

## Errors and redaction

Failures throw typed errors carrying the interface error code, whether the call
is retryable, and any capability the principal was missing. The bearer token is
stripped from error text, and the client redacts itself when inspected.

## Capabilities

The runtime advertises only what the bearer holds. Intents need
`intent:execute`. Uploads, downloads, and JavaScript evaluation each need their
own capability, and JavaScript evaluation is additionally gated by session
execution policy.

## Links

- [Documentation](https://cavi-ai.xyz/docs/bobby-browser)
- [TypeScript SDK reference](https://cavi-ai.xyz/docs/bobby-browser/surfaces/typescript-sdk/)
- [Intent commands](https://cavi-ai.xyz/docs/bobby-browser/guides/intents/)
- [Downloads](https://cavi-ai.xyz/runtimes/bobby-browser/)
- [Version and support](https://cavi-ai.xyz/docs/bobby-browser/release/version-and-support/)
- [Security policy](https://cavi-ai.xyz/security/)

MIT licensed.
