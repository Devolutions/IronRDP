"use strict";

// Review-specific validator handed to the model runtime.
//
// The runtime knows nothing about pull requests: it validates JSON and the output schema, then calls
// this trusted module. Rejections here become bounded repair feedback inside the same conversation,
// so the model can correct a wrong SHA, an unchanged path, an unvalidated line range, a bad protocol
// citation, or a missing candidate disposition without replaying its investigation.
//
// Two outcomes are deliberately different:
//
// - `{ ok: false, reason }` is repairable model output. It may add a content-free `detail`, which
//   repair and the per-attempt diagnostics see in place of the short reason, and repair-only
//   `guidance` quoting trusted identifiers the model must copy.
// - A thrown `VALIDATOR_TERMINAL` error means a trusted input is stale or unavailable. Repair cannot
//   fix that, so the stage fails instead of burning repair attempts.

const fs = require("node:fs");

const { REVIEWER_ORDER, SPECIALIST_FINDING_LIMITS } = require("./routing");
const { MAXIMUM_GITHUB_INTEGER, linesAreInRange, normalizeReviewProse, normalizeText } = require("./validation");
const { corpusFromDirectory, validateProtocolReferences } = require("./validate-protocol-review");
const { normalizeCandidateReview } = require("./validate-candidate-review");
const {
  MAXIMUM_DETAIL_BYTES, MAXIMUM_GUIDANCE_BYTES, validateFinalReview,
} = require("./validate-final-review");

const TERMINAL_CODE = "VALIDATOR_TERMINAL";
const SHA = /^[0-9a-f]{40}$/;
const MAXIMUM_TRUSTED_BYTES = 8 * 1024 * 1024;

// Read from the schemas the model answers to, so a repair baseline is judged by the same rules.
const CANDIDATE_LIMITS = require("./schemas/candidate-review.json").properties.findings;
const FINAL_LIMITS = require("./schemas/final-review.json").properties.findings;
const CANDIDATE_FINDING_ID = new RegExp(CANDIDATE_LIMITS.items.properties.id.pattern);
const MAX_RATIONALE_LENGTH = FINAL_LIMITS.items.properties.rationale.maxLength;
const MAX_TITLE_LENGTH = FINAL_LIMITS.items.properties.title.maxLength;
const DISPOSITION_REVIEWERS = require("./schemas/final-review.json")
  .properties.candidate_dispositions.items.properties.reviewer.enum;

function terminal(reason) {
  const error = new Error(reason);
  error.code = TERMINAL_CODE;
  return error;
}

// The runtime accepts a bounded rejection alphabet and turns anything else into a terminal failure,
// so model-controlled text is scrubbed here instead of costing the stage its repair attempts. The
// optional detail and guidance get the same treatment within their own allowances.
function reject(reason, { detail, guidance } = {}) {
  const scrub = (value, maximumLength) => {
    const text = String(value ?? "")
      .replace(/[^A-Za-z0-9 .,:;()\/_-]/g, " ")
      .replace(/ +/g, " ")
      .trim();
    const start = text.search(/[A-Za-z0-9]/);
    return start === -1 ? "" : text.slice(start, start + maximumLength);
  };
  const optional = (key, value, maximumLength) => {
    const text = value === undefined ? "" : scrub(value, maximumLength);
    return text === "" ? {} : { [key]: text };
  };
  return {
    ok: false,
    reason: scrub(reason, 512) || "the review output was rejected",
    ...optional("detail", detail, MAXIMUM_DETAIL_BYTES),
    ...optional("guidance", guidance, MAXIMUM_GUIDANCE_BYTES),
  };
}

function requireString(metadata, key, pattern) {
  const value = metadata?.[key];
  if (typeof value !== "string" || (pattern && !pattern.test(value))) {
    throw terminal(`validator metadata is missing ${key}`);
  }
  return value;
}

