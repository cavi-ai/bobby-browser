/**
 * Wire contracts for the Bobby Browser `/v1` interface.
 *
 * Types here are the JSON shapes exchanged with a running runtime. Keep
 * {@link INTERFACE_VERSION} aligned with the server you call.
 */

/** Interface version negotiated via the `x-interface-version` request header. */
export const INTERFACE_VERSION = "2026-08-19" as const;

export type Id = string;
export type JsonValue = null | boolean | number | string | JsonValue[] | { [key: string]: JsonValue };

/** Provider health classification from `/v1/runtime`. Report-only. */
export type ProviderHealthStatus = "healthy" | "degraded" | "unhealthy";
export interface ProviderHealthSnapshot { providerMode: string; status: ProviderHealthStatus; successes: number; failures: number; consecutiveFailures: number; budgetViolations: number; lastLatencyMs?: number; latencyBudgetMs?: number; failureThreshold: number; }
export interface StorageIntegrityIssue { store: "commandIdempotency" | "lifecycleIdempotency" | "jobIdempotency" | "jobJournal"; reason: "unreadableLedger" | "duplicateLedgerKey" | "ledgerCapacityExceeded" | "unreadableJobHistory"; }
/** A session that ended when its runtime stopped, with the pages it held. */
export interface LostSession { sessionId: string; pageIds: string[]; }
export interface RuntimeInfo { engineScope?: "chromium" | "firefox" | "webKit"; storageIntegrity?: StorageIntegrityIssue[]; /** Sessions the previous runtime held when it stopped. */ lostSessions?: LostSession[]; version: string; capabilities: string[]; active_sessions: number; queued_jobs: number; uptime_ms: number; visionProposeBudgetMs?: number; /** Process-local operational metrics; nested counters stay opaque to this contract. */ operationalMetrics?: Record<string, JsonValue>; /** Present when a vision provider is configured. */ providerHealth?: ProviderHealthSnapshot[]; }
export interface SessionState { id: Id; profile: string; proxy: string | null; page_ids: Id[]; created_at: string; last_used_at: string; execution_policy: { javascriptEvaluation: boolean; visionAssist: boolean; fingerprint: boolean; humanize: boolean; passwordManager: boolean; extensionWindows?: boolean; visionNode?: string; /** Browser engine for this session. */ engine?: "chromium" | "firefox"; headless?: boolean; pageErrors?: boolean }; /** Present iff true: a godmode session running the ZigZagZig recovery ladder. */ zigzagzig?: boolean; }
export type PageMode = "Document" | "Interactive" | "Render";
export interface PageState { id: Id; session_id: Id; url: string | null; mode: PageMode; ready_state: string; pending_requests: number; }
/** Session execution policy. Omitted fields default to denied. */
export interface ExecutionPolicy { javascriptEvaluation?: boolean; visionAssist?: boolean; fingerprint?: boolean; humanize?: boolean; passwordManager?: boolean; /** Read and press windows opened by the extensions the operator listed for this browser. */ extensionWindows?: boolean; visionNode?: string; /** Browser engine for this session; omitted uses the runtime's default. */ engine?: "chromium" | "firefox"; /** Run this session's Chromium windowless with a disposable profile. */ headless?: boolean; /** Record console errors and uncaught exceptions on Chromium. */ pageErrors?: boolean; }
export interface CreateSessionRequest { profile: string; proxy: string | null; executionPolicy?: ExecutionPolicy; /** Godmode session: every capability on + the ZigZagZig recovery ladder on every page-bound command. */ zigzagzig?: boolean; }
export interface OpenPageRequest { session_id: Id; }

export type JobPriority = "low" | "normal" | "high" | "critical";
export type JobStatus = "pending" | "running" | "completed" | "failed" | "cancelled" | "reconciliationRequired" | "resolved";
export interface SubmitJobRequest {
  name: string;
  payload?: JsonValue;
  priority?: JobPriority;
  maxRetries?: number;
  timeoutMs?: number;
}
export interface JobSubmitResponse { jobId: string; status: JobStatus; }
export interface JobResult {
  jobId: string;
  success: boolean;
  output: JsonValue | null;
  error: string | null;
  completedAt: string;
}
export type JobResolutionDecision = "effectObserved" | "effectAbsent";
export interface JobResolutionRequest { decision: JobResolutionDecision; evidenceSha256: string; }
export interface JobResolutionReceipt extends JobResolutionRequest { jobId: string; actor: string; resolvedAt: string; provenance: "operatorAttested"; }
/** Body of `POST /v1/principals`. */
export interface IssuePrincipalRequest { principalId: string; capabilities: Capability[]; expiresAt: string; }
/** Scoped principal answered by `POST /v1/principals`; the bearer is returned once. */
export interface IssuedPrincipal extends IssuePrincipalRequest { bearer: string; }
export interface JobStatusResponse {
  resolution?: JobResolutionReceipt;
  id: string;
  name: string;
  priority: JobPriority;
  status: JobStatus;
  payload: JsonValue;
  createdAt: string;
  startedAt: string | null;
  completedAt: string | null;
  retryCount: number;
  maxRetries: number;
  result: JobResult | null;
  error: string | null;
  timeoutMs: number | null;
  correlationId: Id | null;
}

