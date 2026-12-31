---
documentedVersion: {{PRODUCT_VERSION}}
---

# MCP tools

The tool catalog for agents. [MCP stdio](mcp-stdio.md) and [MCP over HTTP](mcp-http.md) serve the same tools after `initialize` (protocol `2025-11-25`).

A tool appears in `tools/list` only when the caller holds its capability. Argument names are camelCase.

## Response size

A tool result's text is a lean copy of `structuredContent`. A completed result
leaves out command ids, page generations, nulls, empty lists, default flags and
target fingerprints; page and caller data such as `value`, `extracted` and
`outputs` stays exact. A result that did not complete keeps its whole JSON for
repair. A tool that takes `evidenceDetail: "full"` returns the whole JSON in its
text.

In accessibility snapshots, the text replaces a target that repeats the node's
role and accessible name with `name`. Use `{role, accessibleName}` or
`snapshotRef` to target it. The text omits repeated labels and flattens wrappers
that carry no other information. In nested snapshots such as `postState`, link
URLs longer than 120 characters end in `…`. Use `a11y_snapshot` or read
`structuredContent` for the full URL.

Clients that consume `structuredContent` can drop the text. Check
`initialize.result.capabilities.experimental` for `cavi-ai.xyz/structuredOnly`,
then send `"_meta":{"cavi-ai.xyz/structuredOnly":true}` alongside `name` and
`arguments` in `tools/call` params. For a one-line summary instead, use
`cavi-ai.xyz/compactToolText`. Always inspect status and repair evidence before
the next action.

## The working loop

```json
{"name": "workflow_start", "arguments": {"profile": "default", "url": "https://example.com"}}
```

`workflow_start` creates a session and a page, optionally navigates, and returns a `workflowHandle` plus `sessionId`, `pageId` and `workflowId`. Pass the handle to later calls instead of the IDs.

```json
{"name": "workflow_observe", "arguments": {"workflowHandle": "wf_0123456789abcdef0123456789abcdef", "goal": "Find the sign-in button", "includeForms": true}}
```

Reuse relevant available `postState` first. Use `context_ask` only for a memory-only lookup. `workflow_observe` returns retained context when it can answer `goal`, otherwise a live accessibility tree. Pass `target: {"role": "main"}` to skip site navigation. `includeForms: true` adds a form snapshot and needs `page:read`. The default `evidenceDetail` is `compact`; use `full` to debug.

Act with `click`, `type_text`, `navigate`, or an `intent_*` tool, passing the same handle. Close the session with `session_close`.

If `workflow_start` fails, it reports `pageOpenFailed`, `navigationFailed`, `workflowGenerationChanged` or `workflowSupervisorLost`, with cleanup fields (`pageClosed`, `sessionDeleted`, `cleanupErrorCode`). If the response may have been lost, call `session_list` before retrying.

### Workflow handles

- A handle replaces `sessionId` and `pageId` on page-scoped tools. Do not send both: that is `workflowBindingConflict`.
- With exactly one live handle on the connection, a page-scoped call that names no scope uses it, and the evidence records `workflowHandleDefaulted`.
- `page_activate` with a handle and a `pageId` activates that page and rebinds the handle to it.
- After `click_and_wait_for_popup`, the handle follows an open popup. If it closes during the command, the outcome carries `popupClosed` evidence and the handle stays on the opener. If it closes later, a read-only call retries once on the opener and reports `popupClosed`; a mutating call fails with that evidence instead of repeating the effect.
- A handle is a convenience, not authority. Capability and ownership checks still apply. `initialize` invalidates all earlier handles. A malformed, unknown or expired handle is `unknownWorkflowHandle`; recover with explicit IDs.
- Streamable HTTP shares one server per principal, so a new `initialize` resets every handle of that principal. Use separate principals to isolate clients.

## Tools