// The pipeline produces these files earlier in the same run, so they are authoritative by origin
// and need no separate integrity check. What they still have to survive is being missing,
// truncated, or replaced by something that is not a readable regular file.
function readTrustedJson(file, label) {
  let raw;
  try {
    const metadata = fs.lstatSync(file);
    if (!metadata.isFile() || metadata.isSymbolicLink() || metadata.size > MAXIMUM_TRUSTED_BYTES) {
      throw new Error("not a trusted regular file");
    }
    raw = fs.readFileSync(file);
  } catch {
    throw terminal(`${label} is unavailable`);
  }
  try {
    return JSON.parse(raw.toString("utf8"));
  } catch {
    throw terminal(`${label} is not valid JSON`);
  }
}

function loadValidationContext(metadata) {
  const file = requireString(metadata, "validation_context_file");
  const context = readTrustedJson(file, "the changed-file manifest");
  if (!Array.isArray(context?.changed_paths) || context.changed_paths.length === 0 ||
      context.changed_lines === null || typeof context.changed_lines !== "object") {
    throw terminal("the changed-file manifest is unusable");
  }
  return context;
}

function loadCorpus(metadata) {
  const directory = requireString(metadata, "corpus_dir");
  const corpusSha = requireString(metadata, "corpus_sha", SHA);
  const corpus = corpusFromDirectory(directory, { expectedCorpusSha: corpusSha });
  if (!corpus.isPinnedTo(corpusSha)) {
    throw terminal("the protocol corpus is unavailable or not pinned to the expected commit");
  }
  return { corpus, corpusSha };
}

// The coarse validators are the authority on acceptance. They report a category, which is correct for
// a failure record but too vague to repair from, so name the offending field when we can.
function diagnoseCandidate(candidate, { expectedSha, reviewer, changedPaths }) {
  if (candidate?.head_sha !== expectedSha) {
    return `head_sha must be exactly ${expectedSha}`;
  }
  if (candidate?.reviewer !== reviewer) {
    return `reviewer must be exactly ${reviewer}`;
  }
  const findings = Array.isArray(candidate?.findings) ? candidate.findings : [];
  for (const [index, finding] of findings.entries()) {
    if (typeof finding?.path !== "string" || !changedPaths.has(finding.path)) {
      return `finding at index ${index} must cite a path changed by this pull request`;
    }
    const linesAreNull = finding.start_line === null && finding.end_line === null;
    const linesAreIntegers = linesAreInRange(finding.start_line, finding.end_line);
    if (!linesAreNull && !linesAreIntegers) {
      return `finding at index ${index} must use lines between 1 and ${MAXIMUM_GITHUB_INTEGER} with end_line at or after start_line, or null lines`;
    }
    if (reviewer !== "protocol" && Array.isArray(finding.references) && finding.references.length > 0) {
      return `finding at index ${index} must not carry protocol references`;
    }
  }
  return "";
}

function diagnoseProtocolReferences(candidate, corpus, corpusSha) {
  for (const [index, finding] of (candidate?.findings ?? []).entries()) {
    if (!Array.isArray(finding?.references) || finding.references.length === 0) {
      return `finding at index ${index} must cite at least one section of the pinned protocol corpus`;
    }
    const result = validateProtocolReferences(finding.references, {
      corpus, expectedCorpusSha: corpusSha,
    });
    if (!result.ok) {
      return `finding at index ${index} cites a protocol section that does not exist in the pinned corpus`;
    }
  }
  return "";
}

// The runtime keeps the model's first response as the repair baseline even when that response failed
// the output schema, so a baseline entry the schema itself rejects is never demanded back: restoring
// it could not pass either. Everything the schema would have accepted still has to survive.
//
// The runtime also reports every earlier parsed candidate, so a finding the model first added during
// an intermediate repair is protected exactly like one it opened with.
function findingCounts(review, identify, distinct) {
  const counts = new Map();
  for (const finding of Array.isArray(review?.findings) ? review.findings : []) {
    const key = identify(finding);
    if (key !== null) counts.set(key, distinct ? 1 : (counts.get(key) ?? 0) + 1);
  }
  return counts;
}

// A validator built before the runtime reported a history still supplies one candidate, so accept
// either shape and let the ordered history win when it is present.
function baselines(previousCandidate, candidates) {
  if (Array.isArray(candidates) && candidates.length !== 0) return candidates;
  return previousCandidate ? [previousCandidate] : [];
}