export type ErrorLayer = "interface" | "broker" | "workflow" | "page" | "driver" | "browser" | "network" | "site" | "journal";
export type Capability = "session:read" | "session:write" | "page:read" | "page:write" | "context:read" | "browser:mutate" | "network:egress" | "file:upload" | "file:download" | "javascript:evaluate" | "intent:execute" | "vision:assist" | "recovery:read" | "recovery:write" | "artifact:read" | "artifact:capture" | "job:submit" | "job:read" | "job:cancel" | "authority:admin" | "browser:fingerprint" | "browser:humanize";
export type InterfaceErrorCode = "invalidRequest" | "unsupportedInterfaceVersion" | "invalidIdempotencyKey" | "idempotencyConflict" | "deadlineExceeded" | "authenticationFailed" | "tokenExpired" | "missingCapability" | "malformedScope" | "artifactDenied" | "unsupportedOperation" | "notFound" | "resourceExhausted" | "engineUnreachable" | "browserCommandFailed" | "internal";
export interface InterfaceError {
  code: InterfaceErrorCode;
  layer: ErrorLayer;
  message: string;
  correlationId: Id;
  commandId: Id | null;
  retryable: boolean;
  retryAfterMs: number | null;
  reconciliationRequired: boolean;
  requiredCapability: Capability | null;
}

export type CommandErrorCode = "invalidRequest" | "notFound" | "deadlineExceeded" | "browserLaunchFailed" | "browserCommandFailed" | "verificationFailed" | "journalFailed" | "resourceExhausted" | "policyDenied" | "internal" | "targetNotFound" | "targetAmbiguous" | "frameNotFound" | "shadowRootUnavailable" | "targetDetached" | "targetObscured" | "targetOutOfBounds" | "waitConditionTimedOut" | "screenshotCaptureFailed" | "networkPolicyDenied" | "httpResponseTooLarge" | "httpTransferFailed" | "httpStateConflict" | "httpEquivalenceUnproven" | "intentCompileFailed" | "intentActionMismatch" | "obstructionSuspected" | "visionAssistDenied" | "visionAssistFailed" | "expectedStatePreSatisfied" | "boundaryAlreadyExecuted" | "verificationCodeRequired" | "verificationLinkRequired" | "confirmedOutsideExpectedState";
export interface CommandError { code: CommandErrorCode; message: string; layer: ErrorLayer; retryable: boolean; }

/** Maximum UTF-8 byte length for intent `purpose` strings. */
export const MAX_INTENT_PURPOSE_BYTES = 256 as const;
/** Default timeout (ms) when `DismissObstructionIntent.timeoutMs` is omitted. */
export const DEFAULT_DISMISS_OBSTRUCTION_TIMEOUT_MS = 5_000 as const;

export type ExecutionPath = "directHttp" | "browser" | "browserFallback";
export type ExecutionReason = "eligibleStaticDocument" | "eligibleExplicitDownload" | "ineligibleCommand" | "semanticTargetRequired" | "javascriptRequired" | "unsupportedContentType" | "stateConflict" | "policyRequired" | "pageMutated";
export interface TargetSpec { css?: string | null; testId?: string | null; role?: string | null; accessibleName?: string | null; label?: string | null; text?: TextMatch | null; attributes?: Record<string, string>; framePath?: TargetSpec[]; shadowPath?: TargetSpec[]; ordinal?: number | null; allowBestMatch?: boolean; snapshotRef?: string | null; }
export type TextMatch = { kind: "exact" | "contains" | "regex"; value: string };
/** The control holding focus, named the way target resolution names it. */
export interface FocusedControl { tag: string; role?: string; name?: string; }
export interface TargetFingerprint { pageId: Id; frame: string | null; role: string | null; name: string | null; stableAttributes: Record<string, string>; }
export interface CandidateEvidence { role: string | null; name: string | null; ordinal?: number; score: number; reasons: string[]; }
export interface PageEvidence { pageId: Id; url: string; title: string; }
type PollWaitCondition =
  | { kind: "element"; target: TargetSpec; state: "attached" | "detached" | "visible" | "hidden" | "enabled" | "disabled" }
  | { kind: "text" | "value"; target: TargetSpec; matcher: TextMatch }
  | { kind: "url"; matcher: TextMatch }
  | { kind: "document"; ready: "commit" | "domContentLoaded" | "interactive" | "networkIdle" }
  | {
      kind: "networkQuiet";
      idleMs: number;
      maxInFlight: number;
      ignoreUrlSubstrings?: string[];
      ignoreResourceTypes?: NetworkResourceType[];
      ignoreLongLived?: boolean;
    };

export type WaitCondition =
  | PollWaitCondition
  | { kind: "delay"; durationMs: number }
  /** Holds when its 1 to 16 conditions hold in the same poll. */
  | { kind: "all"; conditions: PollWaitCondition[] };

