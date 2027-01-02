"use strict";

const assert = require("node:assert/strict");
const test = require("node:test");
const { buildLedger, summarizeCost } = require("./benchmark-report-accounting");

// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("an interrupted charge stays unknown and a reconciled generation is billed only once", () => {
  const usage = { inputTokens: 100, outputTokens: 20, totalTokens: 120, reasoningTokens: 10 };
  const attempts = [
    { phase: "preflight", stage: "protocol", invocation: 1, diagnostics: { providerAttempts: [
      { generationId: "gen-1", usage, usageComplete: true },
    ] } },
    { phase: "preflight", stage: "protocol", invocation: 2, diagnostics: { providerAttempts: [
      { generationId: "gen-1", usage: { ...usage, cost: 0.3 }, usageComplete: true },
    ] } },
    { phase: "primary", stage: "classifier", invocation: 1, outcome: "interrupted" },
  ];
  const cost = summarizeCost(buildLedger(attempts));
  assert.equal(cost.billedUsd, 0.3);
  assert.equal(cost.unknownCharges, 1);
  assert.equal(cost.totalUsd, null);
  assert.equal(cost.kind, "partial or mixed estimate");
  assert.equal(cost.tokens.outputTokens.value, 20);
  assert.equal(cost.tokens.reasoningTokens.value, 10);
  assert.equal(cost.tokens.outputTokens.complete, false);
});

test("a tariff estimate differentiates cached prompt components and does not bill reasoning twice", () => {
  // oracle: spec OpenRouter Usage Accounting and hand-derived rates
  const attempts = [{ phase: "primary", stage: "classifier", invocation: 1, diagnostics: {
    providerAttempts: [{ requestedModel: "sample/model", provider: "Example", usageComplete: true,
      usage: { inputTokens: 1_000_000, outputTokens: 200_000, totalTokens: 1_200_000,
        reasoningTokens: 100_000, cachedInputTokens: 300_000, cacheWriteInputTokens: 200_000 } }],
  } }];
  const rates = [{ model: "sample/model", provider: "Example", kind: "repriced-current",
    observedOn: "2026-12-17", source: "sample tariff",
    prices: { prompt: 1, completion: 4, request: 0, cacheRead: 0.1, cacheWrite: 1.5 },
  }];
  const cost = summarizeCost(buildLedger(attempts, { rates }));
  assert.equal(cost.kind, "repriced-current");
  assert.equal(cost.estimatedUsd, 1.63);
  assert.equal(cost.billedUsd, null);
});

test("runtime HTTP telemetry distinguishes retries of a logical call from later new calls", () => {
  // oracle: reference Devolutions/IronRDP@2d883d125854:.github/actions/openai-agent/src/provider.js
  const common = { requestedModel: "sample/model", reasoningEffort: "max", requireParameters: true };
  const attempts = [{ phase: "primary", caseId: "a", profileId: "R0", stage: "classifier",
    invocation: 1, started: 100, outcome: "retry", durationMs: 40, waitMs: 17, diagnostics: {
      outputRepairCount: 1, requestRetryCount: 1, providerAttempts: [
        { ...common, activity: "investigating", logicalCall: 1, attempt: 1,
          status: 429, requestId: "request-1", durationMs: 4 },
        { ...common, activity: "investigating", logicalCall: 1, attempt: 2, status: 200,
          generationId: "gen-2", requestId: "request-2", durationMs: 12, usage: { cost: 0.01 } },
        { ...common, activity: "repairing", logicalCall: 2, attempt: 3, status: 200,
          generationId: "gen-3", requestId: "request-3", durationMs: 10, usage: { cost: 0.02 } },
      ],
    } }];
  const rows = buildLedger(attempts);
  assert.deepEqual(rows.map((row) => [row.logicalCall, row.requestAttempt, row.retry, row.repair]), [
    [1, 1, false, false], [1, 2, true, false], [2, 3, false, true],
  ]);
  assert.deepEqual(rows.map((row) => [row.httpStatus, row.requestId, row.generationId]), [
    [429, "request-1", null], [200, "request-2", "gen-2"], [200, "request-3", "gen-3"],
  ]);
  assert.deepEqual(rows.map((row) => row.requestDurationMs), [4, 12, 10]);
  // oracle: intent .github/actions/openai-agent/INTENT.md §Provider routing
  assert.equal(rows[2].requireParameters, true);
  assert.equal(Object.hasOwn(rows[2], "priceCap"), false);
  assert.equal(rows[2].onWireSettings, true);
  assert.equal(rows[2].outerDelayScheduledMs, 17);
  assert.equal(rows[2].invocationDurationMs, 40);
  assert.deepEqual(summarizeCost(rows).cumulativeHttpMs, { value: 26, complete: true });
});

