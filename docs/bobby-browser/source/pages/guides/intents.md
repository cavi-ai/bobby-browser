---
documentedVersion: {{PRODUCT_VERSION}}
---

# Intent commands

An intent is a goal-level step such as "fill the email field" or "submit the form and confirm the order page loaded". You describe the control by purpose and accessible hints. bobby finds it, acts, and verifies the result before returning evidence. Use intents instead of raw clicks when you want a step that fails loudly if it did not work.

Intents need the `intent:execute` capability.

## Run an intent

Over MCP, call the matching tool:

```json
{"name": "intent_fill", "arguments": {
  "workflowHandle": "wf_0123456789abcdef0123456789abcdef",
  "purpose": "enter the applicant email",
  "hints": {"role": "textbox", "accessibleName": "Email address"},
  "value": {"kind": "setText", "value": "ada@example.com"}
}}
```

Over HTTP, wrap the intent in a command envelope and send it to `POST /v1/commands`:

```json
{"kind": "intent", "input": {"kind": "fill", "input": {"purpose": "enter the applicant email", "hints": {"role": "textbox", "accessibleName": "Email address"}, "value": {"kind": "setText", "value": "ada@example.com"}}}}
```

The TypeScript SDK builds envelopes with `locateEnvelope`, `fillEnvelope`, `submitAndVerifyEnvelope`, `waitForStateEnvelope`, `followEnvelope`, `dismissObstructionEnvelope`, `extractEnvelope`, `detectChallengeEnvelope` and `solveChallengeEnvelope`. For forms, use `completeFormRuntimeCommand` with `intentEnvelope`. The Rust client has the same builders in snake case.

```ts
import { fillEnvelope } from "@cavi-ai/bobby-browser";

await client.submit(
  fillEnvelope(meta, "enter the applicant email",
    { kind: "setText", value: "ada@example.com" },
    { role: "textbox", nearText: { kind: "exact", value: "Email address" } }),
  { idempotencyKey: crypto.randomUUID() },
);
```

`meta` holds `commandId`, `workflowId`, `attemptId`, `sessionId`, `pageId` and `deadline`.

## The intents

| Intent | MCP tool | Class | Does |
|---|---|---|---|
| `locate` | `intent_locate` | Replayable | Finds a control and returns its fingerprint |
| `fill` | `intent_fill` | Reconciliable | Sets one control and verifies the value |
| `completeForm` | `intent_complete_form` | Reconciliable | Fills an ordered list of fields. Never submits |
| `submitAndVerify` | `intent_submit_and_verify` | Boundary | Submits once and verifies `expectedState`, or the page change without one |
| `follow` | `intent_follow` | Reconciliable, Boundary with `boundary: true` | Activates a control and verifies the result |
| `waitForState` | `intent_wait_for_state` | Replayable | Waits for a page condition |
| `dismissObstruction` | `intent_dismiss_obstruction` | Reconciliable | Closes a popup, overlay or cookie banner |
| `enterCode` | `intent_enter_code` | Boundary with `submit` (default), else Reconciliable | Enters a one-time code on a code step and submits it |
| `extract` | `intent_extract` | Replayable | Reads named fields without changing the page |
| `detectChallenge` | `intent_detect_challenge` | Replayable | Classifies a captcha or verification challenge |
| `solveChallenge` | `intent_solve_challenge` | Reconciliable | Runs the vision solve loop on a challenge |

The class tells you how to retry. A Replayable intent is safe to repeat. A Reconciliable intent may need a page check before repeating. A Boundary intent changes the world and takes a checkpoint first; after a failure with `needsReconciliation`, inspect the page instead of retrying. See [Events and recovery](events-recovery.md).

## Verification and recovery

For `intent_follow`, use an observed target or a known confirmation in
`expectedState`. When the next page's text is unknown, use a bounded
`networkQuiet` wait, such as
`{"condition":{"kind":"networkQuiet","idleMs":200,"maxInFlight":0},"timeoutMs":10000}`,
then inspect the returned `postState`. Network settlement proves only that
the wait condition held; verify the requested business outcome from the
page before reporting success. Do not invent confirmation text.

