"use strict";

const {
  MAXIMUM_GITHUB_INTEGER, REPO_PATH, SHA, exactKeys, invalid, linesAreInRange, linesAreValidated,
  normalizeReviewProse, normalizeText, parseJson,
  unicodeLength,
} = require("./validation");
const { REVIEWER_ORDER: REVIEWERS, SPECIALIST_FINDING_LIMITS } = require("./routing");

const SEVERITIES = new Set(["critical", "high", "medium", "low"]);
const FINDING_ID = /^[a-z][a-z0-9-]{0,63}$/;
const PROTOCOL_ID = /^(?:MS|MC)-[A-Z0-9]+$/;
const SECTION = /^[0-9]+(?:\.[0-9]+)*$/;
const FINDING_KEYS = [
  "id", "question", "severity", "path", "start_line", "end_line", "title", "rationale",
  "confidence", "references",
];
const REFERENCE_KEYS = ["protocol_id", "section", "heading"];

function normalizeReference(value) {
  if (!exactKeys(value, REFERENCE_KEYS)) return null;
  const protocolId = normalizeText(value.protocol_id, 40);
  const section = normalizeText(value.section, 80);
  const heading = normalizeText(value.heading, 200);
  if (!protocolId || !PROTOCOL_ID.test(protocolId) || !section || !SECTION.test(section) || !heading) {
    return null;
  }
  return { protocol_id: protocolId, section, heading };
}

function normalizeCandidateReview(raw, {
  expectedSha, expectedReviewer, changedPaths = [], changedLines = {},
} = {}) {
  const value = parseJson(raw);
  if (!exactKeys(value, ["head_sha", "reviewer", "summary", "findings"]) ||
      !SHA.test(value.head_sha) || value.head_sha !== expectedSha ||
      !REVIEWERS.includes(value.reviewer) || value.reviewer !== expectedReviewer ||
      !Array.isArray(value.findings) ||
      value.findings.length > SPECIALIST_FINDING_LIMITS[value.reviewer]) {
    return invalid("invalid candidate review object");
  }

  const summary = normalizeReviewProse(value.summary, 1000);
  if (!summary) return invalid("invalid candidate review summary, include a letter or number");

  const paths = new Set(changedPaths);
  const ids = new Set();
  const findings = [];
  for (const finding of value.findings) {
    if (!exactKeys(finding, FINDING_KEYS)) return invalid("invalid candidate finding");

    const id = normalizeText(finding.id, 64);
    const path = typeof finding.path === "string" ? finding.path : null;
    const title = normalizeReviewProse(finding.title, 200);
    const rationale = normalizeReviewProse(finding.rationale, 1200);
    if (!title || !rationale) return invalid("candidate title and rationale must each include a letter or number");
    if (!id || !FINDING_ID.test(id) || ids.has(id) ||
        typeof finding.question !== "boolean" || !SEVERITIES.has(finding.severity) ||
        path === null || unicodeLength(path) > 300 || path.includes("\\") ||
        !REPO_PATH.test(path) || !paths.has(path) ||
        !Number.isFinite(finding.confidence) || finding.confidence < 0 || finding.confidence > 1 ||
        !Array.isArray(finding.references) || finding.references.length > 5 ||
        (value.reviewer !== "protocol" && finding.references.length !== 0)) {
      return invalid("invalid candidate finding");
    }

    const lineIsAboveGitHubMaximum = [finding.start_line, finding.end_line].some((line) =>
      Number.isSafeInteger(line) && line > MAXIMUM_GITHUB_INTEGER);
    if (lineIsAboveGitHubMaximum) {
      return invalid(`candidate finding lines must be between 1 and ${MAXIMUM_GITHUB_INTEGER}`);
    }
    const linesAreNull = finding.start_line === null && finding.end_line === null;
    const linesAreIntegers = linesAreInRange(finding.start_line, finding.end_line);
    if (!linesAreNull && !linesAreIntegers) return invalid("invalid candidate finding lines");

    const references = [];
    for (const reference of finding.references) {
      const normalized = normalizeReference(reference);
      if (normalized === null) return invalid("invalid candidate finding reference");
      references.push(normalized);
    }

    const locationIsValidated = linesAreNull ||
      linesAreValidated(path, finding.start_line, finding.end_line, changedLines);
    ids.add(id);
    findings.push({
      id,
      question: finding.question,
      severity: finding.severity,
      path,
      start_line: locationIsValidated ? finding.start_line : null,
      end_line: locationIsValidated ? finding.end_line : null,
      title,
      rationale,
      confidence: finding.confidence,
      references,
    });
  }

  const normalized = {
    head_sha: value.head_sha,
    reviewer: value.reviewer,
    summary,
    findings,
  };
  return { ok: true, status: "valid", value: normalized };
}

module.exports = {
  normalizeCandidateReview, validateCandidateReview: normalizeCandidateReview,
};