test("documented empty HTTP diagnostics and missing or interrupted diagnostics remain distinct", () => {
  // oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
  const knownEmpty = { outcome: "terminal", invocation: 1, diagnostics: { providerAttempts: [] } };
  const missing = { outcome: "terminal", invocation: 1 };
  const interrupted = { outcome: "interrupted", invocation: 1, diagnostics: { providerAttempts: [] } };
  const ledger = buildLedger([knownEmpty, missing, interrupted]);
  const cost = summarizeCost(ledger);
  assert.equal(cost.httpAttempts, 0);
  assert.equal(cost.noHttpInvocations, 1);
  assert.equal(cost.potentiallyUnrecordedInvocations, 2);
  assert.equal(cost.httpAttemptCountComplete, false);
  assert.equal(cost.totalUsd, null);
  assert.equal(summarizeCost(ledger.slice(0, 1)).totalUsd, 0);
  const partial = summarizeCost(buildLedger([{ ...interrupted, diagnostics: { providerAttempts: [
    { generationId: "gen-observed", usage: { cost: 0.04 }, durationMs: 11 },
  ] } }]));
  assert.equal(partial.httpAttempts, 1);
  assert.equal(partial.potentiallyUnrecordedInvocations, 1);
  assert.equal(partial.billedUsd, null);
  assert.equal(partial.partialObservedUsd, 0.04);
  assert.equal(partial.totalUsd, null);
  assert.deepEqual(partial.cumulativeHttpMs, { value: 11, complete: false });
});

test("a scheduled recovery delay and a measured delay stay separate", () => {
  // oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
  const { summarizeInvocations } = require("./benchmark-report-accounting");
  const summary = summarizeInvocations([
    { invocation: 1, outcome: "retry", durationMs: 40, waitMs: 17, actualWaitMs: 0 },
    { invocation: 2, outcome: "recovered", durationMs: 30, waitMs: 0, actualWaitMs: 5 },
  ]);
  assert.equal(summary.recovered, 1);
  assert.deepEqual(summary.cumulativeStageMs, { value: 70, complete: true });
  assert.deepEqual(summary.cumulativeScheduledWaitMs, { value: 17, complete: true });
  assert.deepEqual(summary.cumulativeObservedWaitMs, { value: 5, complete: true });
});


// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("a complete generation charge supersedes a partial charge in either ledger order", () => {
  const partial = { generationId: "gen", usage: { cost: 0.10 }, usageComplete: false };
  const complete = { generationId: "gen", usage: { cost: 0.30 }, usageComplete: true };
  for (const [name, providerAttempts] of [
    ["partial first", [partial, complete]],
    ["complete first", [complete, partial]],
  ]) {
    const cost = summarizeCost(buildLedger([{ diagnostics: { providerAttempts } }]));
    assert.equal(cost.totalUsd, 0.30, name);
    assert.equal(cost.billedCharges, 1, name);
  }
});


// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("a partial generation charge leaves the total unknown until reconciliation", () => {
  const partial = { generationId: "gen", usage: { cost: 0.10 }, usageComplete: false };
  const attempts = [{ outcome: "terminal", diagnostics: { providerAttempts: [partial, partial] } }];
  const cost = summarizeCost(buildLedger(attempts));
  assert.equal(cost.totalUsd, null);
  assert.equal(cost.partialObservedUsd, 0.10);
  assert.equal(cost.knownUsd, 0.10);
  assert.equal(cost.billedUsd, null);
  assert.equal(cost.unknownCharges, 1);

  const reconciled = summarizeCost(buildLedger(attempts, { reconciledCosts: { gen: 0.30 } }));
  assert.equal(reconciled.totalUsd, 0.30);
  assert.equal(reconciled.knownUsd, 0.30);
  assert.equal(reconciled.unknownCharges, 0);
});
