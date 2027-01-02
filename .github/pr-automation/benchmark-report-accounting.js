"use strict";

const TOKEN_KEYS = [
  "inputTokens", "outputTokens", "totalTokens", "cachedInputTokens", "cacheWriteInputTokens",
  "reasoningTokens",
];

const count = (value) => Number.isSafeInteger(value) && value >= 0 ? value : null;
const money = (value) => Number.isFinite(value) && value >= 0 ? value : null;
const FINISHED_OUTCOMES = new Set(["success", "recovered", "terminal", "exhausted", "retry"]);
const ESTIMATE_KINDS = new Set(["estimated-historical", "repriced-current"]);

function estimateCharge(entry, rates) {
  if (!entry.usageComplete || !entry.provider || entry.usage.inputTokens === null ||
      entry.usage.outputTokens === null) return null;
  const possibleRates = rates.filter((rate) =>
    rate.model === entry.requestedModel && rate.provider === entry.provider &&
    (rate.resolvedModel === undefined || rate.resolvedModel === entry.resolvedModel) &&
    ESTIMATE_KINDS.has(rate.kind) && rate.source && rate.observedOn);
  // A provider can have distinct tiers or regions. A mismatched tariff is worse than missing cost.
  if (possibleRates.length !== 1) return null;
  const rate = possibleRates[0];
  const { prompt, completion, request, cacheRead, cacheWrite } = rate.prices ?? {};
  if ([prompt, completion, request].some((price) => money(price) === null)) return null;
  const { inputTokens, outputTokens, cachedInputTokens, cacheWriteInputTokens } = entry.usage;
  const reads = cachedInputTokens ?? 0;
  const writes = cacheWriteInputTokens ?? 0;
  if (reads + writes > inputTokens || (reads > 0 && money(cacheRead) === null) ||
      (writes > 0 && money(cacheWrite) === null)) return null;
  const uncached = inputTokens - reads - writes;
  const amount = (uncached * prompt + reads * (cacheRead ?? 0) + writes * (cacheWrite ?? 0) +
    outputTokens * completion) / 1_000_000 + request;
  if (money(amount) === null) return null;
  return {
    kind: rate.kind,
    usd: amount,
    rateSource: rate.source,
    rateDate: rate.observedOn,
    assumptions: cachedInputTokens === null || cacheWriteInputTokens === null
      ? ["Unreported cache components were assumed zero."] : [],
  };
}

function invocationIdentity(attempt) {
  return {
    phase: attempt.phase ?? "primary",
    caseId: attempt.caseId ?? null,
    profileId: attempt.profileId ?? null,
    stage: attempt.stage ?? null,
    invocation: count(attempt.invocation),
    outcome: attempt.outcome ?? null,
    invocationStartedMs: count(attempt.started),
    invocationDurationMs: count(attempt.durationMs ?? attempt.diagnostics?.durationMs),
    outerDelayScheduledMs: count(attempt.waitMs),
    outerDelayObservedMs: count(attempt.actualWaitMs),
    failureCategory: attempt.diagnostics?.failureCategory ?? null,
    retryable: typeof attempt.diagnostics?.retryable === "boolean" ? attempt.diagnostics.retryable : null,
  };
}

function ledgerEntry(attempt, providerAttempt, index, retry = null) {
  const tokenUsage = providerAttempt?.usage;
  const cost = money(tokenUsage?.cost);
  const usageComplete = providerAttempt?.usageComplete === true;
  return {
    ...invocationIdentity(attempt),
    httpAttempt: index,
    generationId: providerAttempt?.generationId ?? null,
    requestedModel: providerAttempt?.requestedModel ?? attempt.model ?? null,
    reasoningEffort: providerAttempt?.reasoningEffort ?? attempt.reasoning_effort ?? null,
    resolvedModel: providerAttempt?.resolvedModel ?? null,
    provider: providerAttempt?.provider ?? null,
    ...(providerAttempt?.priceCap == null ? {} : { priceCap: providerAttempt.priceCap }),
    ...(typeof providerAttempt?.requireParameters === "boolean"
      ? { requireParameters: providerAttempt.requireParameters } : {}),
    onWireSettings: typeof providerAttempt?.requestedModel === "string" &&
      typeof providerAttempt?.reasoningEffort === "string",
    httpStatus: count(providerAttempt?.status),
    requestId: providerAttempt?.requestId ?? null,
    activity: providerAttempt?.activity ?? null,
    logicalCall: count(providerAttempt?.logicalCall),
    requestAttempt: count(providerAttempt?.attempt),
    requestDurationMs: count(providerAttempt?.durationMs),
    finishReason: providerAttempt?.finishReason ?? null,
    streamStructuralViolation: providerAttempt?.streamStructuralViolation ?? null,
    retry,
    repair: providerAttempt?.activity == null ? null : providerAttempt.activity === "repairing",
    usage: Object.fromEntries(TOKEN_KEYS.map((key) => [key, count(tokenUsage?.[key])])),
    usageComplete,
    reportedCost: cost === null ? null : { usd: cost, complete: usageComplete },
  };
}

