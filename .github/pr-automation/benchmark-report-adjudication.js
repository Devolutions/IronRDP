"use strict";

const { createHash } = require("node:crypto");

const VERDICTS = new Set(["bug", "suggestion", "unsupported", "unresolved"]);
const VALIDATED_FINAL = new Set(["complete", "partial"]);

function blindFinding(caseId, finding) {
  // Keep only the claim needed for independent evaluation. Provenance and multiplicity stay out
  // of the packet even when the same claim appears at several layers or across several rosters.
  const claim = {
    caseId,
    path: finding.path,
    startLine: finding.start_line,
    endLine: finding.end_line,
    title: finding.title,
    rationale: finding.rationale,
    references: finding.references?.length > 0 ? finding.references : undefined,
  };
  const id = createHash("sha256").update(JSON.stringify(claim)).digest("hex");
  return { id, ...claim };
}

function claims(evaluation) {
  const candidates = (evaluation.aggregate?.reviewers ?? [])
    .filter((review) => review.status === "valid")
    .flatMap(({ reviewer, findings }) => findings.map((finding) => ({
      reviewer, finding, blind: blindFinding(evaluation.caseId, finding),
    })));
  const final = VALIDATED_FINAL.has(evaluation.status) ? evaluation.final : null;
  const findings = (final?.findings ?? []).map((finding) => ({
    finding, blind: blindFinding(evaluation.caseId, finding),
  }));
  return { candidates, findings, final: final != null };
}

function buildBlindPacket(evaluations = []) {
  const deduplicated = new Map();
  for (const evaluation of evaluations) {
    const { candidates, findings } = claims(evaluation);
    for (const { blind } of [...candidates, ...findings]) deduplicated.set(blind.id, blind);
  }
  return {
    version: 1,
    findings: [...deduplicated.values()].sort((a, b) => a.id.localeCompare(b.id)),
  };
}

function uniqueIndex(items, key, description) {
  const index = new Map();
  for (const item of items) {
    const id = key(item);
    if (typeof id !== "string" || id.length === 0 || index.has(id)) {
      throw new Error(`invalid or duplicate ${description}`);
    }
    index.set(id, item);
  }
  return index;
}

function issueIds(judgment) {
  return [judgment.issueId, ...(judgment.additionalIssueIds ?? [])];
}

function buildJudgments(cases, evaluations, inventory, adjudication) {
  const caseIds = new Set(cases.map(({ id }) => id));
  if (inventory != null && (inventory.version === undefined || !Array.isArray(inventory.defects))) {
    throw new Error("known defects require a versioned inventory");
  }
  const defects = uniqueIndex(inventory?.defects ?? [], ({ id }) => id, "inventory issue");
  if ([...defects.values()].some((defect) => !caseIds.has(defect.caseId))) {
    throw new Error("issue inventory refers to an unknown case");
  }
  const judgments = uniqueIndex(adjudication?.judgments ?? [], ({ id }) => id, "finding judgment");
  if (judgments.size > 0 && (inventory == null || adjudication.inventoryVersion !== inventory.version)) {
    throw new Error("adjudication and issue inventory versions differ");
  }
  const packet = buildBlindPacket(evaluations);
  const packetCases = new Map(packet.findings.map((finding) => [finding.id, finding.caseId]));
  for (const judgment of judgments.values()) {
    if (!packetCases.has(judgment.id) || !VERDICTS.has(judgment.verdict) ||
        typeof judgment.rationale !== "string" || judgment.rationale.trim() === "" ||
        judgment.source == null) {
      throw new Error("adjudication has an unknown finding, verdict, or missing rationale or source");
    }
    if (judgment.additionalIssueIds !== undefined &&
        (judgment.verdict !== "bug" || !Array.isArray(judgment.additionalIssueIds) ||
          new Set(issueIds(judgment)).size !== issueIds(judgment).length)) {
      throw new Error("additional defects require distinct confirmed issues");
    }
    if ((judgment.verdict === "bug" || (judgment.verdict === "unresolved" && judgment.issueId)) &&
        issueIds(judgment).some((id) => defects.get(id)?.caseId !== packetCases.get(judgment.id))) {
      throw new Error("adjudicated issue must belong to the same case's current inventory");
    }
  }
  const routing = uniqueIndex(adjudication?.routing ?? [], ({ caseId }) => caseId, "routing judgment");
  for (const [caseId, expected] of routing) {
    if (!caseIds.has(caseId) || typeof expected.legitimate !== "boolean" ||
        !Array.isArray(expected.requiredReviewers) || !Array.isArray(expected.allowedReviewers) ||
        expected.requiredReviewers.some((reviewer) => !expected.allowedReviewers.includes(reviewer)) ||
        typeof expected.rationale !== "string" || expected.rationale.trim() === "" ||
        expected.source == null) {
      throw new Error("invalid independently judged classifier routing");
    }
  }
  return { defects, judgments, routing, packet };
}

