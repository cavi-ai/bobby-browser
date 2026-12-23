---
documentedVersion: {{PRODUCT_VERSION}}
---

# TypeScript SDK

`@cavi-ai/bobby-browser` is a typed client for the [HTTP API](http-api.md). It requires Node 24 or later.

```bash
npm install @cavi-ai/bobby-browser
```

Upgrade the runtime and SDK together. The client validates response shapes
against its release's contract, including evidence fields such as
`inspection.truncated`. Updating the runtime alone can cause a `protocol`
error in an older client.

## Connect

```ts
import { BrowserRuntimeClient } from "@cavi-ai/bobby-browser";

const client = new BrowserRuntimeClient({
  baseUrl: "http://127.0.0.1:7777",
  bearerToken: process.env.AUTOMATION_RUNTIME_TOKEN!,
});
const info = await client.runtimeInfo();
```

`baseUrl` is the runtime URL, including any path prefix. A trailing `/v1` and trailing slashes are optional. Get the token with `bobby token`.

The client sends the authorization, interface version, correlation ID and deadline headers on every request. Per-call options:

| Option | Effect |
|---|---|
| `idempotencyKey` | Replay-safe retries for mutating calls |
| `correlationId` | Override the generated UUID |
| `deadline`, `timeoutMs` | Request deadline (default 30 seconds) |

Responses are limited to 64 MiB before parsing. Raise it up to 256 MiB with the `maxJsonResponseBytes` constructor option. Artifact reads have their own `maxArtifactBytes` limit (64 MiB default, up to 256 MiB).

## Methods

| Method | Route |
|---|---|
| `runtimeInfo()`, `runtimeInfoForEngine(engine)` | `GET /v1/runtime`, optionally scoped to an engine, with `lostSessions` requested |
| `createSession(input, options?)` | `POST /v1/sessions` |
| `listSessions()` | `GET /v1/sessions` |
| `sessionCapabilities(sessionId)` | `GET /v1/sessions/{session}/capabilities` |
| `deleteSession(sessionId)` | `DELETE /v1/sessions/{id}` |
| `openPage(input, options?)` | `POST /v1/pages` |
| `formSnapshot(sessionId, pageId, {maxControls}?)` | `GET /v1/sessions/{session}/pages/{page}/forms` |
| `submit(envelope, options?)` | `POST /v1/commands` |
| `workflowRun(input, options?)` | `POST /v1/workflows/run` |
| `contextAsk`, `contextNeighbors`, `contextSite` | `GET /v1/context/*` |
| `checkpoint(input, options?)` | `POST /v1/checkpoints` |
| `recoveryStatus(workflowId)` | `GET /v1/recovery/{id}` |
| `recover(workflowId)` | `POST /v1/recovery/{id}` |
| `events(cursor, options?)` | `GET /v1/events`. Async iterable over events; throws `RuntimeClientError` with `eventGap` on an HTTP 409 cursor gap |
| `artifact(reference)` | `GET /v1/artifacts/{id}`. Verified byte stream |
| `submitJob`, `jobStatus`, `cancelJob` | `/v1/jobs` |
| `resolveJob(jobId, input)` | `POST /v1/jobs/{job}/resolution` |
| `issuePrincipal(input, options?)` | `POST /v1/principals`. Returns the scoped principal with its one-time `bearer` |
| `revokePrincipal(principalId)` | `DELETE /v1/principals/{id}` |

`issuePrincipal` and `revokePrincipal` need `authority:admin`; see [Multi-principal runtime](../concepts/multi-principal.md).

`resolveJob` records an operator attestation for a job whose outcome is uncertain. `input` is `{decision: "effectObserved" | "effectAbsent", evidenceSha256}`. The caller needs `job:read`, `job:cancel` and `authority:admin`. See [Events and recovery](../guides/events-recovery.md).

## Intents

Intent helpers build the command for `submit`:

| Helper | Intent |
|---|---|
| `locateEnvelope` | Find a control |
| `fillEnvelope` | Fill one control |
| `submitAndVerifyEnvelope` | Submit and verify |
| `followEnvelope` | Activate and verify |
| `waitForStateEnvelope` | Wait for a state |
| `dismissObstructionEnvelope` | Dismiss an overlay |
| `extractEnvelope` | Read named fields |
| `detectChallengeEnvelope`, `solveChallengeEnvelope` | Challenge detection and solving |

For several fields at once, combine `completeFormRuntimeCommand` with `intentEnvelope`. `controlActionRuntimeCommand(target, action)` builds a native control action from a `formSnapshot` target. Use `intentHintsFromAccessibilityTarget(node.target)` to carry a snapshot's role, name and ordinal into an intent. See [Intent commands](../guides/intents.md).

## Errors

Failures throw `RuntimeClientError` with `kind` set to `http`, `transport`, `deadline`, `aborted` or `protocol`. HTTP errors expose `interfaceError` with the wire `code`.

## Next

- [Page summaries with the Cavi API client](https://github.com/cavi-ai/bobby-browser/tree/main/examples/cavi-api-client)
- [First session from code](../introduction/first-session.md)
- [HTTP API](http-api.md)
- [Python SDK](python-sdk.md)
