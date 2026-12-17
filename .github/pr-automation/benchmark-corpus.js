"use strict";

const fs = require("node:fs");
const path = require("node:path");
const { execFileSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const { analyzeFiles } = require("./deterministic-analysis");

const DIRECTORY = path.join(__dirname, "benchmarks", "corpus-v1");
const REPOSITORY = "Devolutions/IronRDP";
const QUOTAS = { "size/XS": 5, "size/S": 4, "size/M": 3, "size/L": 2, "size/XL": 1, "size/XXL": 1 };
const MAX_EVIDENCE_BYTES = 4 * 1024 * 1024;
const SHA = /^[0-9a-f]{40}$/;
const SHA256 = /^[0-9a-f]{64}$/;
const RANK_VERSION = "ironrdp-corpus-rank-v1";
const ATTRIBUTES_PATH = path.join(__dirname, "evidence-diff-attributes");

function sha256(bytes) {
  return createHash("sha256").update(bytes).digest("hex");
}

function hashJson(value) {
  return sha256(JSON.stringify(value));
}

function rankCandidates(pool, seed, sizeLabel) {
  return pool
    .filter((candidate) => candidate.size?.label === sizeLabel)
    .map((candidate) => ({
      candidate,
      rank: hashJson([RANK_VERSION, seed, candidate.repository, candidate.number, candidate.head]),
    }))
    .sort((left, right) => left.rank.localeCompare(right.rank, "en") || left.candidate.number - right.candidate.number)
    .map(({ candidate }) => candidate);
}

function assert(condition, message) {
  if (!condition) throw new Error(message);
}

function git(directory, args) {
  const env = { ...process.env, GIT_CONFIG_NOSYSTEM: "1", GIT_CONFIG_GLOBAL: process.platform === "win32" ? "NUL" : "/dev/null" };
  return execFileSync("git", ["-C", directory, "-c", "safe.directory=" + path.resolve(directory).replace(/\\/g, "/"),
    "-c", "core.hooksPath=" + env.GIT_CONFIG_GLOBAL,
    "-c", "diff.renames=true", "-c", "diff.renameLimit=10000", ...args], {
    env,
    maxBuffer: 64 * 1024 * 1024,
    windowsHide: true,
    stdio: ["ignore", "pipe", "pipe"],
  });
}

function readJson(directory, filename) {
  return JSON.parse(fs.readFileSync(path.join(directory, filename), "utf8"));
}

function sizeOf(files) {
  const result = analyzeFiles(files, { labelerRules: {} });
  assert(result.ok, "corpus file metadata failed production analysis");
  return { label: result.sizeLabel, changedLines: result.changedLines, touchedFiles: result.touchedFiles };
}

function filesAt(repository, mergeBase, head) {
  assert(SHA.test(mergeBase) && SHA.test(head), "file comparison requires full commit IDs");
  const diff = ["diff", "--no-color", "--no-ext-diff", "--find-renames", "-z"];
  const counts = git(repository, [...diff, "--numstat", mergeBase, head]).toString("utf8").split("\0");
  const names = git(repository, [...diff, "--name-status", mergeBase, head]).toString("utf8").split("\0");
  assert(counts.pop() === "" && names.pop() === "", "unterminated Git file statistics");
  const files = [];
  let countIndex = 0;
  for (let index = 0; index < names.length;) {
    const statusCode = names[index++];
    const firstPath = names[index++];
    const file = { filename: firstPath, status: "modified" };
    if (statusCode.startsWith("R")) {
      file.previous_filename = firstPath;
      file.filename = names[index++];
      file.status = "renamed";
    } else {
      assert(["M", "A", "D", "T"].includes(statusCode), "unsupported Git diff status");
      if (statusCode === "A") file.status = "added";
      if (statusCode === "D") file.status = "removed";
    }
    const match = /^(\d+|-)\t(\d+|-)\t([\s\S]*)$/.exec(counts[countIndex++]);
    assert(match, "Git file statistics are incomplete");
    const [, additions, deletions, statPath] = match;
    if (file.status === "renamed") {
      assert(statPath === "" && counts[countIndex++] === file.previous_filename &&
        counts[countIndex++] === file.filename, "rename statistics disagree with the changed paths");
    } else {
      assert(statPath === file.filename, "file statistics disagree with the changed paths");
    }
    file.additions = additions === "-" ? 0 : Number(additions);
    file.deletions = deletions === "-" ? 0 : Number(deletions);
    files.push(file);
  }
  assert(countIndex === counts.length, "unmatched Git file statistics");
  return files;
}

function evidenceAt(repository, mergeBase, head) {
  assert(SHA.test(mergeBase) && SHA.test(head), "evidence comparison requires full commit IDs");
  const args = ["diff", "--no-color", "--no-ext-diff", "--find-renames"];
  const changedFiles = git(repository, [...args, "--name-status", mergeBase, head]);
  const diff = git(repository, [...args, "--full-index", "--unified=3", mergeBase, head]);
  assert(changedFiles.length > 0, "corpus evidence is empty");
  assert(diff.length <= MAX_EVIDENCE_BYTES, "corpus evidence exceeds the production 4 MiB limit");
  return { changedFiles, diff };
}

function loadCorpus(directory = DIRECTORY) {
  const selection = readJson(directory, "selection.json");
  const cases = readJson(directory, "cases.json");
  const poolBytes = fs.readFileSync(path.join(directory, "pool.json"));
  const pool = JSON.parse(poolBytes.toString("utf8"));
  assert(selection.version === 1 && selection.algorithm === RANK_VERSION &&
    SHA256.test(selection.seed) && SHA.test(selection.sourcePrerequisite), "unsupported corpus selection");
  assert(selection.pool.sha256 === hashJson(pool) && selection.pool.count === pool.length,
    "corpus candidate pool did not match its frozen hash and count");
  assert(selection.casesSha256 === hashJson(cases), "corpus manifest did not match its frozen hash");
  for (const [filename, expected] of Object.entries({
    "heads.bundle": selection.bundleSha256,

  })) {
    assert(SHA256.test(expected) && sha256(fs.readFileSync(path.join(directory, filename))) === expected,
      "corpus artifact did not match its frozen hash: " + filename);
  }
  assert(selection.defectsSha256 === hashJson(readJson(directory, "evaluator/defects.json")),
    "corpus defect inventory did not match its frozen hash");
  assert(selection.evidenceAttributesSha256 === sha256(fs.readFileSync(ATTRIBUTES_PATH, "utf8").replace(/\r\n/g, "\n")),
    "corpus evidence attributes did not match their frozen hash");
  assert(cases.length === Object.values(QUOTAS).reduce((left, right) => left + right),
    "corpus has the wrong number of cases");
  assert(new Set(cases.map((row) => row.number)).size === cases.length, "corpus repeats an originating PR");
  for (const row of cases) {
    const { id, number, repository, base, head, mergeBase, cutoff, context, files, hashes, size } = row;
    assert(id === "pr-" + number && Number.isSafeInteger(number) && number > 0 && repository === REPOSITORY &&
      [base, head, mergeBase].every((commit) => SHA.test(commit)) && Number.isFinite(Date.parse(cutoff)),
    "invalid corpus case identity");
    assert(context.head_sha === head && context.pull_request?.number === number && context.comments?.length === 0 &&
      context.overlapCandidates?.length === 0, "invalid frozen PR context: " + id);
    assert(hashes.context === hashJson(context) && hashes.files === hashJson(files),
      "corpus inputs did not match their frozen hashes: " + id);
    assert(["headTree", "baseTree", "mergeBaseTree"].every((key) => SHA.test(hashes[key])) &&
      SHA256.test(hashes.changedFiles) && SHA256.test(hashes.diff), "invalid frozen evidence hashes: " + id);
    assert(hashJson(size) === hashJson(sizeOf(files)), "corpus size disagrees with production analysis: " + id);
    assert(["not-suspected", "suspected"].includes(row.semverStatus) && row.semverAssessment,
      "missing facade compatibility assessment: " + id);
  }
  for (const [label, quota] of Object.entries(QUOTAS)) {
    const selected = cases.filter((row) => row.size.label === label);
    assert(selected.length === quota, "corpus size quota does not match: " + label);
    const ranked = rankCandidates(pool, selection.seed, label);
    const examined = selection.screening.filter((row) => row.size === label);
    assert(examined.every((row, index) => row.number === ranked[index]?.number && row.head === ranked[index]?.head),
      "corpus screening did not follow the frozen ranking: " + label);
    assert(examined.every((row) => row.disposition === "accepted" ||
      (row.disposition === "rejected" && typeof row.reason === "string" && row.reason.length > 0)),
    "corpus screening is missing a disposition or exclusion reason: " + label);
    const accepted = examined.filter((row) => row.disposition === "accepted");
    assert(accepted.length === quota && selected.every((row, index) => row.number === accepted[index].number &&
      row.head === accepted[index].head), "frozen cases do not match accepted candidates: " + label);
  }
  return { directory, cases, selection, sha256: hashJson(selection) };
}

function restoreCase(row, { source, destination, directory = DIRECTORY }) {
  const selection = readJson(directory, "selection.json");
  const sourceObjects = git(source, ["rev-parse", "--path-format=absolute", "--git-path", "objects"])
    .toString("utf8").trimEnd();
  assert(SHA.test(selection.sourcePrerequisite), "invalid corpus source prerequisite");
  fs.mkdirSync(destination);
  git(destination, ["init", "--quiet", "--template="]);
  fs.mkdirSync(path.join(destination, ".git", "objects", "info"), { recursive: true });
  fs.mkdirSync(path.join(destination, ".git", "info"), { recursive: true });
  fs.writeFileSync(path.join(destination, ".git", "objects", "info", "alternates"), sourceObjects + "\n");
  fs.copyFileSync(ATTRIBUTES_PATH, path.join(destination, ".git", "info", "attributes"));
  git(destination, ["cat-file", "-e", selection.sourcePrerequisite + "^{commit}"]);
  if (row.snapshot === "bundle") {
    const bundle = path.resolve(directory, "heads.bundle");
    assert(sha256(fs.readFileSync(bundle)) === selection.bundleSha256, "corpus source bundle has changed");
    git(destination, ["bundle", "unbundle", bundle]);
  } else {
    assert(row.snapshot === "source", "invalid corpus source snapshot");
    git(destination, ["merge-base", "--is-ancestor", row.head, selection.sourcePrerequisite]);
  }
  const mergeBase = git(destination, ["merge-base", "--all", row.base, row.head]).toString("ascii").trim();
  assert(mergeBase === row.mergeBase, "restored merge base disagrees with frozen evidence: " + row.id);
  for (const [key, expected] of Object.entries({
    head: row.hashes.headTree, base: row.hashes.baseTree, mergeBase: row.hashes.mergeBaseTree,
  })) {
    assert(SHA.test(row[key]) &&
      git(destination, ["rev-parse", row[key] + "^{tree}"]).toString("ascii").trim() === expected,
    "restored tree disagrees with frozen evidence: " + row.id + " " + key);
  }
  const evidence = evidenceAt(destination, row.mergeBase, row.head);
  assert(sha256(evidence.diff) === row.hashes.diff && sha256(evidence.changedFiles) === row.hashes.changedFiles,
    "restored diff disagrees with frozen evidence: " + row.id);
  return destination;
}

// The selection digest binds the original cards. Corrections and new defects
// belong to a separate scoring version so no replay inputs need to change.
function loadInventory() {
  const original = readJson(DIRECTORY, "evaluator/defects.json");
  const revision = readJson(DIRECTORY, "../results/2026-12-17/inventory-v2.json");
  const retained = original.defects.filter(({ id }) => !revision.withdrawn.includes(id));
  return { version: revision.version, defects: [...retained, ...revision.additions] };
}

module.exports = {
  ATTRIBUTES_PATH, DIRECTORY, QUOTAS, RANK_VERSION, evidenceAt, filesAt, git, hashJson, loadCorpus, loadInventory,
  rankCandidates, restoreCase, sha256, sizeOf,
};