// A union across repairs is demanded back in full. Every baseline the schema itself rejects is
// already excluded above, so a union that no longer fits the schema means the model has claimed more
// distinct findings than any answer can carry. That cannot be repaired away, and quietly forgetting
// the excess would let a repair drop a finding, so it fails the stage instead.
function requiredFindings(history, { identify, maximum, distinct }) {
  const required = new Map();
  let total = 0;
  for (const baseline of history) {
    const findings = Array.isArray(baseline?.findings) ? baseline.findings : [];
    if (findings.length > maximum) continue;
    for (const [key, count] of findingCounts(baseline, identify, distinct)) {
      const kept = required.get(key) ?? 0;
      if (count <= kept) continue;
      required.set(key, count);
      total += count - kept;
    }
  }
  if (total > maximum) {
    throw terminal("repair accumulated more findings than one review can report");
  }
  return required;
}

function droppedFindings(current, history, { identify, maximum, distinct = false }) {
  const kept = findingCounts(current, identify, distinct);
  const dropped = [];
  for (const [key, count] of requiredFindings(history, { identify, maximum, distinct })) {
    if ((kept.get(key) ?? 0) < count) dropped.push(key);
  }
  return dropped;
}

const candidateIdentity = (finding) =>
  typeof finding?.id === "string" && CANDIDATE_FINDING_ID.test(finding.id) ? finding.id : null;

// Final findings carry no id, so a title identifies them. Repair corrects a citation, a path, or a
// line range, never the issue a finding reports. The title is normalized exactly as the review
// validators do, so a title only they would reject is never protected.
const finalIdentity = (finding) => {
  const title = normalizeReviewProse(finding?.title, MAX_TITLE_LENGTH);
  return title ? title.toLowerCase() : null;
};
const finalRationale = (finding) =>
  normalizeReviewProse(finding?.rationale, MAX_RATIONALE_LENGTH)?.toLowerCase() ?? "";

function preservedCandidateFindings(candidate, history, reviewer) {
  if (history.length === 0) return "";
  const dropped = droppedFindings(candidate, history, {
    identify: candidateIdentity, maximum: SPECIALIST_FINDING_LIMITS[reviewer],
    // The candidate validator rejects a repeated id, so a repair can only ever keep one of them.
    distinct: true,
  });
  return dropped.length === 0
    ? ""
    : "repair must keep every earlier finding; restore the missing findings and correct them instead of removing them";
}

const dispositionKey = (reviewer, findingId) => `${reviewer}\u0000${findingId}`;

// A disposition is only preserved when it names a candidate the validated specialists actually
// produced. The final validator rejects any other one, so repair has to drop it.
function aggregateCandidateKeys(aggregate) {
  const keys = new Set();
  for (const review of Array.isArray(aggregate?.reviewers) ? aggregate.reviewers : []) {
    if (review?.status !== "valid") continue;
    for (const finding of Array.isArray(review.findings) ? review.findings : []) {
      const id = candidateIdentity(finding);
      if (id !== null) keys.add(dispositionKey(review.reviewer, id));
    }
  }
  return keys;
}

function acceptedKeys(review, candidates) {
  const dispositions = review?.candidate_dispositions;
  return new Set((Array.isArray(dispositions) ? dispositions : [])
    .filter((entry) => entry?.disposition === "accepted" || entry?.disposition === "refined")
    .filter((entry) => DISPOSITION_REVIEWERS.includes(entry?.reviewer) &&
      typeof entry?.finding_id === "string" && CANDIDATE_FINDING_ID.test(entry.finding_id))
    .map((entry) => dispositionKey(entry.reviewer, entry.finding_id))
    .filter((key) => candidates.has(key)));
}

function hasDistinctSlots(masks) {
  const owners = new Map();
  function match(index, seen) {
    for (let slots = masks[index]; slots; slots &= slots - 1) {
      const slot = slots & -slots;
      if (seen.has(slot)) continue;
      seen.add(slot);
      if (owners.has(slot) && !match(owners.get(slot), seen)) continue;
      owners.set(slot, index);
      return true;
    }
    return false;
  }
  return masks.every((_, index) => match(index, new Set()));
}