function judgmentsForClaims(items, judgments) {
  return items.map((item) => ({
    ...item,
    judgment: judgments.get(item.blind.id) ?? { verdict: "unresolved" },
  }));
}

function deduplicateClaims(items) {
  const seen = new Set();
  let duplicates = 0;
  const result = { bug: [], suggestion: [], unsupported: [], unresolved: [] };
  for (const { blind, judgment } of items) {
    const groups = judgment.verdict === "bug"
      ? issueIds(judgment) : [judgment.issueId ?? judgment.groupId ?? blind.id];
    for (const group of groups) {
      const key = judgment.verdict + ":" + group;
      if (seen.has(key)) duplicates += 1;
      else {
        seen.add(key);
        result[judgment.verdict].push(group);
      }
    }
  }
  return {
    bugIds: result.bug,
    suggestions: result.suggestion.length,
    unsupported: result.unsupported.length,
    unresolved: result.unresolved.length,
    duplicates,
  };
}

function scoreVerification(evaluation, candidates, findings, finalValidated, defects) {
  if (!finalValidated) return null;
  function key(reviewer, findingId) {
    return JSON.stringify([reviewer, findingId]);
  }
  const accepted = new Set(findings.flatMap(({ finding }) =>
    (finding.sources ?? []).map((source) => key(source.reviewer, source.finding_id))));
  const dispositions = evaluation.candidateDispositions;
  const explicit = new Map((dispositions ?? []).map((entry) =>
    [key(entry.reviewer, entry.finding_id), entry.disposition]));
  const found = new Set(findings.filter(({ judgment }) => judgment.verdict === "bug")
    .flatMap(({ judgment }) => issueIds(judgment)));
  const severeCandidates = new Set();
  const score = {
    candidateCount: candidates.length,
    retained: 0,
    rejected: 0,
    validRejected: 0,
    validBugsRejected: 0,
    unsupportedAccepted: 0,
    unresolved: 0,
    severeRetained: 0,
    severeLost: 0,
    dispositionComplete: !Array.isArray(dispositions) ? true : explicit.size === candidates.length,
    accepted: Array.isArray(dispositions) ? 0 : null,
    refined: Array.isArray(dispositions) ? 0 : null,
  };

  for (const { reviewer, finding, judgment } of candidates) {
    const findingKey = key(reviewer, finding.id);
    const isRetained = accepted.has(findingKey);
    const disposition = explicit.get(findingKey);
    if (Array.isArray(dispositions)) {
      if (disposition === "accepted") score.accepted += 1;
      if (disposition === "refined") score.refined += 1;
      const validDisposition = isRetained
        ? disposition === "accepted" || disposition === "refined" : disposition === "rejected";
      score.dispositionComplete &&= validDisposition;
    }
    if (isRetained) score.retained += 1;
    else score.rejected += 1;
    if (judgment.verdict === "unresolved") score.unresolved += 1;
    if (judgment.verdict === "unsupported" && isRetained) score.unsupportedAccepted += 1;
    if ((judgment.verdict === "bug" || judgment.verdict === "suggestion") && !isRetained) {
      score.validRejected += 1;
      if (judgment.verdict === "bug") score.validBugsRejected += 1;
    }
    if (judgment.verdict === "bug") {
      for (const id of issueIds(judgment)) if (isSevere(defects.get(id))) severeCandidates.add(id);
    }
  }
  for (const issueId of severeCandidates) {
    if (found.has(issueId)) score.severeRetained += 1;
    else score.severeLost += 1;
  }
  return score;
}