export type NetworkResourceType =
  | "Document"
  | "Stylesheet"
  | "Image"
  | "Media"
  | "Font"
  | "Script"
  | "TextTrack"
  | "XHR"
  | "Fetch"
  | "Prefetch"
  | "EventSource"
  | "WebSocket"
  | "Manifest"
  | "SignedExchange"
  | "Ping"
  | "CSPViolationReport"
  | "Preflight"
  | "FedCM"
  | "Other";

export type IntentResolutionPath = "deterministic" | "visionFallback" | "visionPrefill" | "context";
export interface ExecutionRecord {
  intentKind: string;
  purpose: string | null;
  resolutionPath: IntentResolutionPath;
  planSummary: string;
  candidates: CandidateEvidence[];
  waitElapsedMs: number | null;
  verification: string;
  artifactIds: string[];
  visionProposalSha256: string | null;
}

/** Discriminated evidence payloads returned on command outcomes (`kind` tag). */
export type Evidence =
  | { kind: "executionPath"; path: ExecutionPath; reason: ExecutionReason; stateVersion: number; elapsedMs: number; bytes: number | null; sha256: string | null; finalUrl?: string; contentType?: string; status?: number; redirectChain?: string[] }
  | { kind: "navigation"; url: string; title: string }
  | { kind: "inspection"; selector: string | null; url: string; title: string; text: string; html: string | null; truncated?: true; pageDerived?: true }
  | { kind: "submitSettlement"; outcome: "settled" | "validationRejected" }
  | { kind: "networkActivity"; requests: { method: string; url?: string; status?: number; pending: boolean }[]; pageDerived?: true }
  | { kind: "element"; selector: string; text: string | null }
  | { kind: "upload"; selector: string; paths: string[]; sha256?: string[] }
  | { kind: "page"; pageId: Id; url: string; title: string }
  | { kind: "pageGeneration"; pageId: Id; generation: number }
  | { kind: "pages"; pages: PageEvidence[] }
  | { kind: "popup"; openerPageId: Id; pageId: Id; url: string; title: string }
  | { kind: "popupClosed"; popupPageId: Id; openerPageId: Id }
  | { kind: "download"; filename: string; path: string; bytes: number; sha256: string; savedTo?: string }
  | { kind: "configuration"; name: string; value: string }
  | { kind: "resolution"; target: TargetSpec; fingerprint: TargetFingerprint; candidates: CandidateEvidence[]; bestMatchAuthorized: boolean }
  | { kind: "wait"; condition: WaitCondition; elapsedMs: number; observations: number; excludedClasses?: string[]; observed?: string }
  | { kind: "screenshot"; artifactId: Id; mediaType: string; width: number; height: number; bytes: number; sha256: string; sessionId?: Id; workflowId?: Id; pageId?: Id; url?: string; capturedAt?: string }
  | { kind: "browserExecution"; engine: string; browserVersion: string; profileId: string; interactionPath: string }
  | { kind: "javaScriptResult"; value: JsonValue; truncated: boolean }
  | { kind: "accessibilitySnapshot"; pageId: Id; nodes: AccessibilityNode[]; truncated: boolean; pageDerived?: true }
  | { kind: "formSnapshot"; snapshot: FormSnapshot }
  | { kind: "formValidation"; issues: FormValidationIssue[] }
  | { kind: "codeEntry"; fields: FormControlTarget[]; codeLength?: number; destinationHint?: string }
  | { kind: "controlAction"; action: ControlActionEvidence }
  | { kind: "keyPress"; key: string; modifiers?: ClickModifier[]; focused?: FocusedControl; pageDerived?: true }
  | { kind: "structuredExtraction"; pageId: Id; value: JsonValue; truncated: boolean; pageDerived?: true }
  | { kind: "challengeDetection"; confidence: number; detection: ChallengeDetection | null; priorKind?: string }
  | { kind: "outcomeReading"; outcome: PageOutcome; message?: string; confidence: number; pageDerived?: true }
  | { kind: "cookieState"; pageId: Id | null; cookies: CookieRecord[] }
  | { kind: "pdfArtifact"; artifactId: string; mediaType: string; bytes: number; sha256: string }
  | { kind: "dialog"; dialogType: string; message: string; action: "accept" | "dismiss" }
  | { kind: "emulation"; viewport: ViewportSize | null; geolocation: GeolocationCoordinates | null }
  | { kind: "harArtifact"; artifactId: string; mediaType: string; bytes: number; sha256: string; entries: number }
  | { kind: "pageHealth"; entries: PageHealthEntry[]; dropped?: number; pageDerived?: true }
  | { kind: "intentExecution"; record: ExecutionRecord }
  | { kind: "humanization"; engine: string; actions: number; synthesizedMs: number }
  | { kind: "extraction"; field: string; value?: string; resolutionPath: IntentResolutionPath; errorCode?: CommandErrorCode };

