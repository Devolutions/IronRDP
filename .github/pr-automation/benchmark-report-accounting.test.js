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
