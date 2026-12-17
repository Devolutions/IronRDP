"use strict";

const {
  ROLES, loadPublicCatalog, profilePairs, qualifyPublicEndpoints, validateProfiles,
} = require("./benchmark-profiles");
const { renderBenchmarkReport } = require("./benchmark-report-render");
const { buildLedger, summarizeCost, summarizeInvocations } = require("./benchmark-report-accounting");
const {
  buildBlindPacket, buildJudgments, isSevere, scoreClassification, scoreQuality, uniqueIndex,
} = require("./benchmark-report-adjudication");

const STATUSES = ["complete", "partial", "failed", "blocked", "pending"];
const SEVERITIES = ["critical", "high", "medium", "low"];
const DECISION_RULE = [
  "Require policy compliance, usable structured outputs, preserved required stages and exercised coverage.",
  "Investigate every confirmed critical or high-severity regression and every severe finding lost in verification.",
  "Compare paired PR results, reliability, latency and complete spend. Lower cost can support a quality-preserving roster.",
  "Recommend a whole evaluated roster only if its evidence supports a trial. One pass on this cohort leaves small differences inconclusive.",
];
const LIMITATIONS = [
  "The fixed size quotas describe a defect-enriched cohort with a single XL and XXL case.",
  "R0 is the #2818 roster in this harness. Any measured difference is specific to the frozen cases and settings.",
  "An operational failure misses known defects. The completed-review view includes validated reviews with reduced optional coverage.",
  "Unresolved findings are excluded from definitive precision and reported separately. Recall measures the current known-defect inventory.",
  "Role assignments and routing can change together. Per-role results do not isolate causal model or effort effects.",
];

const ratio = (numerator, denominator) => denominator > 0 ? numerator / denominator : null;
const sumBy = (items, read) => items.reduce((sum, item) => sum + read(item), 0);
const evaluationId = (caseId, profileId) => JSON.stringify([caseId, profileId]);

function countSeverity(defects) {
  return Object.fromEntries(SEVERITIES.map((severity) => [severity,
    defects.filter((defect) => defect.severity === severity).length]));
}

function qualityTotals(rows, defects) {
  const completed = rows.filter((row) => row.quality.finalValidated);
  const assessed = rows.filter((row) => row.quality.assessed);
  const found = [...new Set(completed.flatMap((row) => row.quality.delivered.bugIds))];
  const discovered = [...new Set(rows.flatMap((row) => row.quality.discovered.bugIds))];
  const missed = assessed.flatMap((row) => row.quality.missed);
  const suggestions = sumBy(completed, ({ quality }) => quality.delivered.suggestions);
  const unsupported = sumBy(completed, ({ quality }) => quality.delivered.unsupported);
  const knownDefects = sumBy(assessed, ({ quality }) => quality.knownDefectCount);
  const verifier = completed.map(({ quality }) => quality.verifier);
  const pendingDefectMatches = sumBy(assessed, ({ quality }) => quality.pendingDefectMatches);
  const completedKnownDefects = sumBy(completed, ({ quality }) =>
    quality.knownDefectCount - quality.pendingDefectMatches);
  return {
    scoredCases: assessed.length,
    completedReviews: completed.length,
    knownDefects,
    confirmedFinalBugs: found.length,
    confirmedFinalBugIds: found,
    confirmedDiscoveryBugs: discovered.length,
    confirmedFinalBySeverity: countSeverity(found.map((id) => defects.get(id))),
    discoveryBySeverity: countSeverity(discovered.map((id) => defects.get(id))),
    severeMisses: missed.filter(isSevere).length,
    missedBySeverity: countSeverity(missed),
    knownDiscoveryMisses: sumBy(rows, ({ quality }) => quality.discoveredMisses.length),
    novelFinalBugs: sumBy(rows, ({ quality }) => quality.novelFinalBugs.length),
    usefulSuggestions: suggestions,
    unsupportedFinalFindings: unsupported,
    unsupportedCandidates: sumBy(rows, ({ quality }) => quality.discovered.unsupported),
    unresolvedFinalFindings: sumBy(completed, ({ quality }) => quality.delivered.unresolved),
    unresolvedCandidates: sumBy(rows, ({ quality }) => quality.discovered.unresolved),
    duplicateFinalFindings: sumBy(completed, ({ quality }) => quality.delivered.duplicates),
    duplicateCandidates: sumBy(rows, ({ quality }) => quality.discovered.duplicates),
    pendingDefectMatches,
    operationalRecall: ratio(found.length, knownDefects - pendingDefectMatches),
    operationalRecallLowerBound: ratio(found.length, knownDefects),
    completedRecall: ratio(found.length, completedKnownDefects),
    precision: ratio(found.length, found.length + unsupported),
    usefulPrecision: ratio(found.length + suggestions, found.length + suggestions + unsupported),
    falsePositivesPerPR: ratio(unsupported, assessed.length),
    verifier: {
      dispositionCompleteReviews: verifier.filter((score) => score.dispositionComplete).length,
      validRejected: sumBy(verifier, (score) => score.validRejected),
      unsupportedAccepted: sumBy(verifier, (score) => score.unsupportedAccepted),
      severeRetained: sumBy(verifier, (score) => score.severeRetained),
      severeLost: sumBy(verifier, (score) => score.severeLost),
      unresolved: sumBy(verifier, (score) => score.unresolved),
    },
  };
}