If verification times out after activation, the result remains failed with
`verificationFailed` and may include fresh `postState` for recovery. Inspect
that state or use `intent_wait_for_state`; do not repeat the activation just
to retry its wait.

## Hints

`hints` narrow which control matches:

| Field | Meaning |
|---|---|
| `role` | Accessible role |
| `accessibleName` | Accessible name. May be a `controlId` from `form_snapshot`, including an unnamed control's |
| `attributes` | Attribute values the control carries, as a `form_snapshot` target gives them |
| `nearText` | `{kind: "exact" \| "contains" \| "regex", value}` matched against the control's own text, in place of `accessibleName` |
| `ordinal` | Zero-based index among peers with the same role and name; with a `role` and no name hint, among controls with that role |
| `framePath`, `shadowPath` | Paths into frames and shadow roots |
| `allowBestMatch` | Accept a best-effort match |

For `intent_follow`, leave `allowBestMatch` off when the requested role matters
or the page may still render a matching control. With vision assistance enabled
and authorized, setting it to `true` lets the runtime ask for help sooner if
a link has become a button or a button has become a link. The `purpose` and
`accessibleName` must match, and three consecutive scans must find the same
unique, visible, enabled control at the top level. The requested role takes
priority during those scans. By default, missing names, scoped targets,
`nearText`, ordinal or attribute hints and boundary actions keep the normal
wait.

When `intent_locate` or a fill finds no control, its evidence lists up to ten candidates, before any vision step, ranked by how many purpose words match each control's role, name or label. Fill suggestions are filtered for the requested action. A row those words single out reads `purposeOverlap` and carries a score. To retry a visible candidate, copy its `role` and any `ordinal` into hints, use its `name` as `accessibleName`, and keep any original `framePath` or `shadowPath`.

Copy a snapshot node's `target` into hints so `ordinal` is kept. In TypeScript, use `intentHintsFromAccessibilityTarget(node.target)`. With `role` and exact `nearText`, `nearText` is the accessible name and `purpose` stays a free-text task description. A `purpose` is required and bounded. With no hints, `submitAndVerify` targets the button named by `purpose`. With no hints and no control matching `purpose`, `dismissObstruction` fails `obstructionSuspected` naming the open dialog; with `visionAssist` on, vision closes it and the dialog must close for the intent to complete. On Chromium, a `dismissObstruction` with no hints first closes a frame from another origin that holds focus or covers the page's controls, such as an inline menu, with Escape and no vision; it completes `frameOverlayClosed`, or fails `obstructionSuspected` when the frame stays.

## Fill values

`fill` and each `completeForm` field take a `value` with a `kind`:

| Kind | Shape | Notes |
|---|---|---|
| `setText` | `{value, clearFirst?}` | `clearFirst` defaults to true |
| `selectOne` | `{value}` | Matches option value first, then visible label. A text box takes the suggestion that reads the value |
| `selectMany` | `{values}` | Multi-select, or a menu button's checkbox items |
| `setChecked` | `{checked}` | Checkbox or radio. A radio cannot be unchecked |
| `setFiles` | `{paths}` | Needs `file:upload` |
| `clear` | none | Empties the field |

A fill succeeds only with postcondition evidence. It also reads the browser's constraint validity. A committed value that violates `required`, `pattern`, a range or a type fails with `verificationFailed`. The evidence has `formControlValid` and `formControlValidationMessage`; fix that field and retry.

## Fill a whole form

`completeForm` resolves each field just before filling it, so a conditional field can follow the field that reveals it.

```json
{"name": "intent_complete_form", "arguments": {
  "workflowHandle": "wf_0123456789abcdef0123456789abcdef",
  "purpose": "applicant contact form",
  "fields": [
    {"name": "email", "purpose": "enter the applicant email",
     "hints": {"role": "textbox", "accessibleName": "Email address"},
     "value": {"kind": "setText", "value": "ada@example.com"}},
    {"name": "terms", "purpose": "accept terms",
     "hints": {"role": "checkbox", "accessibleName": "I agree"},
     "value": {"kind": "setChecked", "checked": true}}
  ]
}}
```