function mergeGeneration(first, repeated) {
  // A disconnected stream can report the ID and partial usage before reconciliation supplies a
  // complete usage snapshot. Keep components once, preferring the complete observation.
  for (const key of TOKEN_KEYS) {
    if (first.usage[key] === null || (repeated.usageComplete && !first.usageComplete)) {
      first.usage[key] = repeated.usage[key] ?? first.usage[key];
    }
  }
  first.usageComplete ||= repeated.usageComplete;
  if (first.reportedCost === null || (repeated.reportedCost?.complete && !first.reportedCost.complete)) {
    first.reportedCost = repeated.reportedCost;
  }
  first.resolvedModel ??= repeated.resolvedModel;
  first.provider ??= repeated.provider;
}

function buildLedger(attempts = [], { rates = [], reconciledCosts = {} } = {}) {
  const ledger = [];
  const generations = new Map();
  for (const attempt of attempts) {
    const providerAttempts = attempt.diagnostics?.providerAttempts;
    if (!Array.isArray(providerAttempts) || providerAttempts.length === 0) {
      // An empty recorded list proves no HTTP request only for a finished invocation.
      const noRequest = Array.isArray(providerAttempts) && FINISHED_OUTCOMES.has(attempt.outcome);
      ledger.push({ ...ledgerEntry(attempt, null, null), noRequest });
      continue;
    }
    const logicalCalls = new Set();
    for (const [index, providerAttempt] of providerAttempts.entries()) {
      const call = count(providerAttempt?.logicalCall);
      // The runtime's attempt number is invocation-wide. Repeated logical-call IDs identify retries.
      const retry = call === null ? null : logicalCalls.has(call);
      if (call !== null) logicalCalls.add(call);
      const entry = ledgerEntry(attempt, providerAttempt, index + 1, retry);
      ledger.push(entry);
      if (!entry.generationId) continue;
      if (generations.has(entry.generationId)) {
        mergeGeneration(generations.get(entry.generationId), entry);
        entry.duplicateGeneration = true;
      } else {
        generations.set(entry.generationId, entry);
      }
    }
    if (attempt.outcome === "interrupted") {
      // An in-flight snapshot can identify charged requests while leaving the rest unknown.
      ledger.push(ledgerEntry(attempt, null, null));
    }
  }
  return ledger.map(({ reportedCost, ...entry }) => {
    const reconciled = entry.generationId && Object.hasOwn(reconciledCosts, entry.generationId)
      ? money(reconciledCosts[entry.generationId]) : null;
    const billed = reconciled ?? (reportedCost?.complete ? reportedCost.usd : null);
    let charge = { kind: "unavailable", usd: null };
    if (entry.duplicateGeneration) charge = { kind: "already-counted", usd: null };
    else if (entry.noRequest) charge = { kind: "no-request", usd: 0 };
    else if (billed !== null) charge = { kind: "billed", usd: billed };
    else if (reportedCost !== null) charge = { kind: "partial-observed", usd: reportedCost.usd };
    else charge = estimateCharge(entry, rates) ?? charge;
    return { ...entry, charge };
  });
}

function sumOptional(values) {
  const observed = values.filter((value) => value !== null);
  return {
    value: observed.length === 0 ? null : observed.reduce((total, value) => total + value, 0),
    complete: observed.length === values.length && observed.length > 0,
  };
}