function caseRow(caseEntry, evaluation, attempts, ledger, context) {
  const { defects, judgments, routing } = context;
  const size = caseEntry.size?.label ?? null;
  const quality = scoreQuality(evaluation, [...defects.values()].filter((defect) =>
    defect.caseId === caseEntry.id), judgments);
  return {
    caseId: caseEntry.id,
    number: caseEntry.number ?? null,
    url: caseEntry.url ?? null,
    size,
    status: evaluation.status,
    reason: evaluation.reason ?? null,
    changedLines: caseEntry.size?.changedLines ?? null,
    touchedFiles: caseEntry.size?.touchedFiles ?? null,
    classification: scoreClassification(evaluation, routing.get(caseEntry.id)),
    stages: (evaluation.aggregate?.reviewers ?? []).map(({ reviewer, status, reason }) =>
      ({ reviewer, status, ...(reason ? { reason } : {}) })),
    measuredWallMs: evaluation.durationMs ?? null,
    reliability: summarizeInvocations(attempts),
    cost: summarizeCost(ledger),
    quality,
  };
}

function roleStatus(role, rows, attempts, ledger) {
  const roleAttempts = attempts.filter((attempt) => attempt.stage === role);
  const valid = rows.filter((row) =>
    (role === "classifier" && row.classification.usable) ||
    (role === "general-reviewer" && row.quality.finalValidated) ||
    row.stages.some((stage) => stage.reviewer === role && stage.status === "valid"));
  const discovered = new Set(rows.flatMap((row) => row.quality.byRole[role]?.bugIds ?? []));
  const specialist = role !== "classifier" && role !== "general-reviewer";
  return {
    assessed: valid.length > 0,
    exercisedCases: new Set(roleAttempts.map((attempt) => attempt.caseId)).size,
    validCases: valid.length,
    selectedCases: specialist
      ? rows.filter((row) => row.classification.selected.includes(role)).length : null,
    skippedCases: specialist ? rows.filter((row) =>
      row.classification.usable && !row.classification.selected.includes(role)).length : null,
    confirmedCandidateBugs: specialist ? discovered.size : null,
    unsupportedCandidates: specialist
      ? sumBy(rows, (row) => row.quality.byRole[role]?.unsupported ?? 0) : null,
    usefulSuggestions: specialist
      ? sumBy(rows, (row) => row.quality.byRole[role]?.suggestions ?? 0) : null,
    unresolvedCandidates: specialist
      ? sumBy(rows, (row) => row.quality.byRole[role]?.unresolved ?? 0) : null,
    reliability: summarizeInvocations(roleAttempts),
    cost: summarizeCost(ledger.filter((entry) => entry.stage === role)),
  };
}

function costPer(cost, denominator) {
  return cost === null ? null : ratio(cost, denominator);
}

