"use strict";

const assert = require("node:assert/strict");
const test = require("node:test");
const { buildBenchmarkReport } = require("./benchmark-report");
const { loadProfiles } = require("./benchmark-profiles");

// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("a required failure misses the known defect, and a pending roster remains unscored", () => {
  const report = buildBenchmarkReport({
    manifest: loadProfiles(),
    cases: [{ id: "a", number: 1, size: { label: "size/XS" } }],
    evaluations: [{ caseId: "a", profileId: "R0", status: "failed" }],
    inventory: { version: 1, defects: [{ id: "known", caseId: "a", severity: "high" }] },
  });
  const [reference, challenger] = report.rosters;
  assert.equal(reference.quality.operationalRecall, 0);
  assert.equal(reference.quality.completedRecall, null);
  assert.equal(reference.quality.precision, null);
  assert.equal(reference.quality.severeMisses, 1);
  assert.equal(challenger.cases[0].status, "pending");
  assert.equal(challenger.quality.operationalRecall, null);
});

test("blinding hides origin and deduplicates identical claims across profiles and output layers", () => {
  // oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
  const { buildBlindPacket } = require("./benchmark-report");
  const finding = { title: "An incorrect boundary", rationale: "The branch rejects equal values",
    path: "example.rs", start_line: 1, end_line: 2 };
  const packet = buildBlindPacket([
    { caseId: "a", profileId: "R0", status: "complete", final: { findings: [finding] } },
    { caseId: "a", profileId: "R4", status: "failed", aggregate: { reviewers: [
      { reviewer: "protocol", status: "valid", findings: [{ ...finding, id: "candidate", references: [] }] },
    ] } },
  ]);
  assert.equal(packet.findings.length, 1);
  assert.deepEqual(Object.keys(packet.findings[0]).filter((key) => /model|profile|reviewer|source|layer/i.test(key)), []);
});

test("a valid high-severity candidate rejected by the verifier is counted as a severe loss", () => {
  // oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
  const { buildBlindPacket } = require("./benchmark-report");
  const candidates = [{ id: "item", title: "Wrong order", rationale: "Order matters", path: "example.rs" }];
  const evaluations = [{ caseId: "a", profileId: "R0", status: "complete", final: { findings: [] },
    aggregate: { reviewers: [{ reviewer: "skeptical", status: "valid", findings: candidates }] } }];
  const id = buildBlindPacket(evaluations).findings[0].id;
  const report = buildBenchmarkReport({
    manifest: loadProfiles(),
    cases: [{ id: "a" }],
    evaluations,
    inventory: { version: 1, defects: [{ id: "known", caseId: "a", severity: "high" }] },
    adjudication: { inventoryVersion: 1, judgments: [
      { id, verdict: "bug", issueId: "known", rationale: "Verified wrong order", source: "example.rs:1" },
    ] },
  });
  assert.equal(report.rosters[0].quality.verifier.validRejected, 1);
  assert.equal(report.rosters[0].quality.verifier.severeLost, 1);
  assert.equal(report.rosters[0].quality.precision, null);
  assert.equal(report.rosters[0].quality.operationalRecall, 0);
});

test("the verifier joins source references to specialist IDs within their reviewer", () => {
  // oracle: reference .github/pr-automation/validate-final-review.js candidateIndexPrompt
  const { buildBlindPacket } = require("./benchmark-report");
  const finding = { id: "item", title: "Wrong order", rationale: "Order matters", path: "example.rs" };
  const source = { reviewer: "skeptical", finding_id: "item" };
  const evaluations = [{
    caseId: "a", profileId: "R0", status: "complete",
    aggregate: { reviewers: [
      { reviewer: "skeptical", status: "valid", findings: [finding] },
      { reviewer: "protocol", status: "valid", findings: [{ ...finding, title: "No evidence" }] },
    ] },
    candidateDispositions: [
      { ...source, disposition: "refined" },
      { reviewer: "protocol", finding_id: "item", disposition: "rejected" },
    ],
    final: { findings: [{ ...finding, sources: [source] }] },
  }];
  const judgments = buildBlindPacket(evaluations).findings.map(({ id, title }) => ({
    id, rationale: "Checked order", source: "example.rs:1",
    ...(title === finding.title ? { verdict: "bug", issueId: "known" } : { verdict: "unsupported" }),
  }));
  const report = buildBenchmarkReport({
    manifest: loadProfiles(), cases: [{ id: "a" }], evaluations,
    inventory: { version: 1, defects: [{ id: "known", caseId: "a", severity: "high" }] },
    adjudication: { inventoryVersion: 1, judgments },
  });
  const { verifier } = report.rosters[0].cases[0].quality;
  assert.equal(verifier.validBugsRejected, 0);
  assert.equal(verifier.unsupportedAccepted, 0);
  assert.equal(verifier.refined, 1);
  assert.equal(verifier.dispositionComplete, true);
});