function summarizeCost(ledger = []) {
  const rows = ledger.filter((entry) => !entry.duplicateGeneration && !entry.noRequest);
  const http = ledger.filter((entry) => entry.httpAttempt !== null);
  const potentiallyUnrecordedInvocations = rows.filter((entry) => entry.httpAttempt === null).length;
  const httpAttemptCountComplete = ledger.length > 0 && potentiallyUnrecordedInvocations === 0;
  const cumulativeHttp = sumOptional(http.map((entry) => entry.requestDurationMs));
  const chargeKinds = new Set(rows.map((entry) => entry.charge.kind));
  const billed = rows.filter((entry) => entry.charge.kind === "billed");
  const estimated = rows.filter((entry) => ESTIMATE_KINDS.has(entry.charge.kind));
  const unknownCharges = rows.length - billed.length - estimated.length;
  const billedUsd = sumOptional(billed.map((entry) => entry.charge.usd)).value;
  const estimatedUsd = sumOptional(estimated.map((entry) => entry.charge.usd)).value;
  const partialObservedUsd = sumOptional(rows.filter((entry) => entry.charge.kind === "partial-observed")
    .map((entry) => entry.charge.usd)).value;
  const knownUsd = sumOptional([billedUsd, estimatedUsd, partialObservedUsd]).value;
  const noCharges = ledger.length > 0 && rows.length === 0;
  const totalUsd = unknownCharges === 0 ? (noCharges ? 0 : knownUsd) : null;
  const kind = noCharges ? (ledger.some((entry) => entry.duplicateGeneration) ? "already-counted" : "no-request")
    : knownUsd === null ? "unavailable"
      : chargeKinds.size === 1 ? [...chargeKinds][0] : "partial or mixed estimate";
  const tokens = Object.fromEntries(TOKEN_KEYS.map((key) => {
    const usage = sumOptional(rows.map((entry) => entry.usage[key]));
    return [key, { ...usage, complete: usage.complete && rows.every((entry) => entry.usageComplete) }];
  }));
  return {
    kind, totalUsd, knownUsd, billedUsd, estimatedUsd, unknownCharges,
    ...(partialObservedUsd === null ? {} : { partialObservedUsd }),
    billedCharges: billed.length,
    estimatedCharges: estimated.length,
    httpAttempts: http.length,
    noHttpInvocations: ledger.filter((entry) => entry.noRequest).length,
    potentiallyUnrecordedInvocations,
    httpAttemptCountComplete,
    cumulativeHttpMs: http.length === 0 && httpAttemptCountComplete
      ? { value: 0, complete: true }
      : { value: cumulativeHttp.value, complete: cumulativeHttp.complete && httpAttemptCountComplete },
    deduplicatedGenerations: ledger.filter((entry) => entry.duplicateGeneration).length,
    assumptions: [...new Set(estimated.flatMap((entry) => entry.charge.assumptions))],
    tokens,
  };
}

function summarizeInvocations(attempts) {
  function metric(read) {
    return sumOptional(attempts.map((attempt) => count(read(attempt))));
  }
  const first = attempts.filter((attempt) => attempt.invocation === 1);
  return {
    invocations: attempts.length,
    firstInvocationSuccesses: first.filter((attempt) => attempt.ok === true).length,
    recovered: attempts.filter((attempt) => attempt.outcome === "recovered").length,
    terminal: attempts.filter((attempt) => attempt.outcome === "terminal").length,
    exhausted: attempts.filter((attempt) => attempt.outcome === "exhausted").length,
    interrupted: attempts.filter((attempt) => attempt.outcome === "interrupted").length,
    schemaFailures: attempts.flatMap((attempt) => attempt.diagnostics?.outputRejections ?? [])
      .filter((rejection) => rejection.layer === "schema").length,
    semanticFailures: attempts.flatMap((attempt) => attempt.diagnostics?.outputRejections ?? [])
      .filter((rejection) => rejection.layer === "semantic").length,
    cumulativeStageMs: metric((attempt) => attempt.durationMs ?? attempt.diagnostics?.durationMs),
    cumulativeScheduledWaitMs: metric((attempt) => attempt.waitMs),
    cumulativeObservedWaitMs: metric((attempt) => attempt.actualWaitMs),
    httpRetries: metric((attempt) => attempt.diagnostics?.requestRetryCount),
    outputRepairs: metric((attempt) => attempt.diagnostics?.outputRepairCount),
  };
}

module.exports = { buildLedger, summarizeCost, summarizeInvocations };
