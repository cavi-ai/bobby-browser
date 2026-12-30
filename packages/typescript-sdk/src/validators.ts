import type { SessionCapabilities } from "./contracts.js";
/**
 * Strict structural validators for `/v1` JSON responses.
 *
 * Used by {@link BrowserRuntimeClient} to reject unexpected shapes before
 * they reach application code.
 */
import type {
  AccessibilityTarget,
  RecoveryStatus,
  CandidateEvidence,
  Capability,
  ClickModifier,
  CommandError,
  CommandErrorCode,
  CommandOutcome,
  ContextAnswer,
  ContextAskResponse,
  ContextNeighborControl,
  ContextNeighborsResponse,
  ContextSiteResponse,
  EventBatch,
  EventGap,
  Evidence,
  ExecutionRecord,
  FocusedControl,
  FormControl,
  FormControlTarget,
  FormControlValidity,
  FormDescriptor,
  FormSnapshot,
  FormValidationIssue,
  InterfaceEvent,
  IssuedPrincipal,
  IssuePrincipalRequest,
  JsonValue,
  JobResolutionRequest,
  JobResolutionReceipt,
  StorageIntegrityIssue,
  LostSession,
  JobResult,
  JobStatusResponse,
  JobSubmitResponse,
  SubmitJobRequest,
  NetworkResourceType,
  PageEvidence,
  PageState,
  ProviderHealthSnapshot,
  RecoveryDecision,
  SessionState,
  RuntimeInfo,
  TargetFingerprint,
  TargetSpec,
  TextMatch,
  WaitCondition,
  WorkflowCheckpoint,
} from "./contracts.js";

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function hasExactKeys(value: unknown, required: readonly string[], optional: readonly string[] = []): value is Record<string, unknown> {
  if (!isRecord(value)) return false;
  const allowed = new Set([...required, ...optional]);
  return required.every((key) => Object.hasOwn(value, key)) && Object.keys(value).every((key) => allowed.has(key));
}

function isString(value: unknown): value is string { return typeof value === "string"; }
function isNullableString(value: unknown): value is string | null { return value === null || isString(value); }
function isStringArray(value: unknown): value is string[] { return Array.isArray(value) && value.every(isString); }
function isSafeUnsigned(value: unknown, maximum = Number.MAX_SAFE_INTEGER): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0 && value <= maximum;
}
function isSafeSigned(value: unknown, minimum: number, maximum: number): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= minimum && value <= maximum;
}
function optional<T>(record: Record<string, unknown>, key: string, valid: (value: unknown) => value is T): boolean {
  return !(key in record) || valid(record[key]);
}

export function isUuid(value: unknown): value is string {
  return typeof value === "string" && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(value);
}