test("an unresolved apparent match stays out of definitive recall and show its lower bound", () => {
  // oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
  const report = buildBenchmarkReport({
    manifest: loadProfiles(),
    cases: [{ id: "a" }],
    evaluations: [{ caseId: "a", profileId: "R0", status: "complete",
      final: { findings: [{ title: "A possible problem", rationale: "The evidence is incomplete" }] } }],
    inventory: { version: 1, defects: [{ id: "known", caseId: "a", severity: "high" }] },
  });
  const quality = report.rosters[0].quality;
  assert.equal(quality.pendingDefectMatches, 1);
  assert.equal(quality.unresolvedFinalFindings, 1);
  assert.equal(quality.operationalRecall, null);
  assert.equal(quality.operationalRecallLowerBound, 0);
});

test("report displays transmitted settings and counts runtime retries and repair spending", () => {
  // oracle: reference Devolutions/IronRDP@2d883d125854:.github/actions/openai-agent/src/provider.js
  const { renderBenchmarkReport } = require("./benchmark-report");
  const manifest = loadProfiles();
  const requested = { requestedModel: "z-ai/glm-5.3-flash", reasoningEffort: "high",
    requireParameters: true, durationMs: 10, usageComplete: true };
  const report = buildBenchmarkReport({
    manifest,
    cases: [{ id: "a" }],
    attempts: [{ phase: "primary", caseId: "a", profileId: "R0", stage: "classifier",
      invocation: 1, outcome: "success", durationMs: 80, waitMs: 0, diagnostics: {
        requestRetryCount: 1,
        outputRepairCount: 1,
        providerAttempts: [
          { ...requested, logicalCall: 1, attempt: 1, activity: "investigating", usage: { cost: 0 } },
          { ...requested, logicalCall: 1, attempt: 2, activity: "investigating", usage: { cost: 0.02 } },
          { ...requested, logicalCall: 2, attempt: 3, activity: "finalizing", usage: { cost: 0.01 } },
          { ...requested, logicalCall: 3, attempt: 4, activity: "repairing", usage: { cost: 0.03 } },
        ],
      } }],
  });
  assert.equal(report.rosters[0].additionalWorkCost.totalUsd, 0.05);
  assert.equal(report.observedPolicy.observedHttpAttempts, 4);
  assert.equal(report.observedPolicy.missingOnWireSettings, 0);
  assert.equal(report.observedPolicy.modelEffortMismatches, 0);
  const markdown = renderBenchmarkReport(report);
  assert.match(markdown, /Scheduled outer wait 0\.00 s\. Observed outer wait unavailable/);
  assert.doesNotMatch(markdown, /Partial observed/);
});

// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("prior eligibility failures stay separate from primary model policy", () => {
  const manifest = loadProfiles();
  const report = buildBenchmarkReport({
    manifest,
    attempts: [{ phase: "preflight", outcome: "terminal", diagnostics: {
      providerAttempts: [{ requestedModel: manifest.excludedModels.at(-1), status: 404 }],
    } }],
  });
  assert.equal(report.observedPolicy.excludedModelAttempts, 1);
  assert.equal(report.observedPolicy.excludedPreflights, 1);
  assert.equal(report.accounting.byPhase.preflight.unknownCharges, 1);
});

// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("one compound report may cover two inventory defects with one candidate disposition", () => {
  const { buildBlindPacket } = require("./benchmark-report");
  const finding = { id: "both", title: "Nonzero fields", rationale: "Both constructors emit data" };
  const source = { reviewer: "protocol", finding_id: "both" };
  const evaluations = [{ caseId: "a", profileId: "R0", status: "complete",
    aggregate: { reviewers: [{ reviewer: "protocol", status: "valid", findings: [finding] }] },
    candidateDispositions: [{ ...source, disposition: "accepted" }],
    final: { findings: [{ ...finding, sources: [source] }] } }];
  const id = buildBlindPacket(evaluations).findings[0].id;
  const report = buildBenchmarkReport({
    manifest: loadProfiles(), cases: [{ id: "a" }], evaluations,
    inventory: { version: 2, defects: [
      { id: "handles", caseId: "a", severity: "medium" }, { id: "arrays", caseId: "a", severity: "high" },
    ] },
    adjudication: { inventoryVersion: 2, judgments: [
      { id, verdict: "bug", issueId: "handles", additionalIssueIds: ["arrays"],
        source: "example.rs:1", rationale: "Checked each output" },
    ] },
  });
  const { quality } = report.rosters[0];
  assert.equal(quality.operationalRecall, 1);
  assert.equal(quality.confirmedDiscoveryBugs, 2);
  assert.equal(quality.verifier.severeRetained, 1);
  assert.equal(quality.verifier.dispositionCompleteReviews, 1);
});

// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("an unrelated disputed claim cannot erase a known miss on the same change", () => {
  const { buildBlindPacket } = require("./benchmark-report");
  const evaluations = [{ caseId: "a", profileId: "R0", status: "complete",
    final: { findings: [{ title: "Which surface?", rationale: "The specification is silent" }] } }];
  const id = buildBlindPacket(evaluations).findings[0].id;
  const report = buildBenchmarkReport({
    manifest: loadProfiles(), cases: [{ id: "a" }], evaluations,
    inventory: { version: 2, defects: [{ id: "row-order", caseId: "a", severity: "medium" }] },
    adjudication: { inventoryVersion: 2, judgments: [
      { id, verdict: "unresolved", inventoryMatch: false, source: "example.rs:1",
        rationale: "The dispute concerns surface selection, independent of row order" },
    ] },
  });
  const { quality } = report.rosters[0];
  assert.equal(quality.unresolvedFinalFindings, 1);
  assert.equal(quality.operationalRecall, 0);
  assert.equal(quality.precision, null);
});

// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("a single fully billed profile cannot establish a frontier against unknown bills", () => {
  const report = buildBenchmarkReport({
    manifest: loadProfiles(), cases: [{ id: "a" }],
    inventory: { version: 1, defects: [{ id: "known", caseId: "a", severity: "high" }] },
    evaluations: [{ profileId: "R0", caseId: "a", status: "failed" }],
    attempts: [{ profileId: "R0", caseId: "a", outcome: "terminal",
      diagnostics: { providerAttempts: [{ usage: { cost: 1 }, usageComplete: true }] } }],
  });
  assert.equal(report.priceAndQuality[0].paretoCostRecall, null);
});


// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("a primary evaluation blocked before classification counts as an operational miss", () => {
  const report = buildBenchmarkReport({
    manifest: loadProfiles(), cases: [{ id: "a" }],
    evaluations: [{ caseId: "a", profileId: "R0", status: "blocked", blockedStages: ["classifier"] }],
    inventory: { version: 1, defects: [{ id: "known", caseId: "a", severity: "high" }] },
  });
  const { quality } = report.rosters[0];
  assert.equal(quality.scoredCases, 1);
  assert.equal(quality.operationalRecall, 0);
  assert.equal(quality.severeMisses, 1);
  assert.equal(quality.completedReviews, 0);
});


// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("the report shows a partial observed amount separately from the total", () => {
  const { renderBenchmarkReport } = require("./benchmark-report");
  const report = buildBenchmarkReport({
    manifest: loadProfiles(),
    attempts: [{ phase: "primary", outcome: "terminal", diagnostics: {
      providerAttempts: [{ usage: { cost: 0.10 }, usageComplete: false }],
    } }],
  });
  const markdown = renderBenchmarkReport(report);
  assert.match(markdown, /Experiment spend unavailable/);
  assert.match(markdown, /Billed component \| Estimated component \| Partial observed \| Unknown charges/);
  assert.match(markdown, /\| primary \| — \| — \| — \| \$0\.100000 \| 1 \|/);
});


// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("the selection reference permits ordinary catalog examples above its rates", () => {
  const { renderBenchmarkReport } = require("./benchmark-report");
  const manifest = loadProfiles();
  const model = manifest.profiles[0].roles.classifier.model;
  const report = buildBenchmarkReport({ manifest, catalog: {
    [model]: { id: model, source: "fixture", observedOn: "2026-12-17", endpoints: [{
      tag: "sample", provider_name: "Example", pricing: { prompt: "0.000002", completion: "0.000005", request: "0.01" },
      supported_parameters: ["reasoning_effort", "tools", "tool_choice", "response_format", "structured_outputs"],
      supports_tool_choice: { auto: true },
    }] },
  } });
  assert.deepEqual(report.priceReference.rates, { prompt: 1.2, completion: 4, request: 0 });
  assert.equal(Object.hasOwn(report, "priceCap"), false);
  assert.equal(Object.hasOwn(report.observedPolicy, "priceCapMismatches"), false);
  const example = report.unitPrices.find((price) => price.model === model);
  assert.deepEqual([example.prompt, example.completion, example.request], [2, 5, 0.01]);
  const markdown = renderBenchmarkReport(report);
  assert.match(markdown, /Model-selection price reference \(z-ai\/glm-5\.4\) is \$1\.2/);
  assert.match(markdown, /Ordinary catalog examples/);
  assert.doesNotMatch(markdown, /price cap|price ceiling|qualifying routes/i);
});

// oracle: intent .github/actions/openai-agent/INTENT.md §Provider routing
test("new primary settings require observed parameter routing while legacy preflight remains auditable", () => {
  const manifest = loadProfiles();
  const { id, roles } = manifest.profiles[0];
  const onWire = { requestedModel: roles.classifier.model, reasoningEffort: roles.classifier.reasoning_effort };
  const capped = { ...onWire, priceCap: manifest.priceReference.rates };
  const report = buildBenchmarkReport({
    manifest,
    attempts: [
      { phase: "preflight", diagnostics: { providerAttempts: [capped] } },
      { phase: "primary", profileId: id, stage: "classifier", diagnostics: { providerAttempts: [
        capped, { ...onWire, requireParameters: true }, { ...onWire, requireParameters: false },
        { ...onWire, requireParameters: "true" },
      ] } },
    ],
  });
  assert.equal(report.observedPolicy.missingOnWireSettings, 3);
  assert.equal(report.observedPolicy.modelEffortMismatches, 0);
  assert.deepEqual(report.accounting.ledger[0].priceCap, capped.priceCap);
  assert.equal(report.accounting.ledger[2].requireParameters, true);
});

// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("historical reports preserve the configured cap and its observed mismatches", () => {
  const { renderBenchmarkReport } = require("./benchmark-report");
  const current = loadProfiles();
  const { rates: priceCap, ...priceReference } = current.priceReference;
  const manifest = { ...current, priceReference, priceCap };
  const { id, roles } = manifest.profiles[0];
  const report = buildBenchmarkReport({ manifest, attempts: [
    { phase: "primary", profileId: id, stage: "classifier", diagnostics: { providerAttempts: [{
      requestedModel: roles.classifier.model, reasoningEffort: roles.classifier.reasoning_effort,
      priceCap: { ...priceCap, request: 0.01 },
    }] } },
  ] });
  assert.deepEqual(report.priceCap, priceCap);
  assert.equal(report.observedPolicy.missingOnWireSettings, 0);
  assert.equal(report.observedPolicy.priceCapMismatches, 1);
  const markdown = renderBenchmarkReport(report);
  assert.match(markdown, /Historical runtime price ceiling was \$1\.2/);
  assert.match(markdown, /Historical price cap mismatches 1/);
});