- `fields` has 1 to 128 entries. Each `name` is unique and labels the evidence. If `name` is a `controlId` from `form_snapshot` and a field has no hints, or a field's only hint is `accessibleName` holding a `controlId`, bobby uses that control.
- Execution stops at the first failed field. The evidence keeps the fields already filled, so retry only the rest.
- The command deadline grows by 150 ms for each character `setText` types, up to five minutes. A fill or reveal near the deadline stops the form with `deadlineExceeded` and names the current field. The response keeps evidence from earlier fills and completed reveal clicks. If the deadline interrupted a reveal click or visibility wait, inspect the page before activating the reveal control again.
- Success evidence is compact by default and lists `revealedControls` with usable targets. Pass `evidenceDetail: "full"` to debug.
- `screenshot: true` adds `screenshot` evidence on success: the viewport, at most 1280 px on its longest side. `intent_submit_and_verify` takes it too. Unset follows [`success_screenshots`](configuration.md#mcp). The evidence names the `sessionId`, `workflowId`, `pageId`, `url` and `capturedAt` of the shot.
- The MCP tool accepts top-level `hints` only when `fields` has exactly one entry without its own hints. Otherwise it fails with `hintsPerField`.

## Submit and verify

```json
{"name": "intent_submit_and_verify", "arguments": {
  "workflowHandle": "wf_0123456789abcdef0123456789abcdef",
  "purpose": "Place order",
  "expectedState": {"condition": {"kind": "url", "matcher": {"kind": "contains", "value": "/confirmed"}}, "timeoutMs": 30000}
}}
```

`expectedState` is optional. Without it, bobby verifies the submit from the page for up to 10 seconds:

- The URL changes (the fragment aside), the submit control leaves the page, or the form shows other fields: the submit completes with `wait` evidence for what changed.
- The page stays and marks fields invalid: the submit fails `verificationFailed` naming the fields, with `submitSettlement` `validationRejected` and `formValidation` evidence.
- Nothing changes: the submit fails `verificationFailed`. A page that confirms in place needs an `expectedState`.

Use a `text` or `url` condition when you know the success state, or `networkQuiet` to wait for the page to settle. With `networkQuiet` the result has `submitSettlement`:

- `settled`: the page went quiet with no invalid controls.
- `validationRejected`: fix the fields listed in `formValidation` (control, kind, name, target, validity, never values) and do not resubmit blindly.

A second submit in the same workflow fails with `boundaryAlreadyExecuted` unless you pass `reSubmit: true`. A submit rejected with `validationRejected` does not count, so the corrected submit needs no `reSubmit`.

## Email links and confirmations elsewhere

A submit can return `verificationLinkRequired` when the resulting page says it sent a verification link by email or tells the user to find that link in the inbox. A matching `expectedState` takes precedence. The error is non-retryable and quotes the relevant page text. Open the link with your own mail tool. Do not resubmit.

With vision assist on, a submit that misses `expectedState` while its `outcomeReading` reads `confirmed` returns the non-retryable `confirmedOutsideExpectedState`. The result includes the reading and a `screenshot` if capture succeeds. Do not resubmit. Widen `expectedState` or record the confirmation.

## One-time codes

When a submit lands on a page that asks for a one-time code instead of reaching `expectedState`, the result is `verificationCodeRequired` (not retryable) instead of `verificationFailed`. A code step is a field with `autocomplete="one-time-code"`, a run of 4 to 8 adjacent one-character inputs, or a field whose label or placeholder names a verification, one-time or passcode code, with page text that says a code was sent. The `codeEntry` evidence lists the field targets (`role`, `accessibleName`, `ordinal`), the code length when the page states it, and `destinationHint`, the page's own line about where the code went (page-derived text).

Read the code from your own mail or SMS tool (bobby never reads either), then call `intent_enter_code` with `code`. Spaces and dashes are removed. It fills the field, or one character per box, reads the values back, then presses the step's submit control (or Enter) unless `submit` is `false`, and verifies `expectedState` or that the page left the code step. `hints` names the field when the page shows several. A wrong or expired code fails `verificationFailed`; the code is never echoed in evidence, errors or the journal.

## Wait conditions

`waitForState` and the `wait_for` tool share one condition shape. See the table in [MCP tools](../surfaces/mcp-tools.md#reading-a-page). `state` is one of `attached`, `detached`, `visible`, `hidden`, `enabled`, `disabled`. `hidden` holds once the element is invisible or gone; `detached` only once it is gone. `ready` is one of `commit`, `domContentLoaded`, `interactive`, `networkIdle`.

## Follow

`intent_follow` replaces a click followed by a wait. Send either `expectedState`
or its alias `expectedDestination`. Set `boundary: true` when the activation
changes state, such as signing out. Evidence is compact by default.

Leave `targetWaitMs` out when controls may still appear. The runtime normally
polls for a missing control for up to five seconds. On a settled page, use
`targetWaitMs: 0` to check once or choose an integer up to 5000 to limit
polling. Boundary actions reject this option.

```json
{"name": "intent_follow", "arguments": {
  "workflowHandle": "wf_0123456789abcdef0123456789abcdef",
  "purpose": "Details",
  "hints": {"role": "link", "accessibleName": "Details"},
  "targetWaitMs": 0,
  "expectedState": {
    "condition": {"kind": "url", "matcher": {"kind": "contains", "value": "/details"}},
    "timeoutMs": 10000
  }
}}
```

Here the link gets one scan. If activated, its destination still has up to
ten seconds to appear. A short wait can miss a late control and bring
forward an authorized selector call. It does not enable vision assistance
or establish that a control is absent for training.

## Extract

```json
{"name": "intent_extract", "arguments": {
  "workflowHandle": "wf_0123456789abcdef0123456789abcdef",
  "purpose": "read the product details",
  "fields": [
    {"name": "title", "purpose": "product title", "value": {"kind": "text"}},
    {"name": "link", "purpose": "product link", "value": {"kind": "href"}}
  ]
}}
```

Value kinds are `text`, `attribute` (with an attribute name) and `href`. A field that does not resolve is reported on that field, not as a call failure. Fields target actionable elements. To read plain page text, use `inspect` or `extract_structured`.

## Vision assist

When deterministic matching is stuck, an intent can ask a vision provider to pick a control from a screenshot. This is off unless all three hold:

1. The caller holds `vision:assist`.
2. The session was created with `executionPolicy.visionAssist = true`.
3. A vision backend is configured. See [Configuration](configuration.md#vision).

The provider chooses among up to five near-miss candidates, and bobby accepts a proposal only above a 0.75 confidence floor and after verifying it. On Chromium, a proposed click point that lands just outside a control moves onto that control, and a point between two controls fails with `VisionAssistFailed`. An HTTP vision node receives screenshots at most 1280 pixels on their longest side; click and region coordinates in its answer are scaled back to the captured screenshot. With `[vision].prefill = true` (the default), `intent_complete_form` resolves unresolved fields from one screenshot before it starts. Evidence marks the path as `deterministic`, `visionPrefill`, `visionFallback` or `context`, a label remembered from an earlier visit (see [Context graph](../concepts/context-graph.md#vision-labels)).

With vision assist on, `intent_submit_and_verify` and `intent_follow` read the page once after the activation. Their `outcomeReading` evidence holds `outcome` (`confirmed`, `rejected` or `noMessage`), `confidence` and, when the page shows one, `message`. A failed intent also names the message in its error and carries a `screenshot` of the page. A reading below the confidence floor is left out, and a reading never changes whether the intent passed. The message is page text and is marked `pageDerived`.

`intent_detect_challenge` classifies a captcha and never acts: its `challengeDetection` evidence holds the type, confidence and whether it blocks, or `null` for a clean page. `intent_solve_challenge` runs the solve loop until the challenge clears or `timeoutMs` passes. bobby does not scan pages for challenges on its own.
