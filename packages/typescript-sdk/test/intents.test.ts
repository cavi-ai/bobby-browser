import assert from "node:assert/strict";
import test from "node:test";

import { DEFAULT_DISMISS_OBSTRUCTION_TIMEOUT_MS, MAX_INTENT_PURPOSE_BYTES } from "../src/contracts.js";
import {
  assertIntentPurpose,
  completeFormRuntimeCommand,
  detectChallengeEnvelope,
  detectChallengeRuntimeCommand,
  dismissObstructionEnvelope,
  enterCodeRuntimeCommand,
  dismissObstructionRuntimeCommand,
  extractEnvelope,
  extractRuntimeCommand,
  fillEnvelope,
  followEnvelope,
  followRuntimeCommand,
  intentHintsFromAccessibilityTarget,
  locateEnvelope,
  locateRuntimeCommand,
  solveChallengeEnvelope,
  solveChallengeRuntimeCommand,
  submitAndVerifyEnvelope,
  waitForStateEnvelope,
} from "../src/intents.js";
import { controlActionRuntimeCommand } from "../src/controls.js";

const META = {
  commandId: "00000000-0000-4000-8000-000000000001",
  workflowId: "00000000-0000-4000-8000-000000000002",
  attemptId: "00000000-0000-4000-8000-000000000003",
  sessionId: "00000000-0000-4000-8000-000000000004",
  pageId: "00000000-0000-4000-8000-000000000005",
  deadline: "2026-07-16T12:00:00Z",
};

test("controlActionRuntimeCommand emits the exact primitive wire shape", () => {
  assert.deepEqual(
    controlActionRuntimeCommand(
      { role: "checkbox", accessibleName: "Terms", ordinal: null, framePath: [], shadowPath: [] },
      { kind: "setChecked", checked: true },
    ),
    {
      kind: "primitive",
      input: {
        kind: "controlAction",
        input: {
          target: { role: "checkbox", accessibleName: "Terms", ordinal: null, framePath: [], shadowPath: [] },
          action: { kind: "setChecked", checked: true },
        },
      },
    },
  );
});

test("intentHintsFromAccessibilityTarget preserves duplicate-control identity", () => {
  assert.deepEqual(
    intentHintsFromAccessibilityTarget({ role: "textbox", accessibleName: "Phone", ordinal: 1 }),
    {
      role: "textbox",
      nearText: { kind: "exact", value: "Phone" },
      ordinal: 1,
    },
  );
});

test("locateRuntimeCommand matches Rust golden nested wire shape", () => {
  const command = locateRuntimeCommand({ purpose: "Continue" });
  assert.deepEqual(command, {
    kind: "intent",
    input: {
      kind: "locate",
      input: {
        purpose: "Continue",
        hints: {
          role: null,
          accessibleName: null,
          nearText: null,
          ordinal: null,
          framePath: [],
          shadowPath: [],
          allowBestMatch: false,
        },
      },
    },
  });
});

test("locateEnvelope builds a full CommandEnvelope", () => {
  const envelope = locateEnvelope(META, "Continue");
  assert.equal(envelope.schemaVersion, 2);
  assert.equal(envelope.commandId, META.commandId);
  assert.equal(envelope.pageId, META.pageId);
  assert.deepEqual(envelope.command, locateRuntimeCommand({ purpose: "Continue" }));
});

test("fill / submitAndVerify / waitForState helpers nest correctly", () => {
  const fill = fillEnvelope(META, "Email", { kind: "setText", value: "a@b.co" });
  assert.deepEqual(fill.command, {
    kind: "intent",
    input: {
      kind: "fill",
      input: {
        purpose: "Email",
        hints: {
          role: null,
          accessibleName: null,
          nearText: null,
          ordinal: null,
          framePath: [],
          shadowPath: [],
          allowBestMatch: false,
        },
        value: { kind: "setText", value: "a@b.co", clearFirst: true },
      },
    },
  });

  const submit = submitAndVerifyEnvelope(META, "Submit application", {
    condition: { kind: "url", matcher: { kind: "contains", value: "/thanks" } },
    timeoutMs: 5_000,
  });
  assert.deepEqual(submit.command.kind, "intent");
  if (submit.command.kind !== "intent") throw new Error("expected intent");
  assert.equal(submit.command.input.kind, "submitAndVerify");

  const wait = waitForStateEnvelope(META, { kind: "document", ready: "interactive" }, 5_000);
  assert.deepEqual(wait.command, {
    kind: "intent",
    input: {
      kind: "waitForState",
      input: {
        condition: { kind: "document", ready: "interactive" },
        timeoutMs: 5_000,
      },
    },
  });
});