function summarizeRoster(profile, cases, evaluations, attempts, ledger, context) {
  attempts = attempts.filter((attempt) => (attempt.phase ?? "primary") === "primary" &&
    attempt.profileId === profile.id);
  ledger = ledger.filter((entry) => entry.phase === "primary" && entry.profileId === profile.id);
  const rows = cases.map((caseEntry) => {
    const evaluation = evaluations.get(evaluationId(caseEntry.id, profile.id)) ??
      { caseId: caseEntry.id, profileId: profile.id, status: "pending" };
    return caseRow(caseEntry, evaluation,
      attempts.filter((attempt) => attempt.caseId === caseEntry.id),
      ledger.filter((entry) => entry.caseId === caseEntry.id), context);
  });
  const statusCounts = Object.fromEntries(STATUSES.map((status) =>
    [status, rows.filter((row) => row.status === status).length]));
  const quality = qualityTotals(rows, context.defects);
  const cost = summarizeCost(ledger);
  const sizeSummaries = [...new Set(rows.map((row) => row.size))].map((size) => {
    const cohort = rows.filter((row) => row.size === size);
    const cohortIds = new Set(cohort.map((row) => row.caseId));
    return {
      size,
      cases: cohort.length,
      quality: qualityTotals(cohort, context.defects),
      cost: summarizeCost(ledger.filter((entry) => cohortIds.has(entry.caseId))),
    };
  });
  return {
    id: profile.id,
    name: profile.name,
    hypothesis: profile.hypothesis,
    cases: rows,
    statusCounts,
    completionRate: ratio(quality.completedReviews, quality.scoredCases),
    sizeSummaries,
    quality,
    classification: {
      usable: rows.filter((row) => row.classification.usable).length,
      assessed: rows.filter((row) => row.classification.assessed).length,
      falseLegitimacyBlocks: rows.filter((row) => row.classification.falseLegitimacyBlock).length,
      missedRequired: sumBy(rows, (row) => row.classification.missedRequired?.length ?? 0),
      spuriousRouting: sumBy(rows, (row) => row.classification.spurious?.length ?? 0),
      overlapScored: false,
    },
    cost,
    recoveryCost: summarizeCost(ledger.filter((entry) => entry.invocation > 1)),
    additionalWorkCost: summarizeCost(ledger.filter((entry) =>
      entry.invocation > 1 || entry.retry === true || entry.repair === true)),
    costPerLogicalEvaluation: costPer(cost.totalUsd, quality.scoredCases),
    costPerSuccessfulReviewIncludingFailures: costPer(cost.totalUsd, quality.completedReviews),
    costPerConfirmedFinalDefect: costPer(cost.totalUsd, quality.confirmedFinalBugs),
    reliability: summarizeInvocations(attempts),
    roles: Object.fromEntries(ROLES.map((role) => [role,
      { ...profile.roles[role], ...roleStatus(role, rows, attempts, ledger) }])),
  };
}

function delta(challenger, reference) {
  return challenger === null || reference === null ? null : challenger - reference;
}

function pairAgainst(reference, challenger) {
  return challenger.cases.map((row, index) => {
    const control = reference.cases[index];
    const scored = control.quality.assessed && row.quality.assessed;
    return {
      caseId: row.caseId,
      referenceStatus: control.status,
      challengerStatus: row.status,
      additionalBugs: scored ? row.quality.delivered.bugIds.length - control.quality.delivered.bugIds.length : null,
      additionalUnsupported: scored ? row.quality.delivered.unsupported - control.quality.delivered.unsupported : null,
      additionalSevereMisses: scored ? row.quality.missed.filter(isSevere).length -
        control.quality.missed.filter(isSevere).length : null,
      costDifferenceUsd: delta(row.cost.totalUsd, control.cost.totalUsd),
    };
  });
}

function compareCostsAndQuality(rosters) {
  const ready = rosters.filter((roster) => roster.quality.scoredCases === roster.cases.length &&
    roster.cost.totalUsd !== null && roster.quality.operationalRecall !== null &&
    roster.quality.unresolvedFinalFindings === 0);
  return rosters.map((roster) => ({
    id: roster.id,
    costUsd: roster.cost.totalUsd,
    knownCostUsd: roster.cost.knownUsd,
    costKind: roster.cost.kind,
    recall: roster.quality.operationalRecall,
    precision: roster.quality.precision,
    completionRate: roster.completionRate,
    severeMisses: roster.quality.severeMisses,
    paretoCostRecall: ready.length !== rosters.length ? null : !ready.some((other) =>
      other.cost.totalUsd <= roster.cost.totalUsd &&
      other.quality.operationalRecall >= roster.quality.operationalRecall &&
      (other.cost.totalUsd < roster.cost.totalUsd ||
        other.quality.operationalRecall > roster.quality.operationalRecall)),
  }));
}

function summarizePublicPrices(manifest, catalog) {
  const models = new Set(profilePairs(manifest).map(({ model }) => model));
  return [...models].map((model) => {
    const record = catalog[model];
    if (!record) return { model, ordinaryEndpointCount: null };
    const endpoints = qualifyPublicEndpoints(record, model, manifest.priceCap);
    const example = endpoints.find((entry) => entry.tag === record.exampleTag) ?? endpoints[0];
    const quote = (value) => Number((Number(value) * 1_000_000).toPrecision(12));
    return {
      model,
      source: record.source,
      observedOn: record.observedOn,
      ordinaryEndpointCount: endpoints.length,
      ...(example && {
        endpoint: example.tag,
        provider: example.provider_name,
        prompt: quote(example.pricing.prompt),
        completion: quote(example.pricing.completion),
        request: Number(example.pricing.request ?? 0),
      }),
    };
  });
}