export function isIsoTimestamp(value: unknown): value is string {
  if (typeof value !== "string") return false;
  const match = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(?:\.\d{1,9})?(?:Z|([+-])(\d{2}):(\d{2}))$/.exec(value);
  if (!match) return false;
  const year = Number(match[1]);
  const month = Number(match[2]);
  const day = Number(match[3]);
  const hour = Number(match[4]);
  const minute = Number(match[5]);
  const second = Number(match[6]);
  const offsetHour = match[8] === undefined ? 0 : Number(match[8]);
  const offsetMinute = match[9] === undefined ? 0 : Number(match[9]);
  const leap = year % 4 === 0 && (year % 100 !== 0 || year % 400 === 0);
  const days = [31, leap ? 29 : 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
  return month >= 1 && month <= 12
    && day >= 1 && day <= days[month - 1]!
    && hour <= 23 && minute <= 59 && second <= 59
    && offsetHour <= 23 && offsetMinute <= 59
    && Number.isFinite(Date.parse(value));
}

export function isLowerSha256(value: unknown): value is string {
  return typeof value === "string" && /^[0-9a-f]{64}$/.test(value);
}

const utf8 = new TextEncoder();
const boundedText = (value: unknown, max: number, allowEmpty = false): value is string => typeof value === "string" && (allowEmpty || value.length > 0) && utf8.encode(value).length <= max && !/[\u0000-\u001f\u007f]/.test(value);
const nullableBoundedText = (value: unknown, max: number): value is string | null => value === null || boundedText(value, max);
const oneOf = <T extends string>(value: unknown, values: readonly T[]): value is T => typeof value === "string" && values.includes(value as T);
const unique = (values: readonly unknown[]): boolean => new Set(values).size === values.length;

const CONTROL_KINDS = ["text", "email", "password", "search", "number", "checkbox", "radio", "switch", "selectOne", "selectMultiple", "date", "time", "dateTimeLocal", "range", "file", "contentEditable", "combobox", "listbox", "submit", "reset", "other"] as const;
const OPERATIONS = ["setText", "setChecked", "selectOne", "selectMany", "setFiles", "clear", "activate", "passwordManagerFill"] as const;
const VALIDITY_FLAGS = ["valueMissing", "typeMismatch", "patternMismatch", "tooLong", "tooShort", "rangeUnderflow", "rangeOverflow", "stepMismatch", "badInput", "customError"] as const;
const COMMAND_ERROR_CODES = ["invalidRequest", "notFound", "deadlineExceeded", "browserLaunchFailed", "browserCommandFailed", "verificationFailed", "journalFailed", "resourceExhausted", "policyDenied", "internal", "targetNotFound", "targetAmbiguous", "frameNotFound", "shadowRootUnavailable", "targetDetached", "targetObscured", "targetOutOfBounds", "waitConditionTimedOut", "screenshotCaptureFailed", "networkPolicyDenied", "httpResponseTooLarge", "httpTransferFailed", "httpStateConflict", "httpEquivalenceUnproven", "intentCompileFailed", "intentActionMismatch", "obstructionSuspected", "visionAssistDenied", "visionAssistFailed", "expectedStatePreSatisfied", "boundaryAlreadyExecuted", "verificationCodeRequired", "verificationLinkRequired", "confirmedOutsideExpectedState"] as const;

function isCommandErrorCode(value: unknown): value is CommandErrorCode {
  return oneOf(value, COMMAND_ERROR_CODES);
}

function isFormControlValidity(value: unknown): value is FormControlValidity {
  return hasExactKeys(value, ["willValidate", "valid"], ["flags", "message", "describedBy"])
    && typeof value.willValidate === "boolean"
    && typeof value.valid === "boolean"
    && optional(value, "flags", (flags): flags is string[] => Array.isArray(flags) && flags.length <= 10 && flags.every((flag) => oneOf(flag, VALIDITY_FLAGS)) && unique(flags) && (!value.valid || flags.length === 0))
    && (value.message === undefined || value.message === null || boundedText(value.message, 1024))
    && optional(value, "describedBy", (items): items is string[] => Array.isArray(items) && items.length <= 512 && items.every((item) => boundedText(item, 2048)));
}

function isTargetSegment(value: unknown): boolean {
  return hasExactKeys(value, ["role", "accessibleName", "ordinal"]) && boundedText(value.role, 128) && boundedText(value.accessibleName, 2048) && (value.ordinal === null || isSafeUnsigned(value.ordinal, 2047));
}
function isFormControlTarget(value: unknown): value is FormControlTarget {
  return hasExactKeys(value, ["role", "accessibleName"], ["attributes", "ordinal", "framePath", "shadowPath"]) && (value.attributes === undefined || (isRecord(value.attributes) && Object.keys(value.attributes).length <= 32 && Object.entries(value.attributes).every(([name, entry]) => boundedText(name, 128) && boundedText(entry, 2048, true)))) && boundedText(value.role, 128) && boundedText(value.accessibleName, 2048, isRecord(value.attributes) && value.attributes.type === "file") && (value.ordinal === undefined || value.ordinal === null || isSafeUnsigned(value.ordinal, 2047)) && (value.framePath === undefined || (Array.isArray(value.framePath) && value.framePath.length <= 8 && value.framePath.every(isTargetSegment))) && (value.shadowPath === undefined || (Array.isArray(value.shadowPath) && value.shadowPath.length <= 8 && value.shadowPath.every(isTargetSegment)));
}
function isClickModifiers(value: unknown): value is ClickModifier[] {
  return Array.isArray(value) && value.every((modifier) => oneOf(modifier, ["shift", "ctrl", "alt", "meta"] as const));
}
function isFocusedControl(value: unknown): value is FocusedControl {
  return hasExactKeys(value, ["tag"], ["role", "name"]) && isString(value.tag) && optional(value, "role", isString) && optional(value, "name", isString);
}
function isControlActionEvidence(value: unknown): boolean {
  if (!hasExactKeys(value, ["operation", "target", "state", "validity", "nodeReplaced"], ["revealedControls"]) || !oneOf(value.operation, OPERATIONS) || !isFormControlTarget(value.target) || typeof value.nodeReplaced !== "boolean" || !isRecord(value.state) || !isFormControlValidity(value.validity)) return false;
  const state = value.state;
  const stateValid = state.kind === "empty" ? hasExactKeys(state, ["kind"]) : state.kind === "text" ? hasExactKeys(state, ["kind", "value"]) && boundedText(state.value, 4096, true) : state.kind === "redacted" ? hasExactKeys(state, ["kind", "present"]) && typeof state.present === "boolean" : state.kind === "checked" ? hasExactKeys(state, ["kind", "checked"]) && typeof state.checked === "boolean" : state.kind === "selection" ? hasExactKeys(state, ["kind", "values"]) && Array.isArray(state.values) && state.values.length <= 512 && state.values.every((v) => boundedText(v, 4096, true)) : state.kind === "files" && hasExactKeys(state, ["kind", "count"], ["names"]) && isSafeUnsigned(state.count, 512) && (state.names === undefined || (Array.isArray(state.names) && state.names.length <= 512 && state.names.every((v) => boundedText(v, 4096, true))));
  return stateValid && optional(value, "revealedControls", (controls): controls is unknown[] => Array.isArray(controls) && controls.length <= 512 && controls.every((control) => hasExactKeys(control, ["controlKind"], ["accessibleName", "target"]) && oneOf(control.controlKind, CONTROL_KINDS) && optional(control, "accessibleName", (name): name is string => boundedText(name, 2048)) && optional(control, "target", isFormControlTarget)));
}

function isFormValidationIssue(value: unknown): value is FormValidationIssue {
  return hasExactKeys(value, ["controlId", "controlKind", "accessibleName", "target", "validity"])
    && boundedText(value.controlId, 128)
    && oneOf(value.controlKind, CONTROL_KINDS)
    && nullableBoundedText(value.accessibleName, 2048)
    && (value.target === null || isFormControlTarget(value.target))
    && isFormControlValidity(value.validity);
}
function isFormControl(value: unknown): value is FormControl {
  // Optional keys mirror the runtime's slim serialization: default-value
  // fields (null placeholder, empty options, constraints with nothing to
  // say, a label identical to accessibleName) are omitted on the wire.
  if (!hasExactKeys(value, ["id", "controlKind", "state", "validity", "supportedOperations"], ["formId", "groupId", "target", "accessibleName", "label", "description", "placeholder", "autocomplete", "constraints", "options"]) || !boundedText(value.id, 128) || !(value.formId === undefined || value.formId === null || boundedText(value.formId, 128)) || !(value.groupId === undefined || value.groupId === null || boundedText(value.groupId, 128)) || !(value.target === undefined || value.target === null || isFormControlTarget(value.target)) || !oneOf(value.controlKind, CONTROL_KINDS) || !nullableBoundedText(value.accessibleName ?? null, 2048) || !nullableBoundedText(value.label ?? null, 2048) || !nullableBoundedText(value.description ?? null, 2048) || !nullableBoundedText(value.placeholder ?? null, 2048) || !nullableBoundedText(value.autocomplete ?? null, 2048)) return false;
  const state = value.state;
  if (!isRecord(state)) return false;
  const stateValid = state.kind === "empty" ? hasExactKeys(state, ["kind"]) : state.kind === "text" ? hasExactKeys(state, ["kind", "value"]) && value.controlKind !== "password" && boundedText(state.value, 4096, true) : state.kind === "redacted" ? hasExactKeys(state, ["kind", "present"]) && typeof state.present === "boolean" : state.kind === "checked" ? hasExactKeys(state, ["kind", "checked"]) && typeof state.checked === "boolean" : state.kind === "selection" ? hasExactKeys(state, ["kind", "values"]) && Array.isArray(state.values) && state.values.length <= 512 && state.values.every((v) => boundedText(v, 4096, true)) : state.kind === "files" && hasExactKeys(state, ["kind", "count"], ["names"]) && isSafeUnsigned(state.count, 512) && (state.names === undefined || (Array.isArray(state.names) && state.names.length <= 512 && state.names.every((v) => boundedText(v, 4096, true))));
  const c = value.constraints ?? {};
  const constraintsValid = hasExactKeys(c, [], ["required", "readOnly", "disabled", "pattern", "minLength", "maxLength", "min", "max", "step", "multiple", "accept"]) && (c.required === undefined || typeof c.required === "boolean") && (c.readOnly === undefined || typeof c.readOnly === "boolean") && (c.disabled === undefined || typeof c.disabled === "boolean") && (c.pattern === undefined || nullableBoundedText(c.pattern, 2048)) && (c.minLength === undefined || c.minLength === null || isSafeUnsigned(c.minLength, 4_294_967_295)) && (c.maxLength === undefined || c.maxLength === null || isSafeUnsigned(c.maxLength, 4_294_967_295)) && !((typeof c.minLength === "number") && (typeof c.maxLength === "number") && c.minLength > c.maxLength) && (c.min === undefined || nullableBoundedText(c.min, 4096)) && (c.max === undefined || nullableBoundedText(c.max, 4096)) && (c.step === undefined || nullableBoundedText(c.step, 4096)) && (c.multiple === undefined || typeof c.multiple === "boolean") && (c.accept === undefined || (Array.isArray(c.accept) && c.accept.length <= 128 && c.accept.every((v) => boundedText(v, 2048))));
  const validity = value.validity;
  const validityValid = isFormControlValidity(validity);
  const optionsValid = value.options === undefined || (Array.isArray(value.options) && value.options.length <= 512 && value.options.every((option) => hasExactKeys(option, ["value", "label"], ["disabled", "selected", "groupLabel"]) && boundedText(option.value, 4096, true) && boundedText(option.label, 2048, true) && (option.disabled === undefined || typeof option.disabled === "boolean") && (option.selected === undefined || typeof option.selected === "boolean") && (option.groupLabel === undefined || nullableBoundedText(option.groupLabel, 2048))));
  return stateValid && constraintsValid && validityValid && optionsValid && Array.isArray(value.supportedOperations) && value.supportedOperations.every((v) => oneOf(v, OPERATIONS)) && unique(value.supportedOperations);
}
function isFormDescriptor(value: unknown, globalIds: Set<string>): value is FormDescriptor {
  if (!hasExactKeys(value, ["id", "target", "accessibleName", "description", "groups", "controls", "submitControlIds", "resetControlIds", "validity"]) || !boundedText(value.id, 128) || !(value.target === null || isFormControlTarget(value.target)) || !nullableBoundedText(value.accessibleName, 2048) || !nullableBoundedText(value.description, 2048) || !Array.isArray(value.groups) || value.groups.length > 128 || !Array.isArray(value.controls) || value.controls.length > 512 || !value.controls.every(isFormControl)) return false;
  const formGroups = value.groups;
  const controls = new Map<string, FormControl>();
  for (const control of value.controls) { if ((control.formId ?? null) !== value.id || controls.has(control.id) || globalIds.has(control.id)) return false; controls.set(control.id, control); globalIds.add(control.id); }
  const groups = new Set<string>();
  for (const group of formGroups) { if (!hasExactKeys(group, ["id", "label", "description", "controlIds"]) || !boundedText(group.id, 128) || groups.has(group.id) || !nullableBoundedText(group.label, 2048) || !nullableBoundedText(group.description, 2048) || !Array.isArray(group.controlIds) || group.controlIds.length > 512 || group.controlIds.some((id) => !boundedText(id, 128) || controls.get(id)?.groupId !== group.id)) return false; groups.add(group.id); }
  if ([...controls.values()].some((control) => (control.groupId ?? null) !== null && (!groups.has(control.groupId as string) || !formGroups.some((group) => isRecord(group) && group.id === control.groupId && Array.isArray(group.controlIds) && group.controlIds.includes(control.id))))) return false;
  if (!Array.isArray(value.submitControlIds) || value.submitControlIds.length > 512 || !unique(value.submitControlIds) || value.submitControlIds.some((id) => controls.get(id)?.controlKind !== "submit") || !Array.isArray(value.resetControlIds) || value.resetControlIds.length > 512 || !unique(value.resetControlIds) || value.resetControlIds.some((id) => controls.get(id)?.controlKind !== "reset")) return false;
  return hasExactKeys(value.validity, ["valid", "invalidControlIds"]) && typeof value.validity.valid === "boolean" && Array.isArray(value.validity.invalidControlIds) && value.validity.invalidControlIds.length <= 512 && unique(value.validity.invalidControlIds) && value.validity.invalidControlIds.every((id) => controls.has(id));
}
export function isFormSnapshot(value: unknown): value is FormSnapshot {
  if (!hasExactKeys(value, ["schemaVersion", "pageId", "forms", "unownedControls", "truncated"], ["pageDerived", "pageBusy"]) || (value.pageDerived !== undefined && value.pageDerived !== true) || (value.pageBusy !== undefined && typeof value.pageBusy !== "boolean") || value.schemaVersion !== 1 || !isUuid(value.pageId) || !Array.isArray(value.forms) || value.forms.length > 64 || !Array.isArray(value.unownedControls) || typeof value.truncated !== "boolean") return false;
  const ids = new Set<string>(); const formIds = new Set<string>();
  for (const form of value.forms) { if (!isRecord(form) || typeof form.id !== "string" || formIds.has(form.id) || !isFormDescriptor(form, ids)) return false; formIds.add(form.id); }
  if (value.unownedControls.length + [...value.forms].reduce((n, form) => n + (isRecord(form) && Array.isArray(form.controls) ? form.controls.length : 0), 0) > 512) return false;
  return value.unownedControls.every((control) => isFormControl(control) && control.formId === null && control.groupId === null && !ids.has(control.id) && (ids.add(control.id), true));
}

function isStringMap(value: unknown): value is Record<string, string> {
  return isRecord(value) && Object.values(value).every(isString);
}

function isJsonValue(value: unknown, depth = 0): value is JsonValue {
  if (value === null || typeof value === "string" || typeof value === "boolean") return true;
  if (typeof value === "number") return Number.isFinite(value);
  if (depth >= 64) return false;
  if (Array.isArray(value)) return value.every((item) => isJsonValue(item, depth + 1));
  return isRecord(value) && Object.values(value).every((item) => isJsonValue(item, depth + 1));
}

const JOB_PRIORITIES = ["low", "normal", "high", "critical"] as const;
const JOB_STATUSES = ["pending", "running", "completed", "failed", "cancelled", "reconciliationRequired", "resolved"] as const;

export function isJobId(value: unknown): value is string {
  return typeof value === "string" && value.startsWith("job_") && isUuid(value.slice(4));
}

export function isSubmitJobRequest(value: unknown): value is SubmitJobRequest {
  return hasExactKeys(value, ["name"], ["payload", "priority", "maxRetries", "timeoutMs"])
    && typeof value.name === "string"
    && value.name.trim().length > 0
    && optional(value, "payload", isJsonValue)
    && optional(value, "priority", (priority): priority is SubmitJobRequest["priority"] => oneOf(priority, JOB_PRIORITIES))
    && optional(value, "maxRetries", (retries): retries is number => isSafeUnsigned(retries, 4_294_967_295))
    && optional(value, "timeoutMs", (timeout): timeout is number => isSafeUnsigned(timeout));
}

export function isJobSubmitResponse(value: unknown): value is JobSubmitResponse {
  return hasExactKeys(value, ["jobId", "status"])
    && isJobId(value.jobId)
    && oneOf(value.status, JOB_STATUSES);
}

function isJobResult(value: unknown): value is JobResult {
  return hasExactKeys(value, ["jobId", "success", "output", "error", "completedAt"])
    && isJobId(value.jobId)
    && typeof value.success === "boolean"
    && isJsonValue(value.output)
    && (value.error === null || isString(value.error))
    && isIsoTimestamp(value.completedAt);
}

export function isJobResolutionRequest(value: unknown): value is JobResolutionRequest {
  return hasExactKeys(value, ["decision", "evidenceSha256"])
    && (value.decision === "effectObserved" || value.decision === "effectAbsent")
    && typeof value.evidenceSha256 === "string" && /^[0-9a-f]{64}$/.test(value.evidenceSha256);
}
export function isJobResolutionReceipt(value: unknown): value is JobResolutionReceipt {
  return hasExactKeys(value, ["decision", "evidenceSha256", "jobId", "actor", "resolvedAt", "provenance"])
    && isJobResolutionRequest({ decision: value.decision, evidenceSha256: value.evidenceSha256 })
    && isJobId(value.jobId) && isUuid(value.actor)
    && isIsoTimestamp(value.resolvedAt) && value.provenance === "operatorAttested";
}

const CAPABILITIES: Record<Capability, true> = {
  "session:read": true, "session:write": true, "page:read": true, "page:write": true, "context:read": true,
  "browser:mutate": true, "network:egress": true, "file:upload": true, "file:download": true,
  "javascript:evaluate": true, "intent:execute": true, "vision:assist": true, "recovery:read": true, "recovery:write": true,
  "artifact:read": true, "artifact:capture": true, "job:submit": true, "job:read": true, "job:cancel": true,
  "authority:admin": true, "browser:fingerprint": true, "browser:humanize": true,
};

/** Type guard for {@link Capability} values. */
export function isCapability(value: unknown): value is Capability {
  return isString(value) && Object.hasOwn(CAPABILITIES, value);
}

function hasPrincipalFields(value: Record<string, unknown>): boolean {
  return isUuid(value.principalId)
    && Array.isArray(value.capabilities) && value.capabilities.length > 0
    && value.capabilities.every(isCapability)
    && isIsoTimestamp(value.expiresAt);
}

export function isIssuePrincipalRequest(value: unknown): value is IssuePrincipalRequest {
  return hasExactKeys(value, ["principalId", "capabilities", "expiresAt"]) && hasPrincipalFields(value);
}

export function isIssuedPrincipal(value: unknown): value is IssuedPrincipal {
  return hasExactKeys(value, ["bearer", "principalId", "capabilities", "expiresAt"])
    && isString(value.bearer) && value.bearer.length > 0
    && hasPrincipalFields(value);
}

export function isJobStatusResponse(value: unknown): value is JobStatusResponse {
  if (!hasExactKeys(value, ["id", "name", "priority", "status", "payload", "createdAt", "startedAt", "completedAt", "retryCount", "maxRetries", "result", "error", "timeoutMs", "correlationId"], ["resolution"])
    || !isJobId(value.id)
    || typeof value.name !== "string" || value.name.trim().length === 0
    || !oneOf(value.priority, JOB_PRIORITIES)
    || !oneOf(value.status, JOB_STATUSES)
    || !isJsonValue(value.payload)
    || !isIsoTimestamp(value.createdAt)
    || !(value.startedAt === null || isIsoTimestamp(value.startedAt))
    || !(value.completedAt === null || isIsoTimestamp(value.completedAt))
    || !isSafeUnsigned(value.retryCount, 4_294_967_295)
    || !isSafeUnsigned(value.maxRetries, 4_294_967_295)
    || value.retryCount > value.maxRetries
    || !(value.result === null || isJobResult(value.result))
    || !(value.error === null || (isString(value.error) && value.error.length > 0))
    || !(value.timeoutMs === null || isSafeUnsigned(value.timeoutMs))
    || !(value.correlationId === null || isUuid(value.correlationId))) return false;

  if (value.result !== null && value.result.jobId !== value.id) return false;
  if (value.resolution !== undefined && (!isJobResolutionReceipt(value.resolution) || value.status !== "resolved" || value.resolution.jobId !== value.id || value.resolution.resolvedAt !== value.completedAt)) return false;
  if (value.status === "resolved") return value.completedAt !== null && value.result === null && value.error === null && isJobResolutionReceipt(value.resolution);
  if (value.status === "pending") return value.startedAt === null && value.completedAt === null && value.result === null && value.error === null;
  if (value.status === "running") return value.startedAt !== null && value.completedAt === null && value.result === null && value.error === null;
  if (value.status === "completed") return value.startedAt !== null && value.completedAt !== null && value.result !== null && value.result.success && value.result.error === null && value.error === null;
  if (value.status === "failed") return value.startedAt !== null && value.completedAt !== null && (value.result === null || (!value.result.success && value.result.error !== null && value.result.error.length > 0)) && value.error !== null;
  if (value.status === "reconciliationRequired") return value.completedAt === null && value.result === null && value.error !== null;
  return value.completedAt !== null && value.result === null && value.error === null;
}

export function isProviderHealthSnapshot(value: unknown): value is ProviderHealthSnapshot {
  return hasExactKeys(value, ["providerMode", "status", "successes", "failures", "consecutiveFailures", "budgetViolations", "failureThreshold"], ["lastLatencyMs", "latencyBudgetMs"])
    && isString(value.providerMode)
    && (value.status === "healthy" || value.status === "degraded" || value.status === "unhealthy")
    && isSafeUnsigned(value.successes)
    && isSafeUnsigned(value.failures)
    && isSafeUnsigned(value.consecutiveFailures)
    && isSafeUnsigned(value.budgetViolations)
    && isSafeUnsigned(value.failureThreshold)
    && optional(value, "lastLatencyMs", isSafeUnsigned)
    && optional(value, "latencyBudgetMs", isSafeUnsigned);
}

export function isStorageIntegrityIssue(value: unknown): value is StorageIntegrityIssue {
  return hasExactKeys(value, ["store", "reason"])
    && oneOf(value.store, ["commandIdempotency", "lifecycleIdempotency", "jobIdempotency", "jobJournal"])
    && oneOf(value.reason, ["unreadableLedger", "duplicateLedgerKey", "ledgerCapacityExceeded", "unreadableJobHistory"]);
}

export function isLostSession(value: unknown): value is LostSession {
  return hasExactKeys(value, ["sessionId", "pageIds"])
    && isString(value.sessionId)
    && isStringArray(value.pageIds);
}

export function isRuntimeInfo(value: unknown): value is RuntimeInfo {
  return hasExactKeys(value, ["version", "capabilities", "active_sessions", "queued_jobs", "uptime_ms"], ["engineScope", "visionProposeBudgetMs", "operationalMetrics", "providerHealth", "storageIntegrity", "lostSessions"])
    && optional(value, "engineScope", (engine): engine is "chromium" | "firefox" | "webKit" => oneOf(engine, ["chromium", "firefox", "webKit"]))
    && optional(value, "storageIntegrity", (issues): issues is StorageIntegrityIssue[] => Array.isArray(issues) && issues.length <= 4 && issues.every(isStorageIntegrityIssue))
    && optional(value, "lostSessions", (sessions): sessions is LostSession[] => Array.isArray(sessions) && sessions.every(isLostSession))
    && isString(value.version)
    && isStringArray(value.capabilities)
    && isSafeUnsigned(value.active_sessions)
    && isSafeUnsigned(value.queued_jobs)
    && isSafeUnsigned(value.uptime_ms)
    && optional(value, "visionProposeBudgetMs", isSafeUnsigned)
    && optional(value, "operationalMetrics", isRecord)
    && optional(value, "providerHealth", (health): health is ProviderHealthSnapshot[] => Array.isArray(health) && health.every(isProviderHealthSnapshot));
}

function isSessionExecutionPolicy(value: unknown): value is SessionState["execution_policy"] {
  return hasExactKeys(value, ["javascriptEvaluation", "visionAssist", "fingerprint", "humanize", "passwordManager"], ["extensionWindows", "visionNode", "engine", "headless", "pageErrors"])
    && typeof value.javascriptEvaluation === "boolean"
    && typeof value.visionAssist === "boolean"
    && typeof value.fingerprint === "boolean"
    && typeof value.humanize === "boolean"
    && typeof value.passwordManager === "boolean"
    && optional(value, "extensionWindows", (flag): flag is boolean => typeof flag === "boolean")
    && optional(value, "visionNode", (node): node is string => boundedText(node, 128))
    && optional(value, "engine", (engine): engine is "chromium" | "firefox" => engine === "chromium" || engine === "firefox")
    && optional(value, "headless", (flag): flag is boolean => typeof flag === "boolean")
    && optional(value, "pageErrors", (flag): flag is boolean => typeof flag === "boolean");
}

export function isSessionState(value: unknown): value is SessionState {
  return hasExactKeys(value, ["id", "profile", "proxy", "page_ids", "created_at", "last_used_at", "execution_policy"])
    && isUuid(value.id)
    && isString(value.profile)
    && isNullableString(value.proxy)
    && Array.isArray(value.page_ids) && value.page_ids.every(isUuid)
    && isIsoTimestamp(value.created_at)
    && isIsoTimestamp(value.last_used_at)
    && isSessionExecutionPolicy(value.execution_policy);
}

export function isSessionStateList(value: unknown): value is SessionState[] {
  return Array.isArray(value) && value.every(isSessionState);
}

export function isPageState(value: unknown): value is PageState {
  return hasExactKeys(value, ["id", "session_id", "url", "mode", "ready_state", "pending_requests"])
    && isUuid(value.id)
    && isUuid(value.session_id)
    && isNullableString(value.url)
    && (value.mode === "Document" || value.mode === "Interactive" || value.mode === "Render")
    && isString(value.ready_state)
    && isSafeUnsigned(value.pending_requests);
}

export function isContextAnswer(value: unknown): value is ContextAnswer {
  if (!hasExactKeys(value, ["target", "confidence", "observedAt"], ["source", "pageDerived"]) || (value.pageDerived !== undefined && value.pageDerived !== true) || !isAccessibilityTarget(value.target) || typeof value.confidence !== "number" || !Number.isFinite(value.confidence) || value.confidence < 0 || value.confidence > 1 || !isRecord(value.observedAt)) return false;
  const observedAt = value.observedAt;
  const validObservedAt = observedAt.kind === "generation"
    ? hasExactKeys(observedAt, ["kind", "generation"]) && isSafeUnsigned(observedAt.generation)
    : observedAt.kind === "persisted" && hasExactKeys(observedAt, ["kind"]);
  return validObservedAt && (value.source === undefined || value.source === "observed" || value.source === "vision-promoted" || value.source === "semantic");
}

function isContextNeighborControl(value: unknown): value is ContextNeighborControl {
  if (!hasExactKeys(value, ["role", "accessibleName", "intents"], ["ordinal"]) || !boundedText(value.role, 128) || !boundedText(value.accessibleName, 2048) || (value.ordinal !== undefined && !isSafeUnsigned(value.ordinal, 2047)) || !isRecord(value.intents)) return false;
  return Object.entries(value.intents).every(([intent, stats]) => boundedText(intent, 128) && hasExactKeys(stats, ["successCount", "failureCount"], ["lastVerifiedDay", "source"]) && isSafeUnsigned(stats.successCount) && isSafeUnsigned(stats.failureCount) && (stats.lastVerifiedDay === undefined || isSafeUnsigned(stats.lastVerifiedDay, 4_294_967_295)) && (stats.source === undefined || stats.source === "observed" || stats.source === "vision-promoted"));
}

export function isContextAskResponse(value: unknown): value is ContextAskResponse {
  return hasExactKeys(value, ["answer", "hit"], ["reason", "nextStep", "pageDerived"]) && (value.pageDerived === undefined || value.pageDerived === true)
    && ((value.hit === true && isContextAnswer(value.answer) && value.reason === undefined && value.nextStep === undefined)
      || (value.hit === false && value.answer === null && value.reason === "notRemembered" && value.nextStep === "a11y_snapshot"));
}

export function isContextNeighborsResponse(value: unknown): value is ContextNeighborsResponse {
  if (!hasExactKeys(value, ["neighbors", "hit"], ["reason", "nextStep", "pageDerived"]) || (value.pageDerived !== undefined && value.pageDerived !== true)) return false;
  if (value.hit === false) return value.neighbors === null && value.reason === "notRemembered" && value.nextStep === "a11y_snapshot";
  return value.hit === true && value.reason === undefined && value.nextStep === undefined && hasExactKeys(value.neighbors, ["answer", "form", "pagePattern", "controls"]) && isContextAnswer(value.neighbors.answer) && boundedText(value.neighbors.form, 2048) && boundedText(value.neighbors.pagePattern, 2048) && Array.isArray(value.neighbors.controls) && value.neighbors.controls.every(isContextNeighborControl);
}

export function isContextSiteResponse(value: unknown): value is ContextSiteResponse {
  if (!hasExactKeys(value, ["site"], ["pageDerived"]) || (value.pageDerived !== undefined && value.pageDerived !== true)) return false;
  if (value.site === null) return true;
  if (!hasExactKeys(value.site, ["siteKey", "pages"]) || !isString(value.site.siteKey) || value.site.siteKey.length === 0 || !isRecord(value.site.pages)) return false;
  return Object.entries(value.site.pages).every(([page, forms]) => isString(page) && isRecord(forms) && Object.entries(forms).every(([form, controls]) => form.length > 0 && Array.isArray(controls) && controls.every(isContextNeighborControl)));
}

function isTextMatch(value: unknown): value is TextMatch {
  return hasExactKeys(value, ["kind", "value"])
    && (value.kind === "exact" || value.kind === "contains" || value.kind === "regex")
    && isString(value.value);
}

function isTargetSpec(value: unknown, depth = 0): value is TargetSpec {
  if (!hasExactKeys(value, ["css", "testId", "role", "accessibleName", "label", "text", "attributes", "framePath", "shadowPath", "ordinal", "allowBestMatch"], ["snapshotRef"]) || depth >= 64) return false;
  return isNullableString(value.css)
    && isNullableString(value.testId)
    && isNullableString(value.role)
    && isNullableString(value.accessibleName)
    && isNullableString(value.label)
    && (value.text === null || isTextMatch(value.text))
    && isStringMap(value.attributes)
    && Array.isArray(value.framePath) && value.framePath.every((item) => isTargetSpec(item, depth + 1))
    && Array.isArray(value.shadowPath) && value.shadowPath.every((item) => isTargetSpec(item, depth + 1))
    && (value.ordinal === null || isSafeUnsigned(value.ordinal))
    && typeof value.allowBestMatch === "boolean"
    && (value.snapshotRef === undefined || value.snapshotRef === null || isString(value.snapshotRef));
}

function isTargetFingerprint(value: unknown): value is TargetFingerprint {
  return hasExactKeys(value, ["pageId", "frame", "role", "name", "stableAttributes"])
    && isUuid(value.pageId)
    && isNullableString(value.frame)
    && isNullableString(value.role)
    && isNullableString(value.name)
    && isStringMap(value.stableAttributes);
}

function isCandidateEvidence(value: unknown): value is CandidateEvidence {
  return hasExactKeys(value, ["role", "name", "score", "reasons"], ["ordinal"])
    && isNullableString(value.role)
    && isNullableString(value.name)
    && optional(value, "ordinal", isSafeUnsigned)
    && isSafeSigned(value.score, -2_147_483_648, 2_147_483_647)
    && isStringArray(value.reasons);
}

function isPageEvidence(value: unknown): value is PageEvidence {
  return hasExactKeys(value, ["pageId", "url", "title"]) && isUuid(value.pageId) && isString(value.url) && isString(value.title);
}

const NETWORK_RESOURCE_TYPES = new Set<NetworkResourceType>([
  "Document", "Stylesheet", "Image", "Media", "Font", "Script", "TextTrack", "XHR", "Fetch",
  "Prefetch", "EventSource", "WebSocket", "Manifest", "SignedExchange", "Ping",
  "CSPViolationReport", "Preflight", "FedCM", "Other",
]);

function isNetworkResourceType(value: unknown): value is NetworkResourceType {
  return typeof value === "string" && NETWORK_RESOURCE_TYPES.has(value as NetworkResourceType);
}

function isNetworkQuietCondition(value: Record<string, unknown>): boolean {
  return value.kind === "networkQuiet"
    && hasExactKeys(value, ["kind", "idleMs", "maxInFlight"], ["ignoreUrlSubstrings", "ignoreResourceTypes", "ignoreLongLived"])
    && isSafeUnsigned(value.idleMs)
    && isSafeUnsigned(value.maxInFlight)
    && optional(value, "ignoreUrlSubstrings", isStringArray)
    && optional(value, "ignoreResourceTypes", (candidate): candidate is NetworkResourceType[] => Array.isArray(candidate) && candidate.every(isNetworkResourceType))
    && optional(value, "ignoreLongLived", (candidate): candidate is boolean => typeof candidate === "boolean");
}

function isWaitCondition(value: unknown): value is WaitCondition {
  if (!isRecord(value)) return false;
  if (value.kind === "delay") return hasExactKeys(value, ["kind", "durationMs"]) && isSafeUnsigned(value.durationMs) && value.durationMs > 0;
  if (value.kind === "element") return hasExactKeys(value, ["kind", "target", "state"]) && isTargetSpec(value.target) && (value.state === "attached" || value.state === "detached" || value.state === "visible" || value.state === "hidden" || value.state === "enabled" || value.state === "disabled");
  if (value.kind === "text" || value.kind === "value") return hasExactKeys(value, ["kind", "target", "matcher"]) && isTargetSpec(value.target) && isTextMatch(value.matcher);
  if (value.kind === "url") return hasExactKeys(value, ["kind", "matcher"]) && isTextMatch(value.matcher);
  if (value.kind === "document") return hasExactKeys(value, ["kind", "ready"]) && (value.ready === "commit" || value.ready === "domContentLoaded" || value.ready === "interactive" || value.ready === "networkIdle");
  if (value.kind === "all") return hasExactKeys(value, ["kind", "conditions"]) && Array.isArray(value.conditions) && value.conditions.length >= 1 && value.conditions.length <= 16 && value.conditions.every((condition) => isRecord(condition) && condition.kind !== "all" && condition.kind !== "delay" && isWaitCondition(condition));
  return isNetworkQuietCondition(value);
}

function isPageHealthEntry(value: unknown): boolean {
  return hasExactKeys(value, ["kind", "message", "count"], ["source"])
    && (value.kind === "consoleError" || value.kind === "exception" || value.kind === "requestFailed" || value.kind === "httpError")
    && isString(value.message)
    && isSafeUnsigned(value.count, 4_294_967_295)
    && optional(value, "source", isString);
}

function validExecutionPathOptionalFields(value: Record<string, unknown>): boolean {
  return optional(value, "finalUrl", isString)
    && optional(value, "contentType", isString)
    && optional(value, "status", (candidate): candidate is number => isSafeUnsigned(candidate, 65_535))
    && optional(value, "redirectChain", isStringArray);
}

export function isEvidence(value: unknown): value is Evidence {
  if (!isRecord(value)) return false;
  switch (value.kind) {
    case "executionPath":
      return hasExactKeys(value, ["kind", "path", "reason", "stateVersion", "elapsedMs", "bytes", "sha256"], ["finalUrl", "contentType", "status", "redirectChain"])
        && (value.path === "directHttp" || value.path === "browser" || value.path === "browserFallback")
        && (value.reason === "eligibleStaticDocument" || value.reason === "eligibleExplicitDownload" || value.reason === "ineligibleCommand" || value.reason === "semanticTargetRequired" || value.reason === "javascriptRequired" || value.reason === "unsupportedContentType" || value.reason === "stateConflict" || value.reason === "policyRequired" || value.reason === "pageMutated")
        && isSafeUnsigned(value.stateVersion)
        && isSafeUnsigned(value.elapsedMs)
        && (value.bytes === null || isSafeUnsigned(value.bytes))
        && (value.sha256 === null || isLowerSha256(value.sha256))
        && ((value.bytes === null) === (value.sha256 === null))
        && validExecutionPathOptionalFields(value);
    case "navigation": return hasExactKeys(value, ["kind", "url", "title"]) && isString(value.url) && isString(value.title);
    case "inspection": return hasExactKeys(value, ["kind", "selector", "url", "title", "text", "html"], ["truncated", "pageDerived"]) && (value.truncated === undefined || value.truncated === true) && (value.pageDerived === undefined || value.pageDerived === true) && isNullableString(value.selector) && isString(value.url) && isString(value.title) && isString(value.text) && isNullableString(value.html);
    case "submitSettlement": return hasExactKeys(value, ["kind", "outcome"]) && (value.outcome === "settled" || value.outcome === "validationRejected");
    case "networkActivity": return hasExactKeys(value, ["kind", "requests"], ["pageDerived"])
      && (value.pageDerived === undefined || value.pageDerived === true)
      && Array.isArray(value.requests) && value.requests.length <= 16
      && value.requests.every((request) => hasExactKeys(request, ["method", "pending"], ["url", "status"])
        && isString(request.method) && typeof request.pending === "boolean"
        && optional(request, "url", isString)
        && optional(request, "status", (status): status is number => isSafeUnsigned(status, 65_535)));
    case "element": return hasExactKeys(value, ["kind", "selector", "text"]) && isString(value.selector) && isNullableString(value.text);
    case "upload": return hasExactKeys(value, ["kind", "selector", "paths"], ["sha256"]) && isString(value.selector) && isStringArray(value.paths) && optional(value, "sha256", (digests): digests is string[] => Array.isArray(digests) && digests.every(isLowerSha256));
    case "page": return hasExactKeys(value, ["kind", "pageId", "url", "title"]) && isUuid(value.pageId) && isString(value.url) && isString(value.title);
    case "pageGeneration": return hasExactKeys(value, ["kind", "pageId", "generation"]) && isUuid(value.pageId) && isSafeUnsigned(value.generation);
    case "pages": return hasExactKeys(value, ["kind", "pages"]) && Array.isArray(value.pages) && value.pages.every(isPageEvidence);
    case "popup": return hasExactKeys(value, ["kind", "openerPageId", "pageId", "url", "title"]) && isUuid(value.openerPageId) && isUuid(value.pageId) && isString(value.url) && isString(value.title);
    case "popupClosed": return hasExactKeys(value, ["kind", "popupPageId", "openerPageId"]) && isUuid(value.popupPageId) && isUuid(value.openerPageId);
    case "download": return hasExactKeys(value, ["kind", "filename", "path", "bytes", "sha256"], ["savedTo"]) && isString(value.filename) && isString(value.path) && isSafeUnsigned(value.bytes) && isLowerSha256(value.sha256) && optional(value, "savedTo", isString);
    case "resolution": return hasExactKeys(value, ["kind", "target", "fingerprint", "candidates", "bestMatchAuthorized"]) && isTargetSpec(value.target) && isTargetFingerprint(value.fingerprint) && Array.isArray(value.candidates) && value.candidates.every(isCandidateEvidence) && typeof value.bestMatchAuthorized === "boolean";
    case "wait": return hasExactKeys(value, ["kind", "condition", "elapsedMs", "observations"], ["excludedClasses", "observed"]) && isWaitCondition(value.condition) && isSafeUnsigned(value.elapsedMs) && isSafeUnsigned(value.observations) && optional(value, "excludedClasses", isStringArray) && optional(value, "observed", (observed): observed is string => typeof observed === "string" && [...observed].length <= 512);
    case "screenshot": return hasExactKeys(value, ["kind", "artifactId", "mediaType", "width", "height", "bytes", "sha256"], ["sessionId", "workflowId", "pageId", "url", "capturedAt"]) && isString(value.artifactId) && isString(value.mediaType) && isSafeUnsigned(value.width, 4_294_967_295) && isSafeUnsigned(value.height, 4_294_967_295) && isSafeUnsigned(value.bytes) && isLowerSha256(value.sha256) && optional(value, "sessionId", isUuid) && optional(value, "workflowId", isUuid) && optional(value, "pageId", isUuid) && optional(value, "url", isString) && optional(value, "capturedAt", isIsoTimestamp);
    case "configuration": return hasExactKeys(value, ["kind", "name", "value"]) && isString(value.name) && isString(value.value);
    case "browserExecution": return hasExactKeys(value, ["kind", "engine", "browserVersion", "profileId", "interactionPath"]) && isString(value.engine) && isString(value.browserVersion) && isString(value.profileId) && isString(value.interactionPath);
    case "javaScriptResult": return hasExactKeys(value, ["kind", "value", "truncated"]) && isJsonValue(value.value) && typeof value.truncated === "boolean";
    case "intentExecution": return hasExactKeys(value, ["kind", "record"]) && isExecutionRecord(value.record);
    case "humanization": return hasExactKeys(value, ["kind", "engine", "actions", "synthesizedMs"])
      && isString(value.engine)
      && isSafeUnsigned(value.actions, 65_535)
      && isSafeUnsigned(value.synthesizedMs, 600_000);
    case "accessibilitySnapshot": return hasExactKeys(value, ["kind", "pageId", "nodes", "truncated"], ["pageDerived"]) && (value.pageDerived === undefined || value.pageDerived === true) && isUuid(value.pageId) && Array.isArray(value.nodes) && value.nodes.every(isAccessibilityNode) && typeof value.truncated === "boolean";
    case "formSnapshot": return hasExactKeys(value, ["kind", "snapshot"]) && isFormSnapshot(value.snapshot);
    case "codeEntry": return hasExactKeys(value, ["kind", "fields"], ["codeLength", "destinationHint"]) && Array.isArray(value.fields) && value.fields.length <= 8 && value.fields.every(isFormControlTarget) && optional(value, "codeLength", (length): length is number => Number.isInteger(length) && (length as number) > 0) && optional(value, "destinationHint", (hint): hint is string => boundedText(hint, 2048));
    case "formValidation": return hasExactKeys(value, ["kind", "issues"]) && Array.isArray(value.issues) && value.issues.length <= 512 && value.issues.every(isFormValidationIssue);
    case "controlAction": return hasExactKeys(value, ["kind", "action"]) && isControlActionEvidence(value.action);
    case "keyPress": return hasExactKeys(value, ["kind", "key"], ["modifiers", "focused", "pageDerived"]) && (value.pageDerived === undefined || value.pageDerived === true) && isString(value.key) && optional(value, "modifiers", isClickModifiers) && optional(value, "focused", isFocusedControl);
    case "structuredExtraction": return hasExactKeys(value, ["kind", "pageId", "value", "truncated"], ["pageDerived"]) && (value.pageDerived === undefined || value.pageDerived === true) && isUuid(value.pageId) && isJsonValue(value.value) && typeof value.truncated === "boolean";
    case "challengeDetection": {
      if (!hasExactKeys(value, ["kind", "confidence", "detection"], ["priorKind"]) || typeof value.confidence !== "number" || !Number.isFinite(value.confidence) || !optional(value, "priorKind", isString)) return false;
      if (value.detection === null) return true;
      if (!hasExactKeys(value.detection, ["challenge_type", "confidence", "blocking"], ["region", "hints"]) || !oneOf(value.detection.challenge_type, ["recaptchaV2Checkbox", "recaptchaV3", "textCaptcha", "imageGridCaptcha", "mfaCodeEntry", "turnstile"] as const) || typeof value.detection.confidence !== "number" || !Number.isFinite(value.detection.confidence) || typeof value.detection.blocking !== "boolean") return false;
      const regionValid = value.detection.region === undefined || (hasExactKeys(value.detection.region, ["x", "y", "width", "height"]) && [value.detection.region.x, value.detection.region.y, value.detection.region.width, value.detection.region.height].every((coordinate) => typeof coordinate === "number" && Number.isFinite(coordinate)));
      const hintsValid = value.detection.hints === undefined || (hasExactKeys(value.detection.hints, [], ["target_field_purpose", "instruction_text"]) && optional(value.detection.hints, "target_field_purpose", isString) && optional(value.detection.hints, "instruction_text", isString));
      return regionValid && hintsValid;
    }
    case "outcomeReading": return hasExactKeys(value, ["kind", "outcome", "confidence"], ["message", "pageDerived"])
      && (value.pageDerived === undefined || value.pageDerived === true)
      && oneOf(value.outcome, ["confirmed", "rejected", "noMessage"] as const)
      && optional(value, "message", isString)
      && typeof value.confidence === "number" && Number.isFinite(value.confidence);
    case "cookieState": return hasExactKeys(value, ["kind", "pageId", "cookies"], []) && (value.pageId === null || isUuid(value.pageId)) && Array.isArray(value.cookies) && value.cookies.every(isCookieRecord);
    case "pdfArtifact": return hasExactKeys(value, ["kind", "artifactId", "mediaType", "bytes", "sha256"]) && isString(value.artifactId) && isString(value.mediaType) && isSafeUnsigned(value.bytes) && isLowerSha256(value.sha256);
    case "dialog": return hasExactKeys(value, ["kind", "dialogType", "message", "action"]) && isString(value.dialogType) && isString(value.message) && (value.action === "accept" || value.action === "dismiss");
    case "emulation": return hasExactKeys(value, ["kind", "viewport", "geolocation"])
      && (value.viewport === null || (hasExactKeys(value.viewport, ["width", "height"]) && isSafeUnsigned(value.viewport.width, 4_294_967_295) && isSafeUnsigned(value.viewport.height, 4_294_967_295)))
      && (value.geolocation === null || (hasExactKeys(value.geolocation, ["latitude", "longitude", "accuracy"]) && typeof value.geolocation.latitude === "number" && Number.isFinite(value.geolocation.latitude) && typeof value.geolocation.longitude === "number" && Number.isFinite(value.geolocation.longitude) && (value.geolocation.accuracy === null || (typeof value.geolocation.accuracy === "number" && Number.isFinite(value.geolocation.accuracy)))));
    case "pageHealth": return hasExactKeys(value, ["kind", "entries"], ["dropped", "pageDerived"]) && Array.isArray(value.entries) && value.entries.every(isPageHealthEntry) && optional(value, "dropped", (count): count is number => isSafeUnsigned(count, 4_294_967_295)) && (value.pageDerived === undefined || value.pageDerived === true);
    case "harArtifact": return hasExactKeys(value, ["kind", "artifactId", "mediaType", "bytes", "sha256", "entries"]) && isString(value.artifactId) && isString(value.mediaType) && isSafeUnsigned(value.bytes) && isLowerSha256(value.sha256) && isSafeUnsigned(value.entries, 4_294_967_295);
    case "extraction": return hasExactKeys(value, ["kind", "field", "resolutionPath"], ["value", "errorCode"])
      && isString(value.field)
      && (value.resolutionPath === "deterministic" || value.resolutionPath === "visionFallback" || value.resolutionPath === "visionPrefill" || value.resolutionPath === "context")
      && optional(value, "value", isString)
      && optional(value, "errorCode", isCommandErrorCode);
    default: return false;
  }
}

export function isRecoveryStatus(value: unknown): value is RecoveryStatus {
  return hasExactKeys(value, ["workflowId", "checkpoint", "receipts"])
    && isUuid(value.workflowId)
    && isWorkflowCheckpoint(value.checkpoint)
    && Array.isArray(value.receipts);
}

function isCookieRecord(value: unknown): boolean {
  return hasExactKeys(value, ["name", "value", "domain", "path", "secure", "httpOnly"], ["sameSite", "expiresUnix"])
    && isString(value.name)
    && isString(value.value)
    && isString(value.domain)
    && isString(value.path)
    && typeof value.secure === "boolean"
    && typeof value.httpOnly === "boolean"
    && (value.sameSite === undefined || isString(value.sameSite))
    && (value.expiresUnix === undefined || (typeof value.expiresUnix === "number" && Number.isFinite(value.expiresUnix)));
}

function isAccessibilityNode(value: unknown, depth = 0): boolean {
  return isRecord(value)
    && depth <= 32
    && (value.role === undefined || isString(value.role))
    && optional(value, "inputType", isString)
    && (value.name === undefined || isString(value.name))
    && optional(value, "target", isAccessibilityTarget)
    && optional(value, "snapshotRef", isString)
    && optional(value, "value", isString)
    && optional(value, "description", isString)
    && optional(value, "required", (item): item is boolean => typeof item === "boolean")
    && optional(value, "disabled", (item): item is boolean => typeof item === "boolean")
    && optional(value, "readOnly", (item): item is boolean => typeof item === "boolean")
    && optional(value, "invalid", (item): item is boolean => typeof item === "boolean")
    && optional(value, "checked", (item): item is boolean => typeof item === "boolean")
    && optional(value, "autocomplete", isString)
    && optional(value, "url", isString)
    && optional(value, "valueMin", isString)
    && optional(value, "valueMax", isString)
    && (value.children === undefined || (Array.isArray(value.children) && value.children.every((child) => isAccessibilityNode(child, depth + 1))))
    && Object.keys(value).every((key) => ["role", "inputType", "name", "target", "snapshotRef", "value", "description", "required", "disabled", "readOnly", "invalid", "checked", "autocomplete", "url", "valueMin", "valueMax", "children"].includes(key));
}

function isAccessibilityTarget(value: unknown): value is AccessibilityTarget {
  return hasExactKeys(value, ["role", "accessibleName"], ["ordinal", "framePath"])
    && isString(value.role)
    && isString(value.accessibleName)
    && optional(value, "ordinal", (item): item is number => isSafeUnsigned(item, 2047))
    && optional(value, "framePath", (segments): segments is unknown[] => Array.isArray(segments) && segments.length <= 8 && segments.every(isTargetSegment));
}

function isExecutionRecord(value: unknown): value is ExecutionRecord {
  return hasExactKeys(value, ["intentKind", "purpose", "resolutionPath", "planSummary", "candidates", "waitElapsedMs", "verification", "artifactIds", "visionProposalSha256"])
    && isString(value.intentKind)
    && isNullableString(value.purpose)
    && (value.resolutionPath === "deterministic" || value.resolutionPath === "visionFallback" || value.resolutionPath === "visionPrefill" || value.resolutionPath === "context")
    && isString(value.planSummary)
    && Array.isArray(value.candidates) && value.candidates.every(isCandidateEvidence)
    && (value.waitElapsedMs === null || isSafeUnsigned(value.waitElapsedMs))
    && isString(value.verification)
    && isStringArray(value.artifactIds)
    && (value.visionProposalSha256 === null || isLowerSha256(value.visionProposalSha256));
}

function isEvidenceArray(value: unknown): value is Evidence[] { return Array.isArray(value) && value.every(isEvidence); }

export function isCommandError(value: unknown): value is CommandError {
  return hasExactKeys(value, ["code", "message", "layer", "retryable"])
    && isCommandErrorCode(value.code)
    && isString(value.message)
    && (value.layer === "interface" || value.layer === "broker" || value.layer === "workflow" || value.layer === "page" || value.layer === "driver" || value.layer === "browser" || value.layer === "network" || value.layer === "site" || value.layer === "journal")
    && typeof value.retryable === "boolean";
}

export function isCommandOutcome(value: unknown): value is CommandOutcome {
  if (!isRecord(value) || !isUuid(value.commandId)) return false;
  switch (value.status) {
    case "completed": return hasExactKeys(value, ["status", "commandId", "evidence"]) && isEvidenceArray(value.evidence);
    case "retryableFailure":
    case "policyDenied":
      return hasExactKeys(value, ["status", "commandId", "error"]) && isCommandError(value.error);
    case "failed":
      return (
        (hasExactKeys(value, ["status", "commandId", "error"])
          || hasExactKeys(value, ["status", "commandId", "error", "evidence"]))
        && isCommandError(value.error)
        && (value.evidence === undefined || isEvidenceArray(value.evidence))
      );
    case "needsReconciliation": return hasExactKeys(value, ["status", "commandId", "error", "evidence"]) && isCommandError(value.error) && isEvidenceArray(value.evidence);
    case "resourceExhausted": return hasExactKeys(value, ["status", "commandId", "error", "retryAfterMs"]) && isCommandError(value.error) && isSafeUnsigned(value.retryAfterMs);
    case "restarted": return hasExactKeys(value, ["status", "commandId", "priorAttemptId", "attemptId", "reason", "evidence"]) && isUuid(value.priorAttemptId) && isUuid(value.attemptId) && isString(value.reason) && isEvidenceArray(value.evidence);
    default: return false;
  }
}

function isCheckpointInvariant(value: unknown): boolean {
  if (!isRecord(value)) return false;
  if (value.kind === "url" || value.kind === "title") return hasExactKeys(value, ["kind", "value"]) && isString(value.value);
  return value.kind === "text" && hasExactKeys(value, ["kind", "selector", "value"]) && isString(value.selector) && isString(value.value);
}

export function isRecoveryDecision(value: unknown): value is RecoveryDecision {
  if (!isRecord(value) || !isUuid(value.checkpointId)) return false;
  if (value.status === "resumed") return hasExactKeys(value, ["status", "checkpointId", "attemptId", "evidence"]) && isUuid(value.attemptId) && isEvidenceArray(value.evidence);
  if (value.status === "needsReconciliation") return hasExactKeys(value, ["status", "checkpointId", "attemptId", "reason", "evidence"]) && isUuid(value.attemptId) && isString(value.reason) && isEvidenceArray(value.evidence);
  return value.status === "restarted"
    && hasExactKeys(value, ["status", "checkpointId", "lineage", "evidence"])
    && hasExactKeys(value.lineage, ["workflowId", "abandonedAttemptId", "attemptId", "reason"])
    && isUuid(value.lineage.workflowId)
    && isUuid(value.lineage.abandonedAttemptId)
    && isUuid(value.lineage.attemptId)
    && isString(value.lineage.reason)
    && isEvidenceArray(value.evidence);
}

export function isWorkflowCheckpoint(value: unknown): value is WorkflowCheckpoint {
  return hasExactKeys(value, ["schemaVersion", "checkpointId", "workflowId", "attemptId", "sessionId", "pageId", "restartUrl", "currentUrl", "cursor", "boundaryCommandId", "recoveryClass", "invariants", "replayableInputs", "evidence", "recoveryHistory", "recoveryReceipts", "createdAt"])
    && value.schemaVersion === 1
    && isUuid(value.checkpointId)
    && isUuid(value.workflowId)
    && isUuid(value.attemptId)
    && isUuid(value.sessionId)
    && isUuid(value.pageId)
    && isString(value.restartUrl)
    && isString(value.currentUrl)
    && (value.cursor === null || isUuid(value.cursor))
    && (value.boundaryCommandId === null || isUuid(value.boundaryCommandId))
    && (value.recoveryClass === "replayable" || value.recoveryClass === "reconciliable" || value.recoveryClass === "boundary")
    && Array.isArray(value.invariants) && value.invariants.every(isCheckpointInvariant)
    && isStringArray(value.replayableInputs)
    && isEvidenceArray(value.evidence)
    && Array.isArray(value.recoveryHistory) && value.recoveryHistory.every((record) => hasExactKeys(record, ["recordedAt", "decision"]) && isIsoTimestamp(record.recordedAt) && isRecoveryDecision(record.decision))
    && Array.isArray(value.recoveryReceipts)
    && isIsoTimestamp(value.createdAt);
}

function isInterfaceEvent(value: unknown): value is InterfaceEvent {
  return hasExactKeys(value, ["cursor", "kind", "payload"])
    && isSafeUnsigned(value.cursor)
    && isString(value.kind)
    && "payload" in value
    && isJsonValue(value.payload);
}

export function isEventBatch(value: unknown, after: number, limit: number): value is EventBatch {
  if (!isSafeUnsigned(after) || !isSafeUnsigned(limit) || !hasExactKeys(value, ["events", "latestAvailable"]) || !isSafeUnsigned(value.latestAvailable) || value.latestAvailable < after || !Array.isArray(value.events) || value.events.length === 0 || value.events.length > limit || !value.events.every(isInterfaceEvent)) return false;
  let previous = after;
  for (const event of value.events) {
    if (event.cursor <= previous || event.cursor > value.latestAvailable) return false;
    previous = event.cursor;
  }
  return true;
}

export function isEventGap(value: unknown): value is EventGap {
  return hasExactKeys(value, ["reason", "earliestAvailable"])
    && (value.reason === "historyLost" || value.reason === "invalidLimit" || value.reason === "invalidCursor")
    && isSafeUnsigned(value.earliestAvailable);
}

export function isSessionCapabilities(value: unknown): value is SessionCapabilities {
  if (!hasExactKeys(value, ["schemaVersion", "sessionId", "observedAt", "engine", "connection", "features"])
    || value.schemaVersion !== 1 || !isUuid(value.sessionId) || !isIsoTimestamp(value.observedAt)
    || !nullableBoundedText(value.engine, 32) || !oneOf(value.connection, ["connected", "disconnected", "unknown"])
    || !Array.isArray(value.features) || value.features.length < 1 || value.features.length > 64) return false;
  const reasons = ["unsupportedByEngine", "missingCapability", "policyDisabled", "storageUnavailable", "workerUnavailable", "connectionUnknown", "disconnected", "metadataUnavailable"] as const;
  return value.features.every(feature => hasExactKeys(feature, ["name", "supported", "available", "reason", "requiredCapabilities", "policyRequirement"])
    && boundedText(feature.name, 128) && (feature.supported === null || typeof feature.supported === "boolean")
    && typeof feature.available === "boolean" && (feature.reason === null || oneOf(feature.reason, reasons))
    && Array.isArray(feature.requiredCapabilities) && feature.requiredCapabilities.length <= 64
    && feature.requiredCapabilities.every(capability => boundedText(capability, 128))
    && nullableBoundedText(feature.policyRequirement, 128))
    && unique(value.features.map(feature => feature.name));
}
