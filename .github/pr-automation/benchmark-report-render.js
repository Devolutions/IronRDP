"use strict";

function printable(value) {
  return String(value ?? "—").replace(/[\r\n]+/g, " ").replaceAll("|", "\\|")
    .replaceAll("<", "&lt;").replaceAll(">", "&gt;");
}

function table(headings, rows) {
  const row = (fields) => `| ${fields.map(printable).join(" | ")} |`;
  return [row(headings), row(headings.map(() => "---")), ...rows.map(row)].join("\n");
}

const usd = (value) => Number.isFinite(value) ? `$${value.toFixed(6)}` : null;
const percent = (value) => Number.isFinite(value) ? `${(100 * value).toFixed(1)}%` : null;
const seconds = (value) => Number.isFinite(value) ? `${(value / 1_000).toFixed(2)} s` : null;
function observedSeconds(metric) {
  const value = seconds(metric.value);
  return value === null ? "unavailable" : metric.complete ? value : `${value} (partial)`;
}

const yesNo = (value) => value === true ? "yes" : value === false ? "no" : null;
const priceRates = ({ prompt, completion, request }) =>
  `$${prompt} per million prompt tokens, $${completion} per million completion tokens, and $${request} per request`;

function renderBenchmarkReport(report) {
  const hasPartialCharges = Number.isFinite(report.accounting.total.partialObservedUsd);
  const lines = [
    "# IronRDP review benchmark",
    "",
    `Reference commit \`${report.baselineCommit}\`. Profiles version ${report.profilesVersion}. ` +
      `Corpus version ${report.corpusVersion ?? "unavailable"}. ` +
      `Issue inventory version ${report.inventoryVersion ?? "unavailable"}.`,
    "",
    `Measured full-run wall time ${seconds(report.measuredFullRunWallMs) ?? "unavailable"}. ` +
      `Experiment spend ${usd(report.accounting.total.totalUsd) ?? "unavailable"} ` +
      `(${report.accounting.total.kind}).`,
    "",
    "## Roster comparison",
    "",
    table(["Roster", "Cohort cost", "Observed cost subtotal", "Cost evidence", "Known-defect recall",
      "Precision", "Severe misses", "Review completion", "Cost–recall Pareto frontier"],
    report.priceAndQuality.map((row) => [row.id, usd(row.costUsd), usd(row.knownCostUsd), row.costKind,
      percent(row.recall), percent(row.precision), row.recall === null ? null : row.severeMisses,
      percent(row.completionRate), yesNo(row.paretoCostRecall)])),
    "",
    ...report.limitations.map((line) => `- ${line}`),
    "",
    "## Accounting by phase",
    "",
    table(["Phase", "Total", "Billed component", "Estimated component",
      ...(hasPartialCharges ? ["Partial observed"] : []), "Unknown charges",
      "Recorded HTTP attempts", "Invocations with missing HTTP diagnostics", "Cost evidence"],
    Object.entries(report.accounting.byPhase).map(([phase, cost]) =>
      [phase, usd(cost.totalUsd), usd(cost.billedUsd), usd(cost.estimatedUsd),
        ...(hasPartialCharges ? [usd(cost.partialObservedUsd)] : []), cost.unknownCharges,
        cost.httpAttempts, cost.potentiallyUnrecordedInvocations, cost.kind])),
    "",
    `Cumulative stage time ${observedSeconds(report.accounting.reliability.cumulativeStageMs)}. ` +
      `Cumulative HTTP time ${observedSeconds(report.accounting.total.cumulativeHttpMs)}. ` +
      `Scheduled outer wait ${observedSeconds(report.accounting.reliability.cumulativeScheduledWaitMs)}. ` +
      `Observed outer wait ${observedSeconds(report.accounting.reliability.cumulativeObservedWaitMs)}.`,
    "",
    `Recorded HTTP attempts with missing request settings ${report.observedPolicy.missingOnWireSettings}. ` +
      `Primary model or effort mismatches ${report.observedPolicy.modelEffortMismatches}. ` +
      (report.observedPolicy.priceCapMismatches === undefined ? "" :
        `Historical price cap mismatches ${report.observedPolicy.priceCapMismatches}. `) +
      `Requests to models excluded from scoring ${report.observedPolicy.excludedModelAttempts}, including ${report.observedPolicy.excludedPreflights} earlier preflight attempts.`,
    "",
    `Distinct finding claims ${report.adjudication.distinctClaims}. ` +
      `Judged ${report.adjudication.judgedClaims}. Unresolved ${report.adjudication.unresolvedClaims}.`,
    "",
    "## Prices and eligibility",
    "",
    ...(report.priceReference?.rates ? [
      `Model-selection price reference (${report.priceReference.model}) is ${priceRates(report.priceReference.rates)}.`,
      "",
    ] : []),
    ...(report.priceCap ? [`Historical runtime price ceiling was ${priceRates(report.priceCap)}.`, ""] : []),
    ...report.knownExclusions.map((exclusion) => typeof exclusion === "string"
      ? `- \`${exclusion}\``
      : `- \`${exclusion.model}\` HTTP ${exclusion.httpStatus}. ${exclusion.evidence?.replace(/\.$/, "") ?? "excluded"}.`),
  ];
  if (Array.isArray(report.unitPrices) && report.unitPrices.length > 0) {
    lines.push("", table(["Requested model", "Example ordinary endpoint", "Input USD/M", "Output USD/M",
      "Flat USD", "Ordinary catalog examples"], report.unitPrices.map((row) => [
      row.model, row.endpoint, row.prompt, row.completion, row.request,
      row.ordinaryEndpointCount ?? row.qualifyingEndpointCount,
    ])), "", "Catalog examples show published prices. Account access and runtime compatibility require preflight.");
  }
  for (const roster of report.rosters) {
    const { classification, quality, reliability, statusCounts } = roster;
    lines.push(
      "",
      `## ${roster.id} ${roster.name ?? ""}`.trimEnd(),
      "",
      roster.hypothesis ?? "",
      "",
      `Complete ${statusCounts.complete}, partial ${statusCounts.partial}, failed ${statusCounts.failed}, ` +
        `blocked ${statusCounts.blocked}, pending ${statusCounts.pending}. Completed-review recall ` +
        `${percent(quality.completedRecall) ?? "undefined"}. ` +
        `${quality.pendingDefectMatches} known defects have pending adjudication matches.`,
      "",
      `Final findings include ${quality.confirmedFinalBugs} confirmed bugs, ${quality.usefulSuggestions} useful ` +
        `suggestions, ${quality.unsupportedFinalFindings} unsupported claims and ${quality.unresolvedFinalFindings} ` +
        `unresolved claims. Specialists surfaced ${quality.confirmedDiscoveryBugs} confirmed bugs and ` +
        `${quality.unsupportedCandidates} unsupported candidates.`,
      "",
      `The verifier rejected ${quality.verifier.validRejected} valid candidates and retained ` +
        `${quality.verifier.unsupportedAccepted} unsupported candidates. It retained ` +
        `${quality.verifier.severeRetained} severe issues raised by specialists and lost ${quality.verifier.severeLost}.`,
      "",
      `Classifier output was usable in ${classification.usable} evaluations. ${classification.assessed} had ` +
        `independent routing judgments with ${classification.falseLegitimacyBlocks} false legitimacy blocks, ` +
        `${classification.missedRequired} missed required selections and ${classification.spuriousRouting} spurious selections.`,
      "",
      `Provider invocations ${reliability.invocations}, first-invocation successes ${reliability.firstInvocationSuccesses}, ` +
        `recovered ${reliability.recovered}, terminal ${reliability.terminal}, exhausted ${reliability.exhausted}, ` +
        `interrupted ${reliability.interrupted}.`,
      "",
      table(["Cost per logical evaluation", "Cost per completed review including failures",
        "Cost per confirmed final defect", "Outer-recovery cost", "Retries and repair incl. outer recovery"], [[usd(roster.costPerLogicalEvaluation),
        usd(roster.costPerSuccessfulReviewIncludingFailures), usd(roster.costPerConfirmedFinalDefect),
        usd(roster.recoveryCost.totalUsd), usd(roster.additionalWorkCost.totalUsd)]]),
      "",
      table(["Case", "Size", "Outcome", "Known defects", "Final bugs", "Unsupported", "Unresolved",
        "Cost", "Unknown charges", "Measured wall time"], roster.cases.map((row) => [
        row.number ?? row.caseId, row.size, row.status, row.quality.issueInventoryCount,
        row.quality.delivered.bugIds.length, row.quality.delivered.unsupported,
        row.quality.delivered.unresolved, usd(row.cost.totalUsd), row.cost.unknownCharges,
        seconds(row.measuredWallMs),
      ])),
      "",
      table(["Size", "Cases", "Completed reviews", "Known-defect recall", "Precision", "Cost", "Unknown charges"],
        roster.sizeSummaries.map((row) => [row.size, row.cases, row.quality.completedReviews,
          percent(row.quality.operationalRecall), percent(row.quality.precision), usd(row.cost.totalUsd),
          row.cost.unknownCharges])),
      "",
      table(["Role", "Requested model", "Effort", "Invocations", "Valid cases", "Assessment", "Cost",
        "Cumulative stage time"], Object.entries(roster.roles).map(([role, row]) => [
        role, row.model, row.reasoning_effort, row.reliability.invocations, row.validCases,
        row.assessed ? "exercised" : "unassessed", usd(row.cost.totalUsd),
        seconds(row.reliability.cumulativeStageMs.value),
      ])),
    );
  }
  for (const [profile, rows] of Object.entries(report.pairedAgainstR0)) {
    lines.push(
      "",
      `## ${profile} compared with R0`,
      "",
      table(["Case", "R0 outcome", `${profile} outcome`, "Additional final bugs", "Additional unsupported",
        "Additional severe misses", "Cost difference USD"], rows.map((row) => [
        row.caseId, row.referenceStatus, row.challengerStatus, row.additionalBugs,
        row.additionalUnsupported, row.additionalSevereMisses, row.costDifferenceUsd?.toFixed(6),
      ])),
    );
  }
  return [...lines, "", "## Decision rule", "", ...report.decisionRule.map((line) => `- ${line}`), ""].join("\n");
}

module.exports = { renderBenchmarkReport };