test("fillEnvelope setText defaults clearFirst to true (replace) on the wire", () => {
  const fill = fillEnvelope(META, "Email", { kind: "setText", value: "a@b.co" });
  if (fill.command.kind !== "intent" || fill.command.input.kind !== "fill") throw new Error("expected fill intent");
  assert.deepEqual(fill.command.input.input.value, { kind: "setText", value: "a@b.co", clearFirst: true });

  const appended = fillEnvelope(META, "Email", { kind: "setText", value: "x", clearFirst: false });
  if (appended.command.kind !== "intent" || appended.command.input.kind !== "fill") throw new Error("expected fill intent");
  assert.deepEqual(appended.command.input.input.value, { kind: "setText", value: "x", clearFirst: false });
});

test("fillEnvelope accepts selectMany and clear unchanged", () => {
  const many = fillEnvelope(META, "Toppings", { kind: "selectMany", values: ["ham", "cheese"] });
  if (many.command.kind !== "intent" || many.command.input.kind !== "fill") throw new Error("expected fill intent");
  assert.deepEqual(many.command.input.input.value, { kind: "selectMany", values: ["ham", "cheese"] });

  const cleared = fillEnvelope(META, "Email", { kind: "clear" });
  if (cleared.command.kind !== "intent" || cleared.command.input.kind !== "fill") throw new Error("expected fill intent");
  assert.deepEqual(cleared.command.input.input.value, { kind: "clear" });
});

test("completeFormRuntimeCommand preserves ordered fields and normalizes nested hints", () => {
  const command = completeFormRuntimeCommand({
    purpose: "complete application form",
    fields: [
      { name: "email", purpose: "enter email", hints: { role: "textbox", nearText: { kind: "exact", value: "Email address" } }, value: { kind: "setText", value: "ada@example.test" } },
      { name: "terms", purpose: "accept terms", hints: { role: "checkbox", nearText: { kind: "exact", value: "Accept terms" } }, value: { kind: "setChecked", checked: true } },
    ],
  });
  assert.equal(command.kind, "intent");
  if (command.kind !== "intent") throw new Error("expected intent");
  assert.equal(command.input.kind, "completeForm");
  if (command.input.kind !== "completeForm") throw new Error("expected completeForm");
  assert.deepEqual(command.input.input.fields.map((field) => field.name), ["email", "terms"]);
  assert.deepEqual(command.input.input.fields[0]?.value, { kind: "setText", value: "ada@example.test", clearFirst: true });
});

test("completeFormRuntimeCommand rejects empty and duplicate fields", () => {
  assert.throws(() => completeFormRuntimeCommand({ purpose: "complete form", fields: [] }), /must not be empty/);
  const field = { name: "email", purpose: "enter email", value: { kind: "setText", value: "a@b.co" } } as const;
  assert.throws(
    () => completeFormRuntimeCommand({ purpose: "complete form", fields: [field, field] }),
    /duplicate completeForm field name/,
  );
});

test("followRuntimeCommand matches Rust golden nested wire shape", () => {
  const command = followRuntimeCommand({
    purpose: "Details",
    expectedDestination: {
      condition: { kind: "url", matcher: { kind: "contains", value: "/details" } },
      timeoutMs: 5_000,
    },
  });
  assert.deepEqual(command, {
    kind: "intent",
    input: {
      kind: "follow",
      input: {
        purpose: "Details",
        hints: {
          role: null,
          accessibleName: null,
          nearText: null,
          ordinal: null,
          framePath: [],
          shadowPath: [],
          allowBestMatch: false,
        },
        expectedDestination: {
          condition: { kind: "url", matcher: { kind: "contains", value: "/details" } },
          timeoutMs: 5_000,
        },
        boundary: false,
      },
    },
  });
});