// The schema limits a review to 20 findings, so masks track occupied findings and title occurrences.
// Each choice pairs findings with the same title and rationale with the occurrences of that title
// left after reserving earlier findings. Test both constraints against the same assignment.
function matchesPlaceholders(choices) {
  for (const kind of ["findings", "titles"]) {
    const masks = choices.map((options) => options.reduce((slots, option) => slots | option[kind], 0));
    if (!hasDistinctSlots(masks)) return false;
  }
  choices.sort((left, right) => left.length - right.length);
  const failed = new Set();
  function match(index, occupiedFindings, occupiedTitles) {
    if (index === choices.length) return true;
    const state = `${occupiedFindings}:${occupiedTitles}`;
    if (failed.has(state)) return false;
    for (const choice of choices[index]) {
      const findings = choice.findings & ~occupiedFindings;
      const titles = choice.titles & ~occupiedTitles;
      if (!findings || !titles) continue;
      // Identical findings are interchangeable. The earliest eligible occurrence leaves all later
      // occurrences open for placeholders with higher reservations of the same title.
      if (match(index + 1, occupiedFindings | (findings & -findings),
        occupiedTitles | (titles & -titles))) return true;
    }
    failed.add(state);
    return false;
  }
  return match(0, 0, 0);
}

// Match coexisting placeholders to distinct replacements. A placeholder reserves the titled
// findings from each attempt where the same rationale and occurrence were present. Without
// usable rationale, only coexisting placeholders establish separate findings.
function preservesPlaceholders(review, history) {
  const baselines = [];
  for (const baseline of history) {
    if (!Array.isArray(baseline?.findings) || baseline.findings.length > FINAL_LIMITS.maxItems) continue;
    const placeholders = findingCounts(baseline, (finding) =>
      normalizeText(finding?.title, MAX_TITLE_LENGTH) && !finalIdentity(finding)
        ? finalRationale(finding) : null);
    if (placeholders.size > 0) baselines.push({ titles: findingCounts(baseline, finalIdentity), placeholders });
  }
  if (baselines.length === 0) return true;

  const findings = Array.isArray(review?.findings) ? review.findings : [];
  if (findings.length > FINAL_LIMITS.maxItems) return false;
  if (findings.length >= 32) throw terminal("repair placeholder matching cannot represent this review size");
  const current = new Map();
  let currentCount = 0;
  for (const [index, finding] of findings.entries()) {
    const title = finalIdentity(finding);
    if (!title) continue;
    if (!current.has(title)) current.set(title, { count: 0, rationales: new Map() });
    const entry = current.get(title);
    const rationale = finalRationale(finding);
    entry.count += 1;
    currentCount += 1;
    entry.rationales.set(rationale, (entry.rationales.get(rationale) ?? 0) | (1 << index));
  }

  function match(placeholderCounts) {
    const count = [...placeholderCounts.values()].reduce((total, copies) => total + copies, 0);
    if (count > currentCount) return false;
    const choices = [];
    for (const [rationale, copies] of placeholderCounts) {
      for (let occurrence = 1; occurrence <= copies; occurrence++) {
        const observed = baselines.filter((earlier) => (earlier.placeholders.get(rationale) ?? 0) >= occurrence);
        const eligible = [];
        let titleOffset = 0;
        for (const [title, entry] of current) {
          const reserved = Math.max(...observed.map((earlier) => earlier.titles.get(title) ?? 0));
          if (reserved < entry.count) {
            const titles = ((1 << entry.count) - (1 << reserved)) << titleOffset;
            for (const [currentRationale, matches] of entry.rationales) {
              if (!rationale || currentRationale === rationale) eligible.push({ findings: matches, titles });
            }
          }
          titleOffset += entry.count;
        }
        choices.push(eligible);
      }
    }
    return matchesPlaceholders(choices);
  }

  // Usable rationales identify replacements across the whole history. Missing rationales only
  // require separate slots alongside the findings they coexisted with in an individual attempt.
  const usable = new Map();
  for (const baseline of baselines) {
    if ([...baseline.titles].some(([title, count]) => (current.get(title)?.count ?? 0) < count)) return false;
    for (const [rationale, count] of baseline.placeholders) {
      if (rationale) usable.set(rationale, Math.max(count, usable.get(rationale) ?? 0));
    }
  }
  return match(usable) && baselines.every(({ placeholders }) => !placeholders.has("") || match(placeholders));
}