/** Result of `POST /v1/commands`, discriminated by `status`. */
export type CommandOutcome =
  | { status: "completed"; commandId: Id; evidence: Evidence[] }
  | { status: "retryableFailure"; commandId: Id; error: CommandError }
  | { status: "needsReconciliation"; commandId: Id; error: CommandError; evidence: Evidence[] }
  | { status: "policyDenied"; commandId: Id; error: CommandError }
  | { status: "resourceExhausted"; commandId: Id; error: CommandError; retryAfterMs: number }
  | { status: "restarted"; commandId: Id; priorAttemptId: Id; attemptId: Id; reason: string; evidence: Evidence[] }
  | { status: "failed"; commandId: Id; error: CommandError; evidence?: Evidence[] };

export type WaitUntil = "commit" | "domContentLoaded" | "interactive" | "networkIdle";
export interface NavigateCommand { url: string; waitUntil: WaitUntil; timeoutMs: number; }
export interface DownloadUrlCommand { url: string; expectedContentType?: string | null; maxBytes: number; saveAs?: string | null; }
export interface InspectCommand { selector?: string | null; target?: TargetSpec | null; includeHtml: boolean; }
export type ClickModifier = "shift" | "ctrl" | "alt" | "meta";
export interface ClickCommand { selector: string; target?: TargetSpec | null; boundary: boolean; expectedUrl?: string | null; modifiers?: ClickModifier[]; }
export interface TypeTextCommand { selector: string; target?: TargetSpec | null; value: string; clearFirst: boolean; expectedUrl?: string | null; }
/** Presses one key on `target`, or on the control that holds focus when it is absent. */
export interface PressKeyCommand { key: string; modifiers?: ClickModifier[]; target?: TargetSpec; }
export interface UploadFilesCommand { selector: string; target?: TargetSpec | null; paths: string[]; }
export interface UploadAndConfirmCommand { upload: UploadFilesCommand; expectedState: WaitForCommand; }
export interface OpenPageCommand { url?: string | null; }
export interface ClosePageCommand { pageId: Id; }
export interface ActivatePageCommand { pageId: Id; }
export interface AccessibilitySnapshotCommand { maxNodes?: number | null; target?: TargetSpec | null; }
export interface ExtractStructuredCommand { schema: unknown; purpose?: string | null }
export interface CookieRecord { name: string; value: string; domain: string; path: string; secure: boolean; httpOnly: boolean; sameSite?: string; expiresUnix?: number }
export interface SetCookieParam { name: string; value: string; url: string; path?: string | null; secure?: boolean; httpOnly?: boolean; sameSite?: string | null; expiresUnix?: number | null }
export interface GetCookiesCommand { urls?: string[] }
export interface SetCookiesCommand { cookies: SetCookieParam[] }
export interface DeleteCookiesCommand { urls?: string[]; names?: string[] }
export interface NetworkLogCommand { clear?: boolean; }
export interface PageHealthCommand { clear?: boolean; }
export interface PageHealthEntry { kind: "consoleError" | "exception" | "requestFailed" | "httpError"; message: string; source?: string; count: number; }
export interface EmulateCommand { viewport?: ViewportSize | null; geolocation?: GeolocationCoordinates | null; mobile?: boolean | null; }
export interface HandleDialogCommand { action: "accept" | "dismiss"; timeoutMs?: number | null; }
export interface PrintToPdfCommand { landscape?: boolean; printBackground?: boolean; scale?: number | null; pageRanges?: string | null }
export interface AccessibilityTarget { role: string; accessibleName: string; ordinal?: number; framePath?: SemanticTargetSegment[] }
export interface AccessibilityNode {
  role?: string;
  inputType?: string;
  name?: string;
  target?: AccessibilityTarget;
  snapshotRef?: string;
  value?: string;
  description?: string;
  required?: boolean;
  disabled?: boolean;
  readOnly?: boolean;
  invalid?: boolean;
  checked?: boolean;
  autocomplete?: string;
  url?: string;
  valueMin?: string;
  valueMax?: string;
  children?: AccessibilityNode[];
}

