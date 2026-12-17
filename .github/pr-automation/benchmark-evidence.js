"use strict";

const fs = require("node:fs");
const path = require("node:path");
const { execFileSync } = require("node:child_process");
const { analyzeFiles, addedLinesByPath } = require("./deterministic-analysis");
const { restoreCase, git, sha256 } = require("./benchmark-corpus");
const { digest, save } = require("./benchmark-ledger");
const { prepareTrusted, source } = require("./benchmark-action");

const bash = process.platform === "win32"
  ? path.join(process.env.ProgramFiles, "Git/bin/bash.exe") : "bash";

function treeHash(root) {
  const files = [];
  function walk(directory) {
    for (const entry of fs.readdirSync(directory, { withFileTypes: true })) {
      const file = path.join(directory, entry.name);
      if (entry.isDirectory()) walk(file);
      else if (entry.isFile()) {
        files.push([path.relative(root, file).split(path.sep).join("/"), sha256(fs.readFileSync(file))]);
      } else throw Error("Unsafe file in review evidence");
    }
  }
  walk(root);
  return digest(files.sort(([a], [b]) => a < b ? -1 : a === b ? 0 : 1));
}

function protocolSources(root, checkout, sha) {
  if (!/^[a-f0-9]{40}$/.test(sha)) throw Error("Invalid protocol revision");
  execFileSync(bash, [path.join(__dirname, "prepare-review-sources.sh"), checkout, sha], {
    cwd: root, stdio: "pipe", windowsHide: true,
  });
  return path.join(root, "review-sources/windows-protocols");
}

function linkReferences(root, destination) {
  fs.mkdirSync(destination, { recursive: true });
  for (const entry of fs.readdirSync(root, { withFileTypes: true })) {
    const from = path.join(root, entry.name);
    const to = path.join(destination, entry.name);
    if (entry.isDirectory()) linkReferences(from, to);
    else if (entry.isFile()) fs.linkSync(from, to);
    else throw Error("Unsafe protocol corpus");
  }
}

function diffFacts(repository, item, diff) {
  const patches = diff.toString("utf8").split(/^diff --git /m).slice(1);
  if (patches.length !== item.files.length) throw Error("Incomplete file records");
  const files = item.files.map((file, index) => ({ ...file, patch: patches[index] }));
  const tree = git(repository, ["ls-tree", "-r", "-z", "--name-only", item.base])
    .toString("utf8").split("\0");
  const intentPaths = tree.filter((name) => /(?:^|\/)(?:INTENT[^/]*|[^/]+\.intent[^/]*)\.md$/.test(name));
  function contents(revision, key, skip) {
    const map = new Map();
    for (const file of files) {
      if (file.status === skip) continue;
      const name = file[key] || file.filename;
      if (!/\.(?:rs|cs)$/i.test(name)) continue;
      map.set(name, git(repository, ["cat-file", "blob", revision + ":" + name]).toString("utf8"));
    }
    return map;
  }
  const deterministic = analyzeFiles(files, {
    labelerRules: {}, intentPaths,
    baseContents: contents(item.mergeBase, "previous_filename", "added"),
    headContents: contents(item.head, "filename", "removed"),
  });
  if (!deterministic.ok || deterministic.sizeLabel !== item.size.label) throw Error("Invalid file facts");
  return { deterministic, validation: { head_sha: item.head,
    changed_paths: files.map((file) => file.filename), changed_lines: addedLinesByPath(files) } };
}

function prepareCase(item, workspace, references) {
  fs.mkdirSync(workspace);
  const repository = path.join(workspace, "pr-head");
  restoreCase(item, { source, destination: repository });
  execFileSync(bash, [path.join(__dirname, "fetch-pr-evidence.sh"), item.head, item.base, "--local"], {
    cwd: workspace, windowsHide: true, stdio: "pipe",
  });
  const evidence = path.join(workspace, "pr-evidence");
  const diff = fs.readFileSync(path.join(evidence, "pull-request.diff"));
  if (sha256(diff) !== item.hashes.diff ||
      sha256(fs.readFileSync(path.join(evidence, "changed-files.txt"))) !== item.hashes.changedFiles) {
    throw Error("Historical diff drift");
  }
  // Git for Windows can have core.symlinks=false and check out links as ordinary text.
  const tree = git(repository, ["ls-tree", "-r", "-z", item.head]).toString("utf8").split("\0");
  for (const line of tree.filter((entry) => entry.startsWith("120000 "))) {
    const name = line.slice(line.indexOf("\t") + 1);
    if (name.includes("\\") || name.split("/").some((part) => !part || part === ".." || part === ".")) {
      throw Error("Unsafe symlink name");
    }
    fs.rmSync(path.join(repository, name), { force: true });
  }
  const { deterministic, validation } = diffFacts(repository, item, diff);
  fs.rmSync(path.join(repository, ".git"), { recursive: true });
  const { overlapCandidates, head_sha, pull_request, comments, comments_omitted } = item.context;
  if (head_sha !== item.head || comments.length || overlapCandidates.length ||
      !["suspected", "not-suspected"].includes(item.semverStatus)) throw Error("Invalid frozen analysis context");
  save(path.join(workspace, "pr-automation-context.json"), { head_sha });
  save(path.join(evidence, "overlap-candidates.json"), { candidates: [] });
  save(path.join(evidence, "pull-request-context.json"), { head_sha, pull_request, comments, comments_omitted });
  save(path.join(evidence, "validation-context.json"), validation);
  prepareTrusted(workspace);
  linkReferences(references, path.join(workspace, "review-sources/windows-protocols"));
  return { deterministic, context: sha256(fs.readFileSync(path.join(workspace, "pr-automation-context.json"))),
    head: treeHash(repository), evidence: treeHash(evidence) };
}

module.exports = { treeHash, prepareCase, protocolSources };

if (require.main === module) {
  const { parentPort, workerData } = require("node:worker_threads");
  const { item, workspace, references } = workerData;
  parentPort.postMessage(prepareCase(item, workspace, references));
}