function observedPolicy(ledger, manifest) {
  const entries = ledger.filter((entry) => entry.httpAttempt !== null);
  const profiles = new Map(manifest.profiles.map((profile) => [profile.id, profile]));
  const excluded = entries.filter((entry) =>
    manifest.excludedModels.includes(entry.requestedModel) ||
    manifest.excludedModels.includes(entry.resolvedModel));
  const plannedPrimary = entries.filter((entry) => entry.phase === "primary" && entry.onWireSettings);
  const { priceCap } = manifest;
  const hasLegacyRoutingEvidence = (entry) => entry.requireParameters === undefined &&
    entry.priceCap != null && (priceCap != null || entry.phase === "preflight");
  return {
    observedHttpAttempts: entries.length,
    missingOnWireSettings: entries.filter((entry) =>
      !entry.onWireSettings || (entry.requireParameters !== true && !hasLegacyRoutingEvidence(entry))).length,
    modelEffortMismatches: plannedPrimary.filter((entry) => {
      const expected = profiles.get(entry.profileId)?.roles[entry.stage];
      return expected?.model !== entry.requestedModel || expected?.reasoning_effort !== entry.reasoningEffort;
    }).length,
    excludedModelAttempts: excluded.length,
    excludedPreflights: excluded.filter((entry) => entry.phase === "preflight").length,
    ...(priceCap == null ? {} : { priceCapMismatches: entries.filter((entry) => entry.priceCap != null &&
      Object.entries(priceCap).some(([key, value]) => entry.priceCap[key] !== value)).length }),
  };
}

function buildBenchmarkReport({
  manifest, cases = [], evaluations = [], attempts = [], inventory = null, adjudication = null,
  wallTimeMs = null, corpusVersion = null, eligibility = null, rates = [], reconciledCosts = {},
  catalog = loadPublicCatalog(),
} = {}) {
  validateProfiles(manifest);
  const caseIndex = uniqueIndex(cases, ({ id }) => id, "case ID");
  const profileIds = new Set(manifest.profiles.map(({ id }) => id));
  const context = buildJudgments(cases, evaluations, inventory, adjudication);
  const evaluationIndex = uniqueIndex(evaluations, (evaluation) => {
    if (!caseIndex.has(evaluation.caseId) || !profileIds.has(evaluation.profileId) ||
        !STATUSES.includes(evaluation.status)) throw new Error("invalid benchmark evaluation");
    return evaluationId(evaluation.caseId, evaluation.profileId);
  }, "case/profile evaluation");
  const ledger = buildLedger(attempts, { rates, reconciledCosts });
  const rosters = manifest.profiles.map((profile) =>
    summarizeRoster(profile, cases, evaluationIndex, attempts, ledger, context));
  const reference = rosters.find((roster) => roster.id === "R0");
  const phases = [...new Set(ledger.map((entry) => entry.phase))];
  return {
    version: 1,
    baselineCommit: manifest.baselineCommit,
    profilesVersion: manifest.version,
    inventoryVersion: inventory?.version ?? null,
    corpusVersion,
    corpus: cases.map(({ id, number, url, head, base, mergeBase, hashes, size, verification,
      limitations }) => ({ id, number, url, head, base, mergeBase, hashes, size, verification, limitations })),
    eligibility,
    priceReference: manifest.priceReference,
    ...(manifest.priceCap == null ? {} : { priceCap: manifest.priceCap }),
    unitPrices: summarizePublicPrices(manifest, catalog),
    knownExclusions: manifest.exclusions ?? manifest.excludedModels,
    measuredFullRunWallMs: wallTimeMs,
    observedPolicy: observedPolicy(ledger, manifest),
    accounting: {
      total: summarizeCost(ledger),
      byPhase: Object.fromEntries(phases.map((phase) =>
        [phase, summarizeCost(ledger.filter((entry) => entry.phase === phase))])),
      reliability: summarizeInvocations(attempts),
      ledger,
    },
    adjudication: {
      distinctClaims: context.packet.findings.length,
      judgedClaims: context.judgments.size,
      unresolvedClaims: context.packet.findings.filter(({ id }) =>
        !context.judgments.has(id) || context.judgments.get(id).verdict === "unresolved").length,
      judgments: [...context.judgments.values()],
      routing: [...context.routing.values()],
    },
    rosters,
    priceAndQuality: compareCostsAndQuality(rosters),
    pairedAgainstR0: Object.fromEntries(rosters.filter((roster) => roster.id !== "R0")
      .map((roster) => [roster.id, pairAgainst(reference, roster)])),
    decisionRule: DECISION_RULE,
    limitations: LIMITATIONS,
  };
}

module.exports = { buildBenchmarkReport, buildBlindPacket, renderBenchmarkReport };