/** Schema version for {@link FormSnapshot} payloads. */
export const FORM_SNAPSHOT_SCHEMA_VERSION = 1 as const;
export type FormControlKind = "text" | "email" | "password" | "search" | "number" | "checkbox" | "radio" | "switch" | "selectOne" | "selectMultiple" | "date" | "time" | "dateTimeLocal" | "range" | "file" | "contentEditable" | "combobox" | "listbox" | "submit" | "reset" | "other";
export type FormControlOperation = "setText" | "setChecked" | "selectOne" | "selectMany" | "setFiles" | "clear" | "activate" | "passwordManagerFill";
export type FormValidityFlag = "valueMissing" | "typeMismatch" | "patternMismatch" | "tooLong" | "tooShort" | "rangeUnderflow" | "rangeOverflow" | "stepMismatch" | "badInput" | "customError";
export interface SemanticTargetSegment { role: string; accessibleName: string; ordinal: number | null; }
export interface FormControlTarget { attributes?: Record<string, string>; role: string; accessibleName: string; ordinal?: number | null; framePath?: SemanticTargetSegment[]; shadowPath?: SemanticTargetSegment[]; }
export type FormControlState = { kind: "empty" } | { kind: "text"; value: string } | { kind: "redacted"; present: boolean } | { kind: "checked"; checked: boolean } | { kind: "selection"; values: string[] } | { kind: "files"; count: number; names?: string[] };
export interface FormControlConstraints { required?: boolean; readOnly?: boolean; disabled?: boolean; pattern?: string | null; minLength?: number | null; maxLength?: number | null; min?: string | null; max?: string | null; step?: string | null; multiple?: boolean; accept?: string[]; }
export interface FormControlValidity { willValidate: boolean; valid: boolean; flags?: FormValidityFlag[]; message?: string | null; describedBy?: string[]; }
export interface FormValidationIssue { controlId: string; controlKind: FormControlKind; accessibleName: string | null; target: FormControlTarget | null; validity: FormControlValidity; }
export interface FormOption { value: string; label: string; disabled?: boolean; selected?: boolean; groupLabel?: string | null; }
export interface FormControl { id: string; formId?: string | null; groupId?: string | null; target?: FormControlTarget | null; controlKind: FormControlKind; accessibleName?: string | null; label?: string | null; description?: string | null; placeholder?: string | null; autocomplete?: string | null; state: FormControlState; constraints?: FormControlConstraints; validity: FormControlValidity; options?: FormOption[]; supportedOperations: FormControlOperation[]; }
export interface FormGroup { id: string; label: string | null; description: string | null; controlIds: string[]; }
export interface FormValidity { valid: boolean; invalidControlIds: string[]; }
export interface FormDescriptor { id: string; target: FormControlTarget | null; accessibleName: string | null; description: string | null; groups: FormGroup[]; controls: FormControl[]; submitControlIds: string[]; resetControlIds: string[]; validity: FormValidity; }
export interface FormSnapshot { schemaVersion: typeof FORM_SNAPSHOT_SCHEMA_VERSION; pageId: Id; forms: FormDescriptor[]; unownedControls: FormControl[]; truncated: boolean; pageBusy?: boolean; pageDerived?: true; }
/**
 * The unified mutation vocabulary for form controls. Used both as the
 * `controlAction` primitive's payload and as {@link FillIntent} /
 * {@link CompleteFormField}'s `value` — `activate` is accepted by the type
 * but rejected at runtime for fill and completeForm (control_action only).
 */
export type ControlAction =
  | { kind: "setText"; value: string; /** Defaults to `true` (replace) when omitted. */ clearFirst?: boolean }
  | { kind: "setChecked"; checked: boolean }
  | { kind: "selectOne"; value: string }
  | { kind: "selectMany"; values: string[] }
  | { kind: "setFiles"; paths: string[] }
  | { kind: "clear" }
  | { kind: "activate" }
  | { kind: "passwordManagerFill" }
  /** A configured `[[credentials]]` entry, filled only on its origin. */
  | { kind: "credential"; name: string };
export interface ControlActionCommand { target: FormControlTarget; action: ControlAction; }
export interface RevealedControl { controlKind: FormControlKind; accessibleName?: string; target?: FormControlTarget; }
export interface ControlActionEvidence { operation: FormControlOperation; target: FormControlTarget; state: FormControlState; validity: FormControlValidity; nodeReplaced: boolean; revealedControls?: RevealedControl[]; }
export interface ViewportSize { width: number; height: number; }
export interface GeolocationCoordinates { latitude: number; longitude: number; accuracy?: number | null; }
export type ChallengeType = "recaptchaV2Checkbox" | "recaptchaV3" | "textCaptcha" | "imageGridCaptcha" | "mfaCodeEntry" | "turnstile";
/** What the page showed after a submit, as read by the vision provider. */
export type PageOutcome = "confirmed" | "rejected" | "noMessage";
export interface ChallengeDetectionRegion { x: number; y: number; width: number; height: number; }
export interface ChallengeDetectionHints { target_field_purpose?: string; instruction_text?: string; }
export interface ChallengeDetection { challenge_type: ChallengeType; confidence: number; region?: ChallengeDetectionRegion; blocking: boolean; hints?: ChallengeDetectionHints; }
export interface ClickAndWaitForPopupCommand { selector: string; target?: TargetSpec | null; timeoutMs: number; }
export interface ClickAndWaitForDownloadCommand { selector: string; target?: TargetSpec | null; timeoutMs: number; }
export interface WaitForCommand { condition: WaitCondition; timeoutMs: number; }
export type ScreenshotMode = { kind: "viewport" | "fullPage" } | { kind: "element"; target: TargetSpec } | { kind: "clip"; x: number; y: number; width: number; height: number };
export interface CaptureScreenshotCommand { mode: ScreenshotMode; maxEdge?: number; }
export interface SetFocusEmulationCommand { enabled: boolean; }
export interface SetEmulatedMediaCommand { media: string; features: Record<string, string>; }
export interface EvaluateJavaScriptCommand { expression: string; timeoutMs: number; awaitPromise?: boolean; }
export type PrimitiveCommand =
  | { kind: "navigate"; input: NavigateCommand }
  | { kind: "downloadUrl"; input: DownloadUrlCommand }
  | { kind: "inspect"; input: InspectCommand }
  | { kind: "click"; input: ClickCommand }
  | { kind: "typeText"; input: TypeTextCommand }
  | { kind: "uploadFiles"; input: UploadFilesCommand }
  | { kind: "uploadAndConfirm"; input: UploadAndConfirmCommand }
  | { kind: "openPage"; input: OpenPageCommand }
  | { kind: "listPages"; input: null }
  | { kind: "closePage"; input: ClosePageCommand }
  | { kind: "activatePage"; input: ActivatePageCommand }
  | { kind: "accessibilitySnapshot"; input: AccessibilitySnapshotCommand }
  | { kind: "extractStructured"; input: ExtractStructuredCommand }
  | { kind: "getCookies"; input: GetCookiesCommand }
  | { kind: "setCookies"; input: SetCookiesCommand }
  | { kind: "deleteCookies"; input: DeleteCookiesCommand }
  | { kind: "networkLog"; input: NetworkLogCommand }
  | { kind: "pageHealth"; input: PageHealthCommand }
  | { kind: "emulate"; input: EmulateCommand }
  | { kind: "handleDialog"; input: HandleDialogCommand }
  | { kind: "printToPdf"; input: PrintToPdfCommand }
  | { kind: "clickAndWaitForPopup"; input: ClickAndWaitForPopupCommand }
  | { kind: "clickAndWaitForDownload"; input: ClickAndWaitForDownloadCommand }
  | { kind: "waitFor"; input: WaitForCommand }
  | { kind: "captureScreenshot"; input: CaptureScreenshotCommand }
  | { kind: "setFocusEmulation"; input: SetFocusEmulationCommand }
  | { kind: "setEmulatedMedia"; input: SetEmulatedMediaCommand }
  | { kind: "evaluateJavaScript"; input: EvaluateJavaScriptCommand }
  | { kind: "controlAction"; input: ControlActionCommand }
  | { kind: "pressKey"; input: PressKeyCommand };

