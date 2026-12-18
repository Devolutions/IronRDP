"use strict";

const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { ATTRIBUTES_PATH, DIRECTORY, QUOTAS, RANK_VERSION, evidenceAt, filesAt, git, hashJson,
  loadCorpus, rankCandidates, restoreCase, sha256 } = require("./benchmark-corpus");

function verify(source, directory = DIRECTORY) {
  const corpus = loadCorpus(directory);
  const staging = fs.mkdtempSync(path.join(os.tmpdir(), "ironrdp-corpus-"));
  try {
    for (const row of corpus.cases) {
      restoreCase(row, { directory, source, destination: path.join(staging, row.id) });
    }
  } finally {
    fs.rmSync(staging, { recursive: true, force: true });
  }
  return corpus;
}

function writeJson(directory, filename, value) {
  const bytes = filename === "pool.json"
    ? "[\n" + value.map((row) => "  " + JSON.stringify(row)).join(",\n") + "\n]\n"
    : JSON.stringify(value, null, 2) + "\n";
  fs.writeFileSync(path.join(directory, filename), bytes, { flag: "wx" });
  return hashJson(value);
}

function include(source, row, prerequisite) {
  try {
    git(source, ["merge-base", "--is-ancestor", row.head, prerequisite]);
    return "source";
  } catch (error) {
    if (error.status !== 1) throw error;
    return "bundle";
  }
}

function contextFor(candidate) {
  return {
    head_sha: candidate.head,
    pull_request: {
      number: candidate.number,
      title: "Historical pull request #" + candidate.number,
      author: null,
      body: "Review the original change against its recorded comparison base.",
      body_truncated: false,
    },
    comments: [],
    comments_omitted: 0,
    overlapCandidates: [],
  };
}

function freeze({
  source, evidenceSource, destination, sourcePrerequisite, seed, pool, screened, discovery,
}) {
  const cases = [];
  const defects = [];
  const screening = [];
  for (const [size, quota] of Object.entries(QUOTAS)) {
    const ranked = rankCandidates(pool, seed, size);
    let accepted = 0;
    for (const candidate of ranked) {
      if (accepted === quota) break;
      const { number, repository, head, base, mergeBase, cutoff } = candidate;
      const decision = screened[String(number)];
      if (!decision) throw new Error("Missing screening decision for PR #" + number);
      if (decision.reason) {
        screening.push({ number, head, size, disposition: "rejected", reason: decision.reason });
        continue;
      }
      const id = "pr-" + number;
      const url = "https://github.com/" + repository + "/pull/" + number;
      const files = filesAt(source, mergeBase, head);
      const context = contextFor(candidate);
      const evidence = evidenceAt(evidenceSource, mergeBase, head);
      const tree = (commit) => git(source, ["rev-parse", commit + "^{tree}"]).toString("ascii").trim();
      const snapshot = include(source, candidate, sourcePrerequisite);
      const [defect, ...otherDefects] = decision.defects || [];
      if (!defect) throw new Error("Missing independent defect evidence for " + id);
      const verification = defect.verification.level;
      const { semverStatus, semverAssessment } = decision;
      cases.push({
        id, number, repository, url, head, base, mergeBase, cutoff, snapshot, context, files,
        baseProvenance: candidate.baseProvenance,
        size: candidate.size, verification, semverStatus, semverAssessment,
        hashes: {
          headTree: tree(head), baseTree: tree(base), mergeBaseTree: tree(mergeBase),
          context: hashJson(context), files: hashJson(files), diff: sha256(evidence.diff),
          changedFiles: sha256(evidence.changedFiles),
        },
      });
      for (const [index, card] of [defect, ...otherDefects].entries()) {
        defects.push({ id: id + "-" + (index + 1), caseId: id, ...card });
      }
      screening.push({ number, head, size, disposition: "accepted" });
      accepted++;
    }
    if (accepted !== quota) throw new Error("Shortfall in " + size + ": " + accepted + "/" + quota);
  }

  fs.mkdirSync(path.join(destination, "evaluator"), { recursive: true });
  const bundleFile = path.resolve(destination, "heads.bundle");
  if (fs.existsSync(bundleFile)) throw new Error("Refusing to replace an existing frozen corpus");
  const refs = cases.filter((row) => row.snapshot === "bundle").map((row) => {
    const ref = "refs/heads/corpus/" + row.id;
    git(evidenceSource, ["update-ref", ref, row.head]);
    return ref;
  });
  git(evidenceSource, ["bundle", "create", bundleFile, ...refs, "^" + sourcePrerequisite]);
  writeJson(destination, "cases.json", cases);
  writeJson(destination, "selection.json", {
    version: 1, algorithm: RANK_VERSION, seed, sourcePrerequisite, discovery, screening,
    pool: { count: pool.length, sha256: writeJson(destination, "pool.json", pool) },
    casesSha256: hashJson(cases),
    evidenceAttributesSha256: sha256(fs.readFileSync(ATTRIBUTES_PATH, "utf8").replace(/\r\n/g, "\n")),
    bundleSha256: sha256(fs.readFileSync(bundleFile)),
    defectsSha256: writeJson(destination, "evaluator/defects.json", { version: 1, defects }),
  });
  return loadCorpus(destination);
}

if (require.main === module) {
  const [command, input, directory = DIRECTORY] = process.argv.slice(2);
  if (command === "verify" && input) {
    const { cases, sha256: digest } = verify(path.resolve(input), path.resolve(directory));
    console.log("Verified " + cases.length + " frozen cases, selection SHA-256 " + digest);
  } else if (command === "freeze" && input) {
    const options = JSON.parse(fs.readFileSync(input, "utf8"));
    const { cases, sha256: digest } = freeze(options);
    console.log("Froze " + cases.length + " cases, selection SHA-256 " + digest);
  } else {
    process.exitCode = 2;
    console.error("Usage: node benchmark-corpus-prepare.js verify <source> [corpus] | freeze <inputs.json>");
  }
}

module.exports = { freeze, verify };