test("followEnvelope caps only the target wait on non-boundary actions", () => {
  const wait = { condition: { kind: "url", matcher: { kind: "contains", value: "/next" } }, timeoutMs: 8000 } as const;
  for (const targetWaitMs of [0, 5000]) {
    const { command } = followEnvelope(META, "Next", wait, { targetWaitMs });
    assert(command.kind === "intent" && command.input.kind === "follow");
    assert.equal(command.input.input.targetWaitMs, targetWaitMs);
    assert.deepEqual(command.input.input.expectedDestination, wait);
  }
  for (const targetWaitMs of [-1, 0.5, 5001]) {
    assert.throws(() => followEnvelope(META, "Next", wait, { targetWaitMs }), /targetWaitMs/);
  }
  assert.throws(() => followEnvelope(META, "Next", wait, { boundary: true, targetWaitMs: 0 }), /boundary/);
});

test("followEnvelope forwards boundary:true verbatim", () => {
  const envelope = followEnvelope(
    META,
    "Sign out",
    { condition: { kind: "url", matcher: { kind: "contains", value: "/signed-out" } }, timeoutMs: 5_000 },
    { boundary: true },
  );
  assert.deepEqual(envelope.command, {
    kind: "intent",
    input: {
      kind: "follow",
      input: {
        purpose: "Sign out",
        hints: {
          role: null,
          accessibleName: null,
          nearText: null,
          ordinal: null,
          framePath: [],
          shadowPath: [],
          allowBestMatch: false,
        },
        expectedDestination: {
          condition: { kind: "url", matcher: { kind: "contains", value: "/signed-out" } },
          timeoutMs: 5_000,
        },
        boundary: true,
      },
    },
  });
});

test("dismissObstructionRuntimeCommand matches Rust golden nested wire shape", () => {
  const command = dismissObstructionRuntimeCommand({ purpose: "Cookie notice close button" });
  assert.deepEqual(command, {
    kind: "intent",
    input: {
      kind: "dismissObstruction",
      input: {
        purpose: "Cookie notice close button",
        hints: {
          role: null,
          accessibleName: null,
          nearText: null,
          ordinal: null,
          framePath: [],
          shadowPath: [],
          allowBestMatch: false,
        },
        timeoutMs: DEFAULT_DISMISS_OBSTRUCTION_TIMEOUT_MS,
      },
    },
  });
});

test("dismissObstructionEnvelope forwards an explicit timeoutMs verbatim", () => {
  const envelope = dismissObstructionEnvelope(META, "Cookie notice close button", {
    timeoutMs: 3_000,
  });
  assert.deepEqual(envelope.command, {
    kind: "intent",
    input: {
      kind: "dismissObstruction",
      input: {
        purpose: "Cookie notice close button",
        hints: {
          role: null,
          accessibleName: null,
          nearText: null,
          ordinal: null,
          framePath: [],
          shadowPath: [],
          allowBestMatch: false,
        },
        timeoutMs: 3_000,
      },
    },
  });
});

test("extractRuntimeCommand matches Rust golden nested wire shape", () => {
  const command = extractRuntimeCommand({
    purpose: "Profile summary",
    fields: [
      { name: "displayName", purpose: "Display name", value: { kind: "text" } },
      { name: "profileLink", purpose: "Profile link", value: { kind: "href" } },
    ],
  });
  assert.deepEqual(command, {
    kind: "intent",
    input: {
      kind: "extract",
      input: {
        purpose: "Profile summary",
        fields: [
          {
            name: "displayName",
            purpose: "Display name",
            hints: {
              role: null,
              accessibleName: null,
              nearText: null,
              ordinal: null,
              framePath: [],
              shadowPath: [],
              allowBestMatch: false,
            },
            value: { kind: "text" },
          },
          {
            name: "profileLink",
            purpose: "Profile link",
            hints: {
              role: null,
              accessibleName: null,
              nearText: null,
              ordinal: null,
              framePath: [],
              shadowPath: [],
              allowBestMatch: false,
            },
            value: { kind: "href" },
          },
        ],
      },
    },
  });
});

test("extractRuntimeCommand rejects an empty field list", () => {
  assert.throws(() => extractRuntimeCommand({ purpose: "Profile summary", fields: [] }), /at least one field/);
});

test("extractRuntimeCommand rejects duplicate field names", () => {
  assert.throws(
    () =>
      extractRuntimeCommand({
        purpose: "Profile summary",
        fields: [
          { name: "displayName", purpose: "Display name", value: { kind: "text" } },
          { name: "displayName", purpose: "Secondary name", value: { kind: "text" } },
        ],
      }),
    /duplicate extract field name/,
  );
});