export interface IntentHints {
  role?: string | null;
  /**
   * Accessible name of the control, matched exactly. Accepts an
   * `a11y_snapshot` node's `target` verbatim. Equivalent to an exact
   * `nearText`; setting both to different values is refused.
   */
  accessibleName?: string | null;
  /** Attribute values the control carries, as a `form_snapshot` target gives them. */
  attributes?: Record<string, string>;
  nearText?: TextMatch | null;
  ordinal?: number | null;
  framePath?: TargetSpec[];
  shadowPath?: TargetSpec[];
  allowBestMatch?: boolean;
}
export interface LocateIntent { purpose: string; hints?: IntentHints; }
export interface FillIntent { purpose: string; hints?: IntentHints; value: ControlAction; }
export interface CompleteFormField { name: string; purpose: string; hints?: IntentHints; value: ControlAction; }
export interface CompleteFormIntent { purpose: string; fields: CompleteFormField[]; }
/**
 * Submit once and verify. Without `expectedState` the page verifies it: a URL
 * change, the submit control leaving, or other form fields.
 */
export interface SubmitAndVerifyIntent { purpose: string; hints?: IntentHints; expectedState?: WaitForCommand; }
export interface WaitForStateIntent { condition: WaitCondition; timeoutMs: number; }
/**
 * Follow a control and wait for the destination.
 * MCP `intent_follow` accepts exactly one of `expectedState` or `expectedDestination` (both spellings are accepted; both or neither is rejected).
 * This wire command records that wait as `expectedDestination`.
 * For non-boundary follows, `targetWaitMs` caps the wait for the control
 * (0–5000 ms). Zero checks once. Destination verification keeps its own timeout.
 * Set `boundary` when activation may mutate state or trigger a side effect
 * (same meaning as {@link ClickCommand.boundary}).
 */
export interface FollowIntent { purpose: string; hints?: IntentHints; expectedDestination: WaitForCommand; boundary?: boolean; targetWaitMs?: number; }
/**
 * Dismiss an obstruction (overlay, cookie banner, etc.).
 * Always treated as reconciliable; verification (target detached or hidden)
 * is built in — callers do not supply a wait condition.
 */
export interface DismissObstructionIntent { purpose: string; hints?: IntentHints; timeoutMs?: number; }
/**
 * Enter a one-time code on the code step a page shows and, unless `submit` is
 * false, submit it. The code is a credential and is never echoed back.
 */
export interface EnterCodeIntent { code: string; hints?: IntentHints; submit?: boolean; expectedState?: WaitForCommand; }
/** Value to extract: plain text, a named attribute, or `href` shorthand. */
export type ExtractValueKind =
  | { kind: "text" }
  | { kind: "attribute"; attribute: string }
  | { kind: "href" };
/** One named field within an {@link ExtractIntent}; resolved independently of siblings. */
export interface ExtractField { name: string; purpose: string; hints?: IntentHints; value: ExtractValueKind; }
/**
 * Structured extraction intent. Replayable (does not mutate the page).
 * Fields resolve independently: a missing field is reported in that field's
 * extraction evidence rather than failing the whole command.
 */
