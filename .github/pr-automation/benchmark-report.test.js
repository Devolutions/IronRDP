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
      { reviewer: "protocol", status: "valid", findings: [{ ...finding, finding_id: "candidate", references: [] }] },
    ] } },
  ]);
  assert.equal(packet.findings.length, 1);
  assert.deepEqual(Object.keys(packet.findings[0]).filter((key) => /model|profile|reviewer|source|layer/i.test(key)), []);
});

test("a valid high-severity candidate rejected by the verifier is counted as a severe loss", () => {
  // oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
  const { buildBlindPacket } = require("./benchmark-report");
  const candidates = [{ finding_id: "item", title: "Wrong order", rationale: "Order matters", path: "example.rs" }];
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