function isSevere(defect) {
  return defect?.severity === "critical" || defect?.severity === "high";
}

function scoreQuality(evaluation, caseDefects, judgments) {
  const { candidates, findings, final } = claims(evaluation);
  const judgedCandidates = judgmentsForClaims(candidates, judgments);
  const judgedFindings = judgmentsForClaims(findings, judgments);
  const discovered = deduplicateClaims(judgedCandidates);
  const delivered = deduplicateClaims(judgedFindings);
  const confirmed = new Set(delivered.bugIds);
  const seen = new Set(discovered.bugIds);
  const unresolved = judgedFindings.filter(({ judgment }) => judgment.verdict === "unresolved");
  const unspecifiedMatch = unresolved.some(({ judgment }) => !judgment.issueId && judgment.inventoryMatch !== false);
  const possibleMatches = new Set(unresolved.map(({ judgment }) => judgment.issueId));
  const unmatched = caseDefects.filter((defect) => !confirmed.has(defect.id));
  const pending = unmatched.filter(({ id }) => unspecifiedMatch || possibleMatches.has(id));
  const pendingIds = new Set(pending.map(({ id }) => id));
  const missed = unmatched.filter(({ id }) => !pendingIds.has(id));
  const outcomeScored = evaluation.status !== "pending" &&
    (evaluation.status !== "blocked" || evaluation.classification != null);
  const byRole = Object.fromEntries((evaluation.aggregate?.reviewers ?? [])
    .filter((review) => review.status === "valid")
    .map(({ reviewer }) => [reviewer,
      deduplicateClaims(judgedCandidates.filter((candidate) => candidate.reviewer === reviewer))]));
  return {
    finalValidated: final,
    issueInventoryCount: caseDefects.length,
    knownDefectCount: outcomeScored ? caseDefects.length : 0,
    assessed: outcomeScored,
    pendingDefectMatches: outcomeScored ? pending.length : 0,
    discovered,
    discoveredMisses: outcomeScored ? caseDefects.filter((defect) => !seen.has(defect.id))
      .map(({ id }) => id) : [],
    delivered,
    byRole,
    novelFinalBugs: delivered.bugIds.filter((id) =>
      caseDefects.some((defect) => defect.id === id && defect.novel === true)),
    missed: outcomeScored ? missed.map(({ id, severity }) => ({ id, severity })) : [],
    verifier: scoreVerification(evaluation, judgedCandidates, judgedFindings, final,
      new Map(caseDefects.map((defect) => [defect.id, defect]))),
  };
}

function scoreClassification(evaluation, expected) {
  const classification = evaluation.classification;
  const deterministic = evaluation.deterministicReviewers ?? [];
  const selected = evaluation.selectedReviewers ?? [];
  const result = {
    usable: classification != null,
    assessed: classification != null && expected != null,
    selected,
    required: evaluation.requiredReviewers ?? [],
    modelRequested: evaluation.modelReviewers ?? classification?.specialist_reviewers ?? [],
    deterministicReviewers: deterministic,
    falseLegitimacyBlock: null,
    missedRequired: null,
    spurious: null,
    overlapScored: false,
  };
  if (!result.assessed) return result;
  const legitimate = evaluation.automaticReviewEligible ??
    classification.automatic_review_eligible ?? classification.legitimate ??
    (typeof classification.likely_non_legitimate === "boolean" ? !classification.likely_non_legitimate : null);
  result.falseLegitimacyBlock = legitimate === null ? null : expected.legitimate && !legitimate;
  result.missedRequired = expected.requiredReviewers.filter((reviewer) => !selected.includes(reviewer));
  result.spurious = selected.filter((reviewer) => !expected.allowedReviewers.includes(reviewer));
  return result;
}

module.exports = {
  buildBlindPacket, buildJudgments, isSevere, scoreClassification, scoreQuality, uniqueIndex,
};