export interface ExtractIntent { purpose: string; fields: ExtractField[]; }
/** Read-only challenge classification (captchas, verification widgets). Never acts on the page. */
export interface ChallengeRegion { x: number; y: number; width: number; height: number }
export interface DetectChallengeHints { region?: ChallengeRegion; timeoutMs?: number }
export interface DetectChallengeIntent { purpose: string; hints?: DetectChallengeHints }
/**
 * Vision solve loop against a captcha or verification widget. Reconciliable:
 * an interrupted attempt is inspectable, and the runtime never bypasses a
 * challenge — when the loop cannot clear it, surface the page to the operator.
 * Requires `vision:assist` plus the session's `visionAssist` policy.
 */
export interface SolveChallengeHints { region?: ChallengeRegion; timeoutMs?: number }
export interface SolveChallengeIntent { purpose: string; hints?: SolveChallengeHints }
/** Default challenge-solve budget (mirrors the runtime's 30s solve default). */
export const DEFAULT_SOLVE_CHALLENGE_TIMEOUT_MS = 30_000 as const;
/** Default challenge-detection budget (mirrors the runtime's 15s detect default). */
export const DEFAULT_DETECT_CHALLENGE_TIMEOUT_MS = 15_000 as const;
export type IntentCommand =
  | { kind: "locate"; input: LocateIntent }
  | { kind: "fill"; input: FillIntent }
  | { kind: "completeForm"; input: CompleteFormIntent }
  | { kind: "submitAndVerify"; input: SubmitAndVerifyIntent }
  | { kind: "waitForState"; input: WaitForStateIntent }
  | { kind: "follow"; input: FollowIntent }
  | { kind: "dismissObstruction"; input: DismissObstructionIntent }
  | { kind: "enterCode"; input: EnterCodeIntent }
  | { kind: "extract"; input: ExtractIntent }
  | { kind: "detectChallenge"; input: DetectChallengeIntent }
  | { kind: "solveChallenge"; input: SolveChallengeIntent };

/**
 * Nested command wire shape:
 * `{ kind: "intent" | "primitive", input: … }`.
 */
export type RuntimeCommand =
  | { kind: "primitive"; input: PrimitiveCommand }
  | { kind: "intent"; input: IntentCommand };

type GeneratedCommandContract = typeof import("./generated/command-contract.js").COMMAND_CONTRACT;
type Equal<Left, Right> =
  (<Value>() => Value extends Left ? 1 : 2) extends
  (<Value>() => Value extends Right ? 1 : 2) ? true : false;
type RequiredKeys<Value> = Value extends object
  ? { [Key in keyof Value]-?: object extends Pick<Value, Key> ? never : Key }[keyof Value]
  : never;
type CommandKinds<Command> = Command extends { kind: infer Kind extends string } ? Kind : never;
type CommandInput<Command, Kind extends string> =
  Extract<Command, { kind: Kind }> extends { input: infer Input } ? Input : never;
type ContractGroup = Record<string, { fields: readonly string[]; required: readonly string[] }>;
type VariantsMatch<Command, Contract extends ContractGroup> = {
  [Kind in keyof Contract]: Kind extends string
    ? Equal<Extract<keyof CommandInput<Command, Kind>, string>, Contract[Kind]["fields"][number]> extends true
      ? Equal<Extract<RequiredKeys<CommandInput<Command, Kind>>, string>, Contract[Kind]["required"][number]>
      : false
    : false;
}[keyof Contract] extends true ? true : false;
type ContractMatches<Command, Contract extends ContractGroup> =
  Equal<CommandKinds<Command>, Extract<keyof Contract, string>> extends true
    ? VariantsMatch<Command, Contract>
    : false;
type Assert<Condition extends true> = Condition;
type PrimitiveCommandContract = Assert<ContractMatches<PrimitiveCommand, GeneratedCommandContract["primitive"]>>;
type IntentCommandContract = Assert<ContractMatches<IntentCommand, GeneratedCommandContract["intent"]>>;

/** Envelope submitted to `POST /v1/commands`. */
export interface CommandEnvelope { schemaVersion: number; commandId: Id; workflowId: Id; attemptId: Id; sessionId: Id; pageId: Id | null; deadline: string; command: RuntimeCommand; }

