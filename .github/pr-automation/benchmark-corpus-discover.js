"use strict";

const fs = require("node:fs");
const { filesAt, git, sizeOf } = require("./benchmark-corpus");

const FIX = /^fix(?:\([^)]+\))?!?:/i;
const REGRESSION = /\b(?:regression|regressed|follow[- ]?up)\b/i;
const PR_LINK = /(?:https:\/\/github\.com\/Devolutions\/IronRDP\/pull\/|#)(\d+)\b/gi;
const REPOSITORY = "Devolutions/IronRDP";
const INSTANT = /^\d{4}-\d{2}-\d{2}T(?:[01]\d|2[0-3]):[0-5]\d:[0-5]\d(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/;

function instant(value) {
  if (typeof value !== "string" || !INSTANT.test(value)) return NaN;
  const day = value.slice(0, 10);
  const midnight = new Date(day);
  if (!Number.isFinite(midnight.getTime()) || midnight.toISOString().slice(0, 10) !== day) return NaN;
  return Date.parse(value);
}

function lead(pr, original, correction, kind) {
  return {
    number: pr.number, repository: REPOSITORY, head: original.oid, cutoff: original.committedDate,
    baseRef: pr.baseRefOid, mergeCommit: pr.mergeCommit.oid, correction: correction.oid,
    correctionTitle: correction.messageHeadline, title: pr.title, kind,
  };
}

function discover(pullRequests, history, corroborated = []) {
  const target = new Map(pullRequests.filter((pr) => pr.baseRefName === "master" && pr.mergeCommit)
    .map((pr) => [pr.number, pr]));
  const candidates = new Map();
  for (const pr of target.values()) {
    if (pr.commits.totalCount !== pr.commits.nodes.length) continue;
    const sequence = pr.commits.nodes.map(({ commit }) => commit);
    const correction = sequence.slice(1).find((commit) => FIX.test(commit.messageHeadline));
    const original = sequence.find((commit) => commit.oid === correction?.parents.nodes[0]?.oid);
    if (original) candidates.set(pr.number, lead(pr, original, correction, "in-pr"));
  }
  for (const correction of history) {
    const { title, body, date, number: correctivePr } = correction;
    if (!FIX.test(title) && !REGRESSION.test(title + " " + body)) continue;
    const correctedAt = instant(date);
    if (!Number.isFinite(correctedAt)) continue;
    for (const match of (title.replace(/\(#\d+\)$/, "") + " " + body).matchAll(PR_LINK)) {
      const number = Number(match[1]);
      const pr = target.get(number);
      if (!pr || number === correctivePr || candidates.has(number)) continue;
      const original = pr.commits.nodes.at(-1)?.commit;
      if (!original || original.oid !== pr.headRefOid) continue;
      if (!(instant(original.committedDate) < correctedAt && instant(pr.mergedAt) < correctedAt)) continue;
      candidates.set(number, lead(pr, original, { ...correction, messageHeadline: title }, "later-fix"));
    }
  }
  for (const entry of corroborated) {
    if (candidates.has(entry.number)) throw new Error("Corroborated lead repeats PR #" + entry.number);
    candidates.set(entry.number, entry);
  }
  return [...candidates.values()].sort((a, b) => a.number - b.number);
}

function sizeCandidates(source, candidates) {
  return candidates.map((entry) => {
    try {
      const { head, cutoff, baseRef } = entry;
      const base = entry.base ?? git(source, ["rev-list", "--first-parent", "-1", "--before=" + cutoff, baseRef])
        .toString("ascii").trim();
      if (!base) return { ...entry, unavailable: "no cutoff-safe base on the recorded target lineage" };
      const mergeBase = git(source, ["merge-base", "--all", base, head]).toString("ascii").trim();
      if (mergeBase.length !== 40) return { ...entry, unavailable: "comparison lacks a unique merge base" };
      const files = filesAt(source, mergeBase, head);
      if (!files.length) return { ...entry, unavailable: "empty original comparison" };
      const baseProvenance = entry.exception ? "exact recorded GitHub PR base" : base === baseRef
        ? "recorded GitHub PR base" : "last cutoff-safe first-parent ancestor of the recorded GitHub PR base";
      return { ...entry, base, mergeBase, size: sizeOf(files), baseProvenance };
    } catch (error) {
      return { ...entry, unavailable: error.stderr?.toString("utf8").split(/\r?\n/)[0] || error.message };
    }
  });
}

function parseHistory(text) {
  return text.split("\x1e").slice(1).map((record) => {
    const [oid, date, title, body] = record.split("\x1f");
    return { oid, date, title, body, number: Number(title.match(/\(#(\d+)\)$/)?.[1]) };
  });
}

if (require.main === module) {
  const [source, historyFile, corroboratedFile, ...pages] = process.argv.slice(2);
  if (!source || !historyFile || !corroboratedFile || pages.length === 0) {
    process.exitCode = 2;
    console.error("Usage: node benchmark-corpus-discover.js <git-source> <first-parent-log> <corroborated.json> <search-page.json>...");
  } else {
    const readJson = (filename) => JSON.parse(fs.readFileSync(filename, "utf8"));
    const pullRequests = pages.flatMap((file) => readJson(file).data.search.nodes);
    const history = parseHistory(fs.readFileSync(historyFile, "utf8"));
    const candidates = discover(pullRequests, history, readJson(corroboratedFile));
    console.log(JSON.stringify(sizeCandidates(source, candidates), null, 2));
  }
}

module.exports = { discover, parseHistory, sizeCandidates };
