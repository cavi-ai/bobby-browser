---
documentedVersion: {{PRODUCT_VERSION}}
---

# Accessibility snapshot

An accessibility snapshot is a compact tree of what is on the page: roles, names, form state, and a ready-to-use `target` for every actionable element. Agents read it to decide what to do, then pass a `target` to `click`, `type_text`, `upload_files` or an intent. It needs `browser:mutate` and does not change the page.

## Take a snapshot

MCP:

```json
{"name": "a11y_snapshot", "arguments": {"workflowHandle": "wf_0123456789abcdef0123456789abcdef", "maxNodes": 256}}
```

HTTP: submit a primitive command with `kind: "accessibilitySnapshot"` and `input: {"maxNodes": 256}` to `POST /v1/commands`.

`maxNodes` is 1 to 2048 and defaults to 256. When the page has more nodes, the evidence sets `truncated: true`; raise `maxNodes` or pass `target` to scope the snapshot to one region, such as the form you are working on. Over MCP, `workflow_observe` returns the same tree with retained context.

## Evidence

```ts
{ kind: "accessibilitySnapshot", pageId: string, nodes: AccessibilityNode[], truncated: boolean }
```

Each node is `{role, name, children?}`. Form controls add optional state:

| Field | Meaning |
|---|---|
| `value` | Current value. Sensitive values read `"[redacted]"`; an empty field reads empty |
| `description` | Accessible description |
| `required`, `disabled`, `readOnly`, `invalid` | Constraint state |
| `checked` | Checkbox or radio state |
| `autocomplete` | Autocomplete token |
| `valueMin`, `valueMax` | Range bounds |
| `target` | `{role, accessibleName, ordinal?}` for actionable nodes |
| `snapshotRef` | Short ref such as `e1`. Pass `target: {"snapshotRef":"e1"}` on a later action |

A snapshot can show `"[redacted]"` in place of masked field values or text recognized as credentials. Over MCP, a snapshot that contains this marker also carries `redactionReason`. Redaction depends on what the browser exposes and what the runtime recognizes.

Repeated role and name pairs get zero-based `ordinal` values in tree order. Ordinals count every matching control on the page, even ones cut by `maxNodes`. A node whose name is redacted has no `target`.

A snapshot nested in a compact MCP result, such as `postState`, keeps the first 10 options of each list inside a combobox and counts the rest in `optionsOmitted`; `selectOne` still matches any option. `a11y_snapshot` and `evidenceDetail: "full"` return every option. MCP results carry each text once. A node with a `target` has no `name`; read `target.accessibleName`. A list item, row, cell or heading whose descendants carry its text has no `name`. `StaticText` children that repeat their parent's name are omitted, as are bullet `ListMarker` nodes.

## Use a target

Pass it unchanged, or pass the node's `snapshotRef`:

```json
{"name": "type_text", "arguments": {
  "workflowHandle": "wf_0123456789abcdef0123456789abcdef",
  "target": {"role": "textbox", "accessibleName": "Phone", "ordinal": 1},
  "value": "555-0100"
}}
```

```json
{"name": "click", "arguments": {
  "workflowHandle": "wf_0123456789abcdef0123456789abcdef",
  "target": {"snapshotRef": "e1"}
}}
```

A `snapshotRef` is valid only for the latest snapshot of that page.

Over HTTP, a primitive command still has a `selector` field. Send `selector: ""` next to `target`.

For intents, convert the target to hints. In TypeScript:

```ts
import { fillEnvelope, intentHintsFromAccessibilityTarget } from "@cavi-ai/bobby-browser";

fillEnvelope(meta, "enter phone", { kind: "setText", value: "555-0100" },
  intentHintsFromAccessibilityTarget(node.target!));
```

A snapshot is not proof that an action worked. Check the command or intent evidence.

## Next

- [MCP tools](../surfaces/mcp-tools.md)
- [Intent commands](intents.md)