export type CommandClass = "replayable" | "reconciliable" | "boundary";
export type CheckpointInvariant = { kind: "url"; value: string } | { kind: "title"; value: string } | { kind: "text"; selector: string; value: string };
export type ContextObservedAt = { kind: "generation"; generation: number } | { kind: "persisted" };
export type ContextAnswerSource = "observed" | "vision-promoted" | "semantic";
export interface ContextAnswer { target: AccessibilityTarget; confidence: number; observedAt: ContextObservedAt; source?: ContextAnswerSource; pageDerived?: true; }
export interface ContextNeighborStats { successCount: number; failureCount: number; lastVerifiedDay?: number; source?: ContextAnswerSource; }
export interface ContextNeighborControl { role: string; accessibleName: string; ordinal?: number; intents: Record<string, ContextNeighborStats>; }
export interface ContextNeighbors { answer: ContextAnswer; form: string; pagePattern: string; controls: ContextNeighborControl[]; }
export interface ContextSiteView { siteKey: string; pages: Record<string, Record<string, ContextNeighborControl[]>>; }
export type ContextAskResponse = { answer: ContextAnswer; hit: true; pageDerived?: true } | { answer: null; hit: false; reason: "notRemembered"; nextStep: "a11y_snapshot"; pageDerived?: true };
export type ContextNeighborsResponse = { neighbors: ContextNeighbors; hit: true; pageDerived?: true } | { neighbors: null; hit: false; reason: "notRemembered"; nextStep: "a11y_snapshot"; pageDerived?: true };
export interface ContextSiteResponse { site: ContextSiteView | null; pageDerived?: true; }
export interface WorkflowCheckpoint { schemaVersion: number; checkpointId: Id; workflowId: Id; attemptId: Id; sessionId: Id; pageId: Id; restartUrl: string; currentUrl: string; cursor: Id | null; boundaryCommandId: Id | null; recoveryClass: CommandClass; invariants: CheckpointInvariant[]; replayableInputs: string[]; evidence: Evidence[]; recoveryHistory: RecoveryRecord[]; recoveryReceipts: unknown[]; createdAt: string; }
export interface RecoveryRecord { recordedAt: string; decision: RecoveryDecision; }
export interface RecoveryStatus { workflowId: Id; checkpoint: WorkflowCheckpoint; receipts: unknown[]; }
export type RecoveryDecision =
  | { status: "resumed"; checkpointId: Id; attemptId: Id; evidence: Evidence[] }
  | { status: "needsReconciliation"; checkpointId: Id; attemptId: Id; reason: string; evidence: Evidence[] }
  | { status: "restarted"; checkpointId: Id; lineage: { workflowId: Id; abandonedAttemptId: Id; attemptId: Id; reason: string }; evidence: Evidence[] };
/**
 * A checkpoint plus the command ids whose evidence the runtime already
 * recorded. The runtime resolves each id against its own journal; a caller
 * cannot hand in evidence for work it did not perform, and an id with no
 * terminal journal record fails the checkpoint. Same contract as the MCP
 * `checkpoint_save` tool.
 */
export interface CheckpointRequest { checkpoint: WorkflowCheckpoint; evidenceRefs?: Id[]; }

/** Single event from `GET /v1/events`. */
export interface InterfaceEvent { cursor: number; kind: string; payload: unknown; }
/** Successful events batch body. */
export interface EventBatch { events: InterfaceEvent[]; latestAvailable: number; }
export type EventGapReason = "historyLost" | "invalidLimit" | "invalidCursor";
/** Cursor gap details when event history cannot resume from the requested cursor. */
export interface EventGap { reason: EventGapReason; earliestAvailable: number; }
/** HTTP `409` body for an event cursor gap. */
export interface EventGapEnvelope { error: InterfaceError; gap: EventGap; }

/** Reference returned by the runtime for a stored artifact. */
export interface ArtifactReference { referenceId: Id; artifactId: string; sha256: string; bytes: number; mediaType: string; }
/** Per-request options shared by client methods. */
export interface RequestOptions {
  /** AbortSignal cancelled by the caller. */
  signal?: AbortSignal;
  /** Absolute deadline; combined with `timeoutMs` as the earlier of the two. */
  deadline?: Date | string;
  /** Relative timeout in milliseconds (default 30_000 when neither deadline nor timeout is set). */
  timeoutMs?: number;
  /** Value for `x-correlation-id` (generated UUID when omitted). */
  correlationId?: Id;
  /** Value for `idempotency-key` when the operation supports it. */
  idempotencyKey?: string;
}
/** Options for {@link BrowserRuntimeClient.formSnapshot}. */
export interface FormSnapshotOptions extends RequestOptions {
  /** Cap on returned controls (1–512). */
  maxControls?: number;
}
/** Options for {@link BrowserRuntimeClient.events}. */
export interface EventOptions extends RequestOptions {
  /** Batch size: safe integer from 1 through 256 (default 100). */
  limit?: number;
  /** Transport-only retries for GET: safe integer from 0 through 10 (default 2). */
  maxTransportRetries?: number;
  /** Delay between transport retries: safe integer from 0 through 60_000 ms (default 50). */
  retryDelayMs?: number;
}

export type SessionConnectionState = "connected" | "disconnected" | "unknown";
export type SessionFeatureUnavailableReason = "unsupportedByEngine" | "missingCapability" | "policyDisabled" | "storageUnavailable" | "workerUnavailable" | "connectionUnknown" | "disconnected" | "metadataUnavailable";
export interface SessionFeatureAvailability {
  name: string; supported: boolean | null; available: boolean;
  reason: SessionFeatureUnavailableReason | null;
  requiredCapabilities: string[]; policyRequirement: string | null;
}
/** Passive discovery; dispatch still authorizes every operation. */
export interface SessionCapabilities {
  schemaVersion: 1; sessionId: Id; observedAt: string; engine: string | null;
  connection: SessionConnectionState; features: SessionFeatureAvailability[];
}