test("extractRuntimeCommand rejects an empty field name", () => {
  assert.throws(
    () =>
      extractRuntimeCommand({
        purpose: "Profile summary",
        fields: [{ name: "   ", purpose: "Display name", value: { kind: "text" } }],
      }),
    /field name must not be empty/,
  );
});

test("extractEnvelope builds a full CommandEnvelope with an attribute field", () => {
  const envelope = extractEnvelope(META, "Profile summary", [
    { name: "userId", purpose: "User id", value: { kind: "attribute", attribute: "data-user-id" } },
  ]);
  assert.deepEqual(envelope.command, {
    kind: "intent",
    input: {
      kind: "extract",
      input: {
        purpose: "Profile summary",
        fields: [
          {
            name: "userId",
            purpose: "User id",
            hints: {
              role: null,
              accessibleName: null,
              nearText: null,
              ordinal: null,
              framePath: [],
              shadowPath: [],
              allowBestMatch: false,
            },
            value: { kind: "attribute", attribute: "data-user-id" },
          },
        ],
      },
    },
  });
});

test("challenge intent builders emit the exact nested wire shape", () => {
  const detect = detectChallengeRuntimeCommand({ purpose: "check what blocks this page" });
  assert.deepEqual(detect, {
    kind: "intent",
    input: {
      kind: "detectChallenge",
      input: {
        purpose: "check what blocks this page",
        // Default budget mirrors the runtime's 15s detect default; region
        // stays absent unless the caller narrows the search.
        hints: { timeoutMs: 15_000 },
      },
    },
  });
  const solve = solveChallengeRuntimeCommand({
    purpose: "clear the recaptcha blocking the form",
    hints: { region: { x: 10, y: 20, width: 300, height: 150 }, timeoutMs: 45_000 },
  });
  assert.deepEqual(solve, {
    kind: "intent",
    input: {
      kind: "solveChallenge",
      input: {
        purpose: "clear the recaptcha blocking the form",
        hints: { region: { x: 10, y: 20, width: 300, height: 150 }, timeoutMs: 45_000 },
      },
    },
  });
});

test("challenge envelopes carry the meta ids end to end", () => {
  const detect = detectChallengeEnvelope(META, "check what blocks this page");
  assert.equal(detect.commandId, META.commandId);
  assert.equal(detect.workflowId, META.workflowId);
  assert.equal(detect.attemptId, META.attemptId);
  assert.equal(detect.sessionId, META.sessionId);
  assert.equal(detect.pageId, META.pageId);
  assert.equal(detect.command.kind, "intent");
  const solve = solveChallengeEnvelope(META, "clear the recaptcha");
  assert.equal(solve.commandId, META.commandId);
  assert.equal(
    solve.command.kind === "intent" && solve.command.input.kind === "solveChallenge",
    true,
    "solve envelope wraps a solveChallenge intent command",
  );
});

test("assertIntentPurpose enforces the 256-byte bound", () => {
  assert.doesNotThrow(() => assertIntentPurpose("a".repeat(MAX_INTENT_PURPOSE_BYTES)));
  assert.throws(() => assertIntentPurpose(""), /non-empty/);
  assert.throws(() => assertIntentPurpose("a".repeat(MAX_INTENT_PURPOSE_BYTES + 1)), /256/);
  assert.throws(() => locateEnvelope(META, "a".repeat(257)), /256/);
});

test("submitAndVerifyEnvelope omits an absent expectedState", () => {
  const submit = submitAndVerifyEnvelope(META, "Submit application", undefined);
  if (submit.command.kind !== "intent") throw new Error("expected intent");
  assert.equal(submit.command.input.kind, "submitAndVerify");
  assert.deepEqual(Object.keys(submit.command.input.input), ["purpose", "hints"]);
});

test("enterCodeRuntimeCommand submits by default and omits an absent expectedState", () => {
  const command = enterCodeRuntimeCommand({ code: "123-456" });
  assert.equal(command.kind, "intent");
  assert.deepEqual(
    { ...(command.input as { input: object }).input },
    {
      code: "123-456",
      hints: command.input.kind === "enterCode" ? command.input.input.hints : undefined,
      submit: true,
    },
  );
  assert.throws(() => enterCodeRuntimeCommand({ code: " - " }));
});