| Tool | Capabilities | Purpose |
|---|---|---|
| `a11y_snapshot` | `page:read` | Accessibility tree with a `target` and `snapshotRef` per actionable node |
| `checkpoint_save` | `recovery:write` | Persist a verified workflow checkpoint |
| `click` | `browser:mutate` | Click a selector, target, or `snapshotRef` |
| `click_and_wait_for_download` | `browser:mutate`, `file:download` | Click and wait for the download; returns digest-verified artifact evidence |
| `click_and_wait_for_popup` | `browser:mutate` | Click and register the `window.open` popup in `page_list` |
| `command_execute` | `browser:mutate` | Submit one command envelope for anything the other tools do not cover |
| `context_ask` | `page:read`, `context:read` | Locate a described control from retained context |
| `context_neighbors` | `context:read` | Remembered form structure around a described control |
| `control_action` | `browser:mutate` | Native action on a form control target |
| `cookie_delete` | `browser:mutate` | Delete cookies by URL and name |
| `cookie_get` | `browser:mutate` | Read cookies visible to a page |
| `cookie_set` | `browser:mutate` | Store cookies |
| `dialog` | `browser:mutate` | Accept or dismiss the next JavaScript dialog |
| `download_url` | `browser:mutate`, `file:download` | Download a URL with digest evidence |
| `emulate` | `browser:mutate` | Viewport, mobile and geolocation overrides |
| `evaluate_javascript` | `browser:mutate`, `javascript:evaluate` | Evaluate a JavaScript expression |
| `events_read` | `session:read` | Read retained events after a cursor |
| `extract_structured` | `browser:mutate`, `vision:assist` | Schema-shaped JSON read by the vision provider |
| `form_snapshot` | `page:read` | Bounded inventory of form controls and their state |
| `inspect` | `browser:mutate` | Visible page text, optionally scoped to one element |
| `intent_complete_form` | `browser:mutate`, `intent:execute` | Fill an ordered list of named fields. Never submits |
| `intent_detect_challenge` | `browser:mutate`, `intent:execute`, `vision:assist` | Classify a captcha or verification challenge |
| `intent_dismiss_obstruction` | `browser:mutate`, `intent:execute` | Dismiss a popup, overlay or cookie banner |
| `intent_enter_code` | `browser:mutate`, `intent:execute` | Enter a one-time code on a code step and submit it. Use after a submit returns `verificationCodeRequired` |
| `intent_extract` | `browser:mutate`, `intent:execute` | Read named fields without changing the page |
| `intent_fill` | `browser:mutate`, `intent:execute` | Fill one described control and verify the value |
| `intent_follow` | `browser:mutate`, `intent:execute` | Activate a control and verify the resulting state |
| `intent_locate` | `browser:mutate`, `intent:execute` | Find an element without acting |
| `intent_solve_challenge` | `browser:mutate`, `intent:execute`, `vision:assist` | Run the vision solve loop on a challenge |
| `intent_submit_and_verify` | `browser:mutate`, `intent:execute` | Submit once and verify the expected state, or the page change without one |
| `intent_wait_for_state` | `browser:mutate`, `intent:execute` | Wait for a described page state |
| `job_cancel` | `job:cancel` | Cancel an owned job |
| `job_status` | `job:read` | Read an owned job |
| `job_submit` | `job:submit` (+ `network:egress` for HTTP jobs) | Submit a built-in job |
| `navigate` | `browser:mutate` | Navigate a page to a URL |
| `network_log` | `browser:mutate` | Recorded network traffic as a HAR artifact |
| `page_activate` | `browser:mutate` | Bring a page to the front |
| `page_close` | `browser:mutate` | Close a page |
| `page_health` | `page:read` | Console errors, uncaught exceptions and failed requests the page recorded |
| `page_list` | `browser:mutate` | List a session's pages |
| `page_open` | `page:write` (+ `browser:mutate` with `url`) | Open a page, optionally navigating |
| `pdf` | `browser:mutate` | Print a page to a PDF artifact |
| `press_key` | `browser:mutate` | Press a named key or one character, with optional modifiers, and return the focused control. On Firefox, activate a background tab with `page_activate` first. |
| `recovery_status` | `recovery:read` | Read a workflow's checkpoint and receipts |
| `runtime_info` | `session:read` | Runtime version, active sessions, sessions lost when the previous runtime stopped (`lostSessions`), credential expiry |
| `screenshot` | `browser:mutate` (+ `file:download` with `saveAs`) | Capture an artifact and optionally write it to the downloads directory |
| `session_capabilities` | `session:read` | Observe an owned session's engine-option support, grants, policy, and connection state |
| `session_close` | `session:write` | Close a session and release its browser |
| `session_create` | `session:write` | Create a session |
| `session_list` | `session:read` | List the caller's sessions |
| `toolset_select` | none | Narrow `tools/list` to one phase |
| `type_text` | `browser:mutate` | Type text into a selector or target |
| `upload_files` | `browser:mutate`, `file:upload` | Set files on a file input; on Chromium, a target with no file input is clicked and the files go to the input its file chooser opens |
| `wait_for` | `browser:mutate` | Wait for a page condition |
| `workflow_observe` | `page:read` | Read page context for a goal |
| `workflow_recover` | `recovery:write` | Resume or restart from the last verified checkpoint |
| `workflow_run` | `browser:mutate`, `intent:execute` (+ what each step's tool needs) | Run a named workflow of existing tools in one call |
| `workflow_save` | `browser:mutate`, `intent:execute` | Save the session's completed actions as a workflow file |
| `workflow_start` | `session:read`, `session:write`, `page:write` (+ `browser:mutate` with `url`) | Create session, page and workflow in one call |

## Parameters

### Sessions and pages

| Tool | Parameters |
|---|---|
| `session_create`, `workflow_start` | `profile` (required), `proxy`, `executionPolicy`, `zigzagzig`; `workflow_start` also takes `url` and `callerKey` (1 to 128 characters) |
| `page_open` | `sessionId` (required), `url`. With `url` the result includes `navigationOutcome`. A load that runs out of time keeps the page open; any other failed load closes it and sets `pageClosed` |
| `page_list`, `page_close`, `page_activate` | `sessionId`, `pageId` or `workflowHandle` |
| `toolset_select` | `toolset`: `explore`, `act`, `intent`, `verify` or `full` |

`executionPolicy` flags are all off by default: `javascriptEvaluation`, `visionAssist`, `fingerprint`, `humanize`, `passwordManager`, `extensionWindows`. `extensionWindows` lets the session drive the approval windows of the extensions its Chromium profile lists (see [configuration](../guides/configuration.md)). `visionNode` names the vision node the session escalates to; without it the session uses the runtime's loopback vision node, if one is configured. `engine` (`chromium` or `firefox`) picks the session's browser engine; without it the session uses the runtime's default (see `bobby engine`). Sessions on both engines run side by side in one runtime, `session_capabilities` reports each session's engine, and an engine the runtime cannot run, such as Firefox with no enrolled profile, declines the call. `headless: true` runs the session's Chromium windowless with a disposable profile, whatever the runtime's window setting; a Firefox session refuses it. `pageErrors: true` records console errors and uncaught exceptions on Chromium, which enables a console domain pages can detect; Firefox records them in every session. `zigzagzig: true` creates a session with `javascriptEvaluation`, `visionAssist`, `fingerprint` and `humanize` on and automatic recovery; it is advertised only to principals holding `browser:fingerprint` and `browser:humanize`.

### Reading a page

| Tool | Parameters |
|---|---|
| `a11y_snapshot` | `maxNodes` 1 to 2048 (default 256), `target` to scope. See [Accessibility snapshot](../guides/accessibility-snapshot.md) |
| `form_snapshot` | `maxControls` 1 to 512. Passwords are redacted |
| `inspect` | `selector` or `target`, `includeHtml`. On Chromium, whole-page text is cut at 65,536 characters and the inspection is marked `truncated: true`; scope the read with `selector` or `target` for the rest. Page text ends with a `Form field values:` section listing filled fields as `Name: "value"`; passwords, one-time codes, card data and fields named as secrets are left out |
| `screenshot` | `mode`: viewport, full page or element. `maxEdge` shrinks the stored image to that many pixels on its longest side. `saveAs` also saves the image, with `download_url`'s `saveAs` rules |
| `pdf` | `landscape`, `printBackground`, `scale` 0.1 to 2.0, `pageRanges` |
| `network_log` | `clear`. Recording starts at the first call; `clear: false` keeps the buffer |
| `page_health` | `clear` empties the record after reading it. Recording starts when the page opens |
| `context_ask`, `context_neighbors` | `description` (required, up to 256 bytes) |
| `wait_for` | `condition` with `timeoutMs`, or `durationMs` alone for a fixed delay. The limit is 54 seconds. An `all` condition holds when its 1 to 16 pollable conditions hold in the same poll. `waitConditionTimedOut` includes the last observation where available |
| `extract_structured` | `schema` (required), `purpose`. Needs `executionPolicy.visionAssist` |

Every action result carries `pageHealth` evidence with the console errors, uncaught exceptions, failed requests and 4xx/5xx responses recorded since the previous result, so a problem shows on the step that caused it. Each entry has `kind` (`consoleError`, `exception`, `requestFailed` or `httpError`), `message` (at most 300 characters), `source` (script location or request URL) and `count`. A page keeps 64 distinct entries; `dropped` counts the rest.

On Chromium, `inspect` and `form_snapshot` wait up to 2 seconds while a rendered element is marked `aria-busy="true"`. If it is still busy, `inspect` includes `pageBusy` configuration evidence and `form_snapshot` includes `pageBusy: true`. Read again for the settled state.

`wait_for` conditions are objects with a `kind`:

| `kind` | Fields |
|---|---|
| `element` | `target`, `state` |
| `text`, `value` | `target`, `matcher` |
| `url` | `matcher` |
| `document` | `ready` |
| `networkQuiet` | `idleMs`, `maxInFlight`, optional `ignoreUrlSubstrings`, `ignoreResourceTypes`, `ignoreLongLived` |

`matcher` is `{"kind": "exact" | "contains" | "regex", "value": "..."}`. `regex` uses Rust `regex` syntax, which has no look-around or backreferences.

### Acting on a page

| Tool | Parameters |
|---|---|
| `navigate` | `url` (required), `waitUntil`: `commit`, `domContentLoaded`, `interactive` or `networkIdle`; `timeoutMs` |
| `click` | `selector` or `target`; `modifiers` from `shift`, `ctrl`, `alt`, `meta`; `expectedUrl` |
| `click_and_wait_for_popup`, `click_and_wait_for_download` | `selector` or `target`, `timeoutMs`, `autoCheckpoint` |
| `type_text` | `value` (required), `selector` or `target`, `clearFirst` (default true; false appends), `expectedUrl` |
| `press_key` | `key` (required): a named key such as `Tab` or `ArrowDown`, or one character; `modifiers` from `shift`, `ctrl`, `alt`, `meta`; `target` (default: the focused control) |
| `control_action` | `target`, `action`: `setText`, `setChecked`, `selectOne`, `selectMany`, `setFiles`, `clear`, `activate`, `passwordManagerFill` or `credential` (both need `executionPolicy.passwordManager`) |
| `upload_files` | `paths` (required, up to 16), and `selector`, `target` or a form-snapshot `controlId` |
| `download_url` | `url`, `maxBytes` (both required), `saveAs`, `expectedContentType` |
| `dialog` | `action`: `accept` or `dismiss`; `timeoutMs` |
| `emulate` | `viewport`, `mobile`, `geolocation` |
| `cookie_get`, `cookie_delete` | `urls` (up to 64); `cookie_delete` also `names` |
| `cookie_set` | `cookies` (up to 128) |
| `evaluate_javascript` | `expression` (required), `timeoutMs`, `awaitPromise`. Needs `executionPolicy.javascriptEvaluation` |
| `command_execute` | `envelope` (required), `idempotencyKey` |

`click`, `type_text` and `upload_files` take either a CSS `selector` or a `target` of the form `{role, accessibleName, ordinal}`. Pass snapshot targets unchanged.

`navigate`, `page_open` and `workflow_start` open `http`, `https` and `data` URLs, and `file` URLs only when [`[http].allow_file_urls`](../guides/configuration.md#http) is `true`. Any other scheme fails with "navigation URL scheme is not supported".

On Chromium, `navigate` with `waitUntil: "commit"` returns the committed URL with an empty title. Use `domContentLoaded` when the title matters. `interactive` adds a document settling check after `DOMContentLoaded`, and `networkIdle` waits for network idle before settling. See [Firefox navigation](../guides/firefox-companion.md#navigation) for its readiness behavior.

A `callerKey` passed to `workflow_start` ties later results on that session to your job. Each `screenshot`, `checkpoint_save` and `intent_submit_and_verify` result then carries `evidenceKey` with the `callerKey`, the page `url` when observed, and the `sha256` of the result's screenshot (`null` when it has none). A `screenshot` with `saveAs` requires `file:download` and returns `savedTo`. A refused path, such as an existing file, fails the call with `policyDenied`. Set `fileOnly: true` on `screenshot`, `intent_complete_form`, or `intent_submit_and_verify` to receive screenshot artifact links without inline PNGs.

`download_url` saves under the configured downloads directory, which the advertised `saveAs` description names. `saveAs` must be a filename or an absolute path directly in that directory. The result echoes `savedTo` and a `sha256`, which is the proof of the saved bytes. The transfer requires equivalent HTTP cookie state and enforces destination policy on every redirect. `maxBytes` must be between 1 and the advertised maximum (`[http].max_download_bytes`). Text-like downloads also return `downloadPreviews` of up to 4 KiB.

On Chromium, `click_and_wait_for_download` uses browser events to associate the finished file with the clicked page or its new tab.

`selectOne` and `selectMany` match an option's value first, then its visible label. For `selectOne` on a native select, a unique label can also match after ignoring case, spaces and punctuation. The result reports `selectOneMatchConfidence`, and a failed match lists the available options.

`selectOne` opens supported menus and listboxes and verifies the choice after clicking. For a text suggestion box, it types the value and clicks the matching suggestion. If the widget requires a separate search action, run that action first and use `selectOne` on the open results. A timed-out lookup reports recent request activity when available. For a date picker with an ARIA grid, use the visible date's `data-date` or accessible label. `setText` rejects CR and LF in single-line controls.

Boundary tools (`click_and_wait_for_*`, `intent_follow` with `boundary`, `intent_submit_and_verify`) accept `autoCheckpoint` to checkpoint around a page-changing step. `click` and the `click_and_wait_for_*` tools accept pinned `commandId` and `attemptId`.

### Intents

Intent tools find controls by purpose and verify the result. Behavior and parameters are in [Intent commands](../guides/intents.md). All of them accept an optional `idempotencyKey`.

### Named workflows

To discover `workflow_run` from Explore, call `toolset_select` with `{"toolset":"intent"}` and refresh `tools/list`.

`workflow_run` runs a built-in workflow or a [workflow file](../guides/workflows.md) by name in one call, on the page its `workflowHandle` (or `sessionId` and `pageId`) names. `workflow` is the name and `inputs` its inputs; `bobby://workflows` lists every workflow with its inputs. Every step is a normal call of its tool, with that tool's capability checks, guards and evidence, under one `workflowId`. For a built-in, `url`, when set in `inputs`, is opened first with `navigate`.

| `workflow` | `inputs` | Steps |
|---|---|---|
| `fillForm` | `fields` (required, as in `intent_complete_form`), `submit` (`purpose`, `hints`, `expectedState`), `screenshot` | `intent_complete_form`, then `intent_submit_and_verify` when `submit` is set |
| `extractPage` | `fields` (required, as in `intent_extract`) | `intent_extract` |
| `collectLinks` | `list` (required, a target), `next` (`purpose`, `hints`, `expectedState`), `maxPages` (1 to 20, default 1) | `a11y_snapshot` of `list`, then `intent_follow` of `next`, per page |

A `fillForm` without `submit` stops after filling, so the form can be checked before it is sent. Field values take every `intent_complete_form` kind, so a sign-in form takes `credential` or `passwordManagerFill` and an upload takes `setFiles`.

The result has `status`, `workflow`, `workflowId` and `steps`, each `{tool, result}` with that call's result. The run stops at the first step that does not complete: `stoppedAt` names its tool, and `status` and `error` are that step's. `evidence` lists every screenshot the steps took. `collectLinks` adds `links` (`{name, url}`, in page order, each URL once, at most 512) and `pages`; it ends without an error when `next` is not on the page.

A workflow file's result also has `runId` and `outputs`, its steps carry their `id`, and `stoppedAt` names the step. Only a file workflow can reuse an unchanged prefix with `runId` and `from`. Check the [rerun and detail rules](../guides/workflows.md#results-and-reruns) before retrying. A stopped loop or `needsReconciliation` blocks replay.

`workflow_save` writes the actions and waits that completed in the session on this connection to `<name>.json` in the first workflow directory, as steps `workflow_run` replays: `navigate` (including a `workflow_start` `url`), `click`, `type_text`, `press_key`, `control_action`, `upload_files`, `wait_for` and the acting `intent_*` tools. Reads and failed calls are left out. A snapshot-ref target is written as the role, accessible name and ordinal it resolved to, and a step with none is listed in `skipped`; selectors the agent wrote stay as written. URLs on the first navigate's origin become `{"$input":"baseUrl","suffix":"/path"}`, with that origin as the default. Each `inputs` entry names a value the session used: every argument equal to it becomes that input, with the value as its default. A value typed into a password, code or card field becomes an input with no default and is never written. `name` is lowercase letters, digits and hyphens; an existing workflow of that name is never overwritten. The result has `workflow`, `path`, `steps`, `inputs` and `skipped`.

### Recovery, events and jobs

| Tool | Parameters |
|---|---|
| `checkpoint_save` | `checkpoint` (required), `evidenceRefs` |
| `recovery_status` | Use `workflowId` or `workflowHandle` for one workflow, with optional `summary: true` for checkpoint and receipt status. Use `sessionId` and optional `limit` to list recoverable workflows. With one live workflow, scope can be omitted |
| `workflow_recover` | `workflowId` |
| `events_read` | `limit` (required), `cursor` |
| `job_submit` | `name` (required), `payload`, `priority`, `maxRetries`, `timeoutMs`. Built-in names: `echo`, `sleep`, `http_probe`, `http_wait`, `http_fetch` |
| `job_status`, `job_cancel` | `jobId` |

See [Events and recovery](../guides/events-recovery.md).

## Toolsets

`tools/list` starts with the `explore` set to keep the handshake small. Hidden tools are still callable.

| Toolset | Advertises |
|---|---|
| `explore` | Observation, lifecycle, navigation, click, type, upload, `intent_complete_form`, `intent_submit_and_verify` |
| `act` | Page-changing tools, `command_execute`, `evaluate_javascript`, jobs |
| `intent` | The `intent_*` family and `workflow_run` |
| `verify` | Evidence, checkpoints, recovery, jobs |
| `full` | Everything the caller may use |

Choose the starting set with `[mcp] startup_toolset` or `BOBBY_MCP_TOOLSET`. Session and page lifecycle tools and `toolset_select` appear in every set.

## Results and errors

A command whose outcome is not `completed` returns `isError: true`; check it before continuing. Failures carry a repair hint, `error.repair` for command failures and `error.data.repair` for protocol rejections, as `{action, doc}`. Every error message ends with the repair text.

An input schema violation returns `isError: true`. Read `structuredContent.reason`,
`pointer`, `constraint`, and `repair`. For JSON-RPC `-32602` rejections,
read `error.data.reason` and `error.data.repair`.

| `reason` | Meaning |
|---|---|
| `schemaViolation` | `pointer` and `constraint` name the offending argument and the schema keyword. `repair.example` is a complete argument object the tool accepts; `<name>` strings are placeholders |
| `malformedArguments` | Passed the schema but could not be parsed |
| `deadlineOutOfRange` | `command_execute` deadline is past or more than five minutes ahead |
| `invalidIdempotencyKey` | Key is not 1 to 128 printable ASCII characters |
| `workflowBindingConflict` | A handle was sent together with explicit scope IDs |
| `unknownWorkflowHandle` | Handle is malformed, unknown, evicted or from an earlier connection |
| `hintsPerField` | `intent_complete_form`: top-level `hints` needs exactly one field without its own `hints` |
| `controlIdNotFound` | `upload_files`: `controlId` is not on the current form snapshot |
| `exactlyOneOfWorkflowIdOrSessionId` | `recovery_status` got both keys, or neither with no single live workflow |

Tool annotations (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`) let hosts gate calls. `intent_submit_and_verify`, `intent_follow`, `session_close`, `page_close` and `cookie_delete` are marked destructive.

## Resources, prompts and notifications

| Resource | Contents |
|---|---|
| `bobby://capabilities` | What each capability gates |
| `bobby://failure-taxonomy` | Error codes and repair actions |
| `bobby://intents` | The intent tools, their preconditions and verification |
| `bobby://primitives` | The flat tools and the commands they create |
| `bobby://job-handlers` | Built-in job names and payloads |

Screenshots and downloads are readable as `artifact://<id>` resources when the caller holds `artifact:capture`. Screenshot results also include the image inline.

Prompts: `start_browsing` (optional `url`), `fill_and_submit_form`, `extract_from_page` and `recover_workflow`. The last three take `sessionId` and `pageId`; `recover_workflow` also takes `workflowId`.

After `initialize` the server pushes `notifications/bobby/event` for each runtime event of the caller and `notifications/tools/list_changed` when the caller's capabilities change. Over HTTP they arrive on the `GET /v1/mcp` stream.
