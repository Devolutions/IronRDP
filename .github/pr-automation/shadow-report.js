"use strict";

const fs = require("node:fs");
const path = require("node:path");

const CORPUS_ID = "external-corpus-correctness";

function outcomeOf(results, corpus) {
  const outcomes = new Set(results.map(result => {
    if (!["pass", "failure", "infrastructure", "skipped", "flaky", "acquisition-failure"].includes(result.outcome)) {
      return "unknown";
    }
    if (corpus && ["pass", "failure"].includes(result.outcome) && result.acquired !== true) return "unknown";
    return result.outcome;
  }));
  if (!outcomes.size) return "missing";
  if (outcomes.size === 1) return [...outcomes][0];
  if (outcomes.has("flaky") || (outcomes.has("pass") && outcomes.has("failure"))) return "flaky";
  if (outcomes.has("failure")) return "failure";
  if (outcomes.has("pass")) return "pass";
  return "mixed";
}

function analyze(records, merges, results, platform, configuration) {
  const first = new Map();
  const statuses = Object.create(null);
  const attempts = new Set();
  let knownCredits = 0;
  let missingCost = 0;
  for (const record of records) {
    if (record.schema !== 1) throw new Error("Unexpected shadow record version");
    const identity = [record.repository, record.run, record.attempt].join("/");
    if (attempts.has(identity)) continue;
    attempts.add(identity);
    if (record.costCredits !== null) knownCredits += record.costCredits;
    else if (record.status !== "input-unavailable") missingCost++;
    statuses[record.status] = (statuses[record.status] ?? 0) + 1;
    const key = `${record.pr}/${record.head}`;
    const previous = first.get(key);
    if (!previous || record.timestamp < previous.timestamp ||
        (record.timestamp === previous.timestamp && Number(record.attempt) < Number(previous.attempt))) {
      first.set(key, record);
    }
  }

  const rows = [];
  let decisions = 0;
  let selections = 0;
  let estimatedMinutes = 0;
  for (const record of first.values()) {
    const { pr, head, run, attempt, recommendations } = record;
    const finished = Date.parse(record.timestamp) + record.durationMs;
    const merge = merges.find(m => m.pr === pr);
    const mergedAt = merge && Date.parse(merge.mergedAt);
    const timely = !merge || finished < mergedAt;
    const checks = record.eligible.filter(c => c.platform === platform || c.platform === "Windows or Unix client"
      || c.id === CORPUS_ID);
    if (timely && recommendations && checks.length) {
      decisions++;
      const picks = recommendations.filter(p => checks.some(c => c.id === p.id));
      if (picks.length) selections++;
      for (const pick of picks) estimatedMinutes += pick.minutes;
    }
    for (const { id } of checks) {
      const corpus = id === CORPUS_ID;
      const comparable = results.filter(r => Date.parse(r.completedAt) > finished &&
        r.id === id && r.platform === platform &&
        r.configuration === configuration && r.catalogVersion === record.catalogVersion &&
        (!corpus || r.corpusVersion === record.corpusVersion));
      const direct = comparable.filter(r => r.revision === head);
      const proxy = merge?.head === head
        ? comparable.filter(r => r.revision === merge.revision && Date.parse(r.completedAt) > mergedAt) : [];
      const matches = direct.length ? direct : proxy;
      const source = direct.length ? "head" : proxy.length ? "merge" : null;
      const recommendation = recommendations?.find(pick => pick.id === id) ?? null;
      const selected = timely && recommendations ? recommendation !== null : null;
      const outcome = outcomeOf(matches, corpus);
      rows.push({
        pr, head, run, attempt, id, source, selected, recommendation, outcome, results: matches,
        model: record.model, promptVersion: record.promptVersion, catalogVersion: record.catalogVersion,
      });
    }
  }
  const failures = rows.filter(row => row.outcome === "failure");
  return {
    platform, configuration, attempts: attempts.size, statuses, knownCredits, missingCost,
    heads: first.size, decisions, selectionRate: decisions ? selections / decisions : null, estimatedMinutes,
    matched: failures.filter(row => row.selected === true).length,
    missed: failures.filter(row => row.selected === false).length,
    unknown: rows.filter(row => row.selected === null || !["pass", "failure"].includes(row.outcome)).length,
    rows,
  };
}

module.exports = { analyze };

if (require.main === module) {
  const [directory, merges, results, platform, configuration] = process.argv.slice(2);
  if (!["Linux", "Windows", "macOS"].includes(platform) || !configuration) {
    throw new Error("Expected DIRECTORY MERGES.json RESULTS.json PLATFORM CONFIGURATION");
  }
  const read = file => JSON.parse(fs.readFileSync(file, "utf8"));
  const records = fs.readdirSync(directory, { recursive: true })
    .filter(file => path.basename(file) === "shadow.json")
    .map(file => read(path.join(directory, file)));
  if (!records.length) throw new Error("No shadow records found");
  console.log(JSON.stringify(analyze(records, read(merges), read(results), platform, configuration), null, 2));
}
