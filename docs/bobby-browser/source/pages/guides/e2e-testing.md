---
documentedVersion: {{PRODUCT_VERSION}}
---

# Testing an app

An agent can test a web app through Bobby the way a person clicks through it: one windowless session per run, compact results, console and network errors on every step, and the finished flow saved as a workflow file that runs again from the shell.

## Start a test session

```json
{"name": "workflow_start", "arguments": {"profile": "test", "url": "http://127.0.0.1:3000/", "executionPolicy": {"headless": true, "pageErrors": true}}}
```

`headless` runs the session's Chromium without a window and with a disposable profile. `pageErrors` records console errors and uncaught exceptions on Chromium; Firefox records them in every session. Failed requests and 4xx/5xx responses are recorded on both engines.

## Drive the flow

Fill forms with `intent_complete_form`, submit with `intent_submit_and_verify` and an `expectedState`, and follow links with `intent_follow`. Results carry the page state they produced, so the next step rarely needs a separate read.

A check that needs several facts at once is one `wait_for` with an `all` condition:

```json
{"name": "wait_for", "arguments": {"workflowHandle": "wf_0123456789abcdef0123456789abcdef", "timeoutMs": 5000, "condition": {"kind": "all", "conditions": [
  {"kind": "url", "matcher": {"kind": "contains", "value": "/projects/"}},
  {"kind": "text", "target": {"role": "heading"}, "matcher": {"kind": "contains", "value": "Atlas"}}]}}}
```

It holds when every condition holds in the same poll. On timeout the message names each unmet condition and what it last read.

## Read page health

Every action result carries `pageHealth` evidence with the console errors, exceptions, failed requests and 4xx/5xx responses recorded since the previous result, so a broken widget or a failing API call shows on the step that caused it. `page_health` lists everything since the page opened, with counts; `clear: true` empties it.

## Save the flow

```json
{"name": "workflow_save", "arguments": {"workflowHandle": "wf_0123456789abcdef0123456789abcdef", "name": "sign-in", "inputs": {"email": "ada@example.com"}}}
```

`workflow_save` writes `sign-in.json` to the first workflow directory from the actions that completed in the session: reads and failed attempts are left out, snapshot refs become role and name targets, and URLs follow a `baseUrl` input that defaults to the origin the session opened. Values named in `inputs` become inputs; a value typed into a password, code or card field becomes an input with no default and is never written, and so does a URL that carries a password or a secret parameter. An existing workflow is never overwritten.

## Run it from the shell

```bash
bobby workflow run sign-in --headless --input baseUrl=http://127.0.0.1:4000 --input password="$APP_PASSWORD"
```

`bobby workflow run` opens a fresh session with `pageErrors` on, runs the workflow, closes the session and prints one line per step with any page errors under it. It exits 0 when the run completes with no page errors, 1 when a step fails or a page error is recorded, and 2 when it cannot run. `--allow-page-errors` passes a run that completes with page errors, and `--json` prints the `workflow_run` result.

## Keep results small

Tool text is a lean copy of `structuredContent`: completed results leave out ids, nulls, empty lists and default flags, and failures stay whole for repair. See [Response size](../surfaces/mcp-tools.md#response-size).