function preservedFinalFindings(review, history, candidates) {
  if (history.length === 0) return "";
  const current = acceptedKeys(review, candidates);
  const withdrawn = history.some((baseline) =>
    [...acceptedKeys(baseline, candidates)].some((key) => !current.has(key)));
  if (withdrawn) {
    return "repair must not reject a candidate it previously accepted or refined; correct the finding instead";
  }
  if (!preservesPlaceholders(review, history)) {
    return "repair must replace placeholder titles and keep each finding with its usable rationale";
  }
  const dropped = droppedFindings(review, history, {
    identify: finalIdentity, maximum: FINAL_LIMITS.maxItems,
  });
  return dropped.length === 0
    ? ""
    : "repair must keep every earlier finding; restore the one it dropped and correct it instead of replacing it";
}

function validateSpecialist(candidate, { metadata, previousCandidate, candidates } = {}) {
  if (metadata?.stage !== "specialist") throw terminal("validator metadata is not a specialist stage");
  const reviewer = requireString(metadata, "reviewer");
  if (!REVIEWER_ORDER.includes(reviewer)) throw terminal("validator metadata names an unknown reviewer");
  const expectedSha = requireString(metadata, "expected_sha", SHA);
  const context = loadValidationContext(metadata);
  const changedPaths = new Set(context.changed_paths);

  const preserved = preservedCandidateFindings(
    candidate, baselines(previousCandidate, candidates), reviewer);
  if (preserved) return reject(preserved);

  const result = normalizeCandidateReview(candidate, {
    expectedSha,
    expectedReviewer: reviewer,
    changedPaths: context.changed_paths,
    changedLines: context.changed_lines,
  });
  if (!result.ok) {
    return reject(diagnoseCandidate(candidate, {
      expectedSha, reviewer, changedPaths,
    }) || result.reason);
  }

  if (reviewer === "protocol") {
    const { corpus, corpusSha } = loadCorpus(metadata);
    const diagnosis = diagnoseProtocolReferences(result.value, corpus, corpusSha);
    if (diagnosis) return reject(diagnosis);
  }
  return { ok: true };
}

function validateGeneral(review, { metadata, previousCandidate, candidates } = {}) {
  if (metadata?.stage !== "general") throw terminal("validator metadata is not a general stage");
  const expectedSha = requireString(metadata, "expected_sha", SHA);
  const context = loadValidationContext(metadata);
  const aggregate = readTrustedJson(
    requireString(metadata, "aggregate_file"),
    "the validated specialist findings",
  );

  const preserved = preservedFinalFindings(
    review, baselines(previousCandidate, candidates), aggregateCandidateKeys(aggregate),
  );
  if (preserved) return reject(preserved);

  const result = validateFinalReview(review, {
    expectedSha,
    changedPaths: context.changed_paths,
    changedLines: context.changed_lines,
    specialistAggregate: aggregate,
  });
  if (result.ok) return { ok: true };

  if (result.reason === "validated specialist findings unavailable") {
    throw terminal("the validated specialist findings are stale or unusable");
  }
  if (review?.head_sha !== expectedSha) {
    return reject(`head_sha must be exactly ${expectedSha}`);
  }
  const changedPaths = new Set(context.changed_paths);
  for (const [index, finding] of (review?.findings ?? []).entries()) {
    if (typeof finding?.path !== "string" || !changedPaths.has(finding.path)) {
      return reject(`finding at index ${index} must cite a path changed by this pull request`);
    }
  }
  return reject(result.reason, result);
}

module.exports = {
  TERMINAL_CODE, validateGeneral, validateSpecialist,
};
