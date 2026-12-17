"use strict";

const fs = require("node:fs");
const path = require("node:path");
const { randomBytes } = require("node:crypto");
const { attempts, digest, read, save, stage } = require("./benchmark-ledger");
const { evaluate, invoke, source, trustedFiles } = require("./benchmark-action");
const { protocolSources, treeHash } = require("./benchmark-evidence");
const { planProbes, preflight } = require("./benchmark-preflight");
const { loadCorpus, loadInventory, QUOTAS, sha256, git } = require("./benchmark-corpus");

function identity() {
  const plan = planProbes();
  const corpus = loadCorpus();
  const action = ".github/actions/openai-agent/";
  const runtime = [...new Set([...trustedFiles(),
    action + "package.json", action + "package-lock.json",
    ...fs.readdirSync(path.join(source, action, "src")).filter((name) => name.endsWith(".js"))
      .map((name) => action + "src/" + name),
    ...fs.readdirSync(__dirname).filter((file) =>
      /^(?:benchmark-.*|deterministic-analysis|review-pipeline|resolve-state)\.js$/.test(file) &&
      !file.endsWith(".test.js") && !file.startsWith("benchmark-corpus-")).map((name) => ".github/pr-automation/" + name),
    ".github/pr-automation/fetch-pr-evidence.sh", ".github/pr-automation/prepare-review-sources.sh",
    ".github/pr-automation/evidence-diff-attributes",
  ])].sort();
  return { ...plan.manifest, plan: digest(plan), corpus: corpus.sha256,
    inputs: Object.fromEntries(runtime.map((name) => [name, sha256(fs.readFileSync(path.join(source, name)))])),
    quotas: QUOTAS, node: process.version, concurrency: 8, recovery: {
      maxInvocations: 3, initialWaitMs: 15000, factor: 2, jitter: 0.25, maxTotalWaitMs: 600000,
    } };
}

function schedule(manifest, item) {
  function order(profile) { return digest([manifest.seed, item.id, profile.id]); }
  return [...manifest.fixed.profiles].sort((a, b) => order(a).localeCompare(order(b), "en"));
}

async function freeze(directory, references) {
  const file = path.join(directory, "experiment.json");
  if (fs.existsSync(file)) throw Error("An experiment is already frozen here");
  const fixed = identity();
  const protocolSha = fs.readFileSync(path.join(references, ".corpus-commit"), "utf8").trim();
  if (!/^[a-f0-9]{40}$/.test(protocolSha)) throw Error("Invalid protocol commit");
  const manifest = { fixed, protocolSha, protocolHash: treeHash(references),
    runtimeCommit: git(source, ["rev-parse", "HEAD"]).toString().trim(),
    seed: randomBytes(32).toString("hex"), created: new Date().toISOString(), cases: {} };
  const queue = [...loadCorpus().cases];
  const { Worker } = require("node:worker_threads");
  async function prepare() {
    while (queue.length) {
      const item = queue.shift();
      const workspace = path.join(directory, item.id);
      const cache = path.join(directory, item.id + ".prepared.json");
      const key = digest([item, manifest.protocolHash, fixed.inputs, fixed.corpus]);
      if (fs.existsSync(cache)) {
        const prior = read(cache);
        if (prior.key !== key || digest(prior.result) !== prior.hash) throw Error("Incompatible prepared case");
        manifest.cases[item.id] = prior.result;
      } else {
        const result = await new Promise((resolve, reject) => {
          const worker = new Worker(require.resolve("./benchmark-evidence"), {
            workerData: { item, workspace, references },
          });
          worker.once("message", resolve);
          worker.once("error", reject);
          worker.once("exit", () => reject(Error("Case preparation stopped before returning evidence")));
        });
        save(cache, { key, result, hash: digest(result) });
        manifest.cases[item.id] = result;
      }
      console.log("verified", item.id, item.size.label);
    }
  }
  await Promise.all(Array.from({ length: 4 }, prepare));
  manifest.cases = Object.fromEntries(Object.entries(manifest.cases).sort(([a], [b]) => a.localeCompare(b, "en")));
  save(file, manifest);
  save(path.join(directory, "experiment.sha256"), digest(manifest));
}

function verify(directory) {
  const manifest = read(path.join(directory, "experiment.json"));
  if (digest(manifest) !== read(path.join(directory, "experiment.sha256")) ||
      digest(manifest.fixed) !== digest(identity())) throw Error("Experiment inputs have changed");
  const { cases } = loadCorpus();
  for (const item of cases) {
    const facts = manifest.cases[item.id];
    const workspace = path.join(directory, item.id);
    if (treeHash(path.join(workspace, "pr-head")) !== facts.head ||
        treeHash(path.join(workspace, "pr-evidence")) !== facts.evidence ||
        treeHash(path.join(workspace, "review-sources/windows-protocols")) !== manifest.protocolHash ||
        sha256(fs.readFileSync(path.join(workspace, "pr-automation-context.json"))) !== facts.context) {
      throw Error("Altered evidence for " + item.id);
    }
    for (const file of trustedFiles()) {
      if (sha256(fs.readFileSync(path.join(workspace, file))) !== manifest.fixed.inputs[file]) {
        throw Error("Altered trusted input for " + item.id);
      }
    }
  }
  return { manifest, cases };
}

function admitted(directory, fixed) {
  const receipt = read(path.join(directory, "admission.json"));
  const rows = attempts(directory).filter((row) => row.phase === "preflight" && row.ok);
  const probes = planProbes();
  const recorded = read(path.join(directory, "preflight.json"));
  // Roster descriptions can be edited without changing a model request.
  const effective = (plan) => digest({ ...plan, manifest: { ...plan.manifest,
    profiles: plan.manifest.profiles.map(({ id, roles }) => ({ id, roles })) } });
  if (receipt.plan !== digest(recorded) || effective(recorded) !== effective(probes) ||
      digest(probes) !== fixed.plan ||
      probes.pairs.length !== rows.length || !probes.pairs.every((pair) =>
        rows.some((row) => row.model === pair.model && row.reasoning_effort === pair.reasoning_effort &&
          receipt.results.some(({ id, resultHash }) => id === row.id && resultHash === row.resultHash)))) {
    throw Error("No matching account preflight");
  }
}

function block(row, unavailable) {
  if (row.phase !== "primary" || row.outcome !== "terminal") return;
  const status = row.diagnostics?.providerAttempts?.at(-1)?.status;
  if ([401, 402, 403].includes(status)) unavailable.add("*");
  if ([400, 404].includes(status)) unavailable.add(row.model);
}

async function execute(directory, apiKey) {
  const { manifest, cases } = verify(directory);
  const { fixed, protocolSha } = manifest;
  admitted(directory, fixed);
  const previous = attempts(directory);
  const executionId = randomBytes(16).toString("hex");
  const unavailable = new Set();
  for (const row of previous) block(row, unavailable);
  const queue = [...cases];
  const fingerprint = digest(manifest);
  async function worker() {
    while (queue.length) {
      const item = queue.shift();
      const workspace = path.join(directory, item.id);
      const { deterministic } = manifest.cases[item.id];
      for (const profile of schedule(manifest, item)) {
        const file = path.join(directory, item.id + "-" + profile.id + ".evaluation.json");
        if (fs.existsSync(file)) {
          const existing = read(file);
          if (existing.fingerprint !== fingerprint || digest(existing.row) !== existing.hash) {
            throw Error("Changed evaluation");
          }
          continue;
        }
        const started = Date.now();
        const ids = { caseId: item.id, profileId: profile.id };
        const resumed = previous.some((row) =>
          row.phase === "primary" && row.caseId === item.id && row.profileId === profile.id);
        const blockedStages = [];
        async function run(name, inputs, upstream) {
          const pair = profile.roles[name];
          const config = { ...read(path.join(__dirname, "agents", name + ".json")), ...pair,
            provider: { max_price: fixed.priceCap, require_parameters: true } };
          const attempt = await stage({ directory, ...ids, stage: name, phase: "primary", ...pair,
            allowed: () => !unavailable.has("*") && !unavailable.has(pair.model),
            hash: digest([fingerprint, item.id, profile.id, config, upstream]) },
          () => invoke({ workspace, apiKey }, config, {
            ...inputs, ...(inputs.validator && {
              "structured-output-file": ".openai-agent-output/" + randomBytes(16).toString("hex") + ".json",
            }),
          }));
          if (attempt.outcome === "blocked") blockedStages.push(name);
          block(attempt, unavailable);
          return attempt;
        }
        const evaluation = await evaluate({ item, workspace, protocolSha, deterministic, run });
        const row = { ...ids, ...evaluation, deterministicReviewers: deterministic.reviewers,
          blockedStages,
          ...(blockedStages.length && !evaluation.final
            ? { status: "blocked", reason: "shared provider failure" } : {}),
          executionId, durationMs: resumed ? null : Date.now() - started };
        save(file, { fingerprint, row, hash: digest(row) });
        console.log(item.id, profile.id, row.status, row.durationMs);
      }
    }
  }
  const outcomes = await Promise.allSettled(Array.from({ length: fixed.concurrency }, worker));
  for (const result of outcomes) if (result.status === "rejected") throw result.reason;
}

function report(directory) {
  const { buildBenchmarkReport, buildBlindPacket, renderBenchmarkReport } = require("./benchmark-report");
  const { cases, selection, sha256: corpus } = loadCorpus();
  const manifest = read(path.join(directory, "experiment.json"));
  if (digest(manifest) !== read(path.join(directory, "experiment.sha256")) || corpus !== manifest.fixed.corpus) {
    throw Error("Report inputs do not match this experiment");
  }
  const evaluations = [];
  for (const item of cases) {
    for (const profile of manifest.fixed.profiles) {
      const file = path.join(directory, item.id + "-" + profile.id + ".evaluation.json");
      if (!fs.existsSync(file)) continue;
      const envelope = read(file);
      if (digest(manifest) !== envelope.fingerprint || digest(envelope.row) !== envelope.hash) {
        throw Error("Incompatible evaluation data");
      }
      evaluations.push(envelope.row);
    }
  }
  const ledger = attempts(directory);
  const extra = path.join(directory, "prior-preflight.json");
  if (fs.existsSync(extra)) ledger.push(...read(extra));
  const executionId = evaluations[0]?.executionId;
  const fullRun = executionId && evaluations.length === cases.length * manifest.fixed.profiles.length &&
    evaluations.every((row) => row.executionId === executionId && Number.isFinite(row.durationMs));
  const starts = ledger.filter((row) => row.phase === "primary").map((row) => row.started);
  const ends = ledger.filter((row) => row.phase === "primary").map((row) => row.started + row.durationMs);
  const adjudication = path.join(directory, "adjudication.json");
  const inventory = path.join(directory, "inventory.json");
  const charges = path.join(directory, "reconciled-costs.json");
  save(path.join(directory, "blind.json"), buildBlindPacket(evaluations));
  const result = buildBenchmarkReport({
    cases, evaluations, attempts: ledger, manifest: manifest.fixed, corpusVersion: selection.version,
    inventory: fs.existsSync(inventory) ? read(inventory) : loadInventory(),
    reconciledCosts: fs.existsSync(charges) ? read(charges) : {},
    adjudication: fs.existsSync(adjudication) ? read(adjudication) : null,
    wallTimeMs: fullRun && starts.length && ends.every(Number.isFinite)
      ? Math.max(...ends) - Math.min(...starts) : null,
  });
  save(path.join(directory, "report.json"), result);
  fs.writeFileSync(path.join(directory, "report.md"), renderBenchmarkReport(result));
}

async function cli([command, location, ...args]) {
  if (!location) throw Error("Expected a command and private experiment directory");
  const directory = path.resolve(location);
  if (directory === source || directory.startsWith(source + path.sep)) throw Error("Use a directory outside the repository");
  fs.mkdirSync(directory, { recursive: true, mode: 0o700 });
  if (command === "report") return report(directory);
  if (command === "verify") return void verify(directory);
  if (command === "sources") return void protocolSources(directory, path.resolve(args[0]), args[1]);
  if (command === "freeze") return freeze(directory, path.resolve(args[0]));
  if (!["preflight", "run", "resume"].includes(command)) throw Error("Unknown benchmark command");
  const apiKey = process.env.OPENROUTER_API_KEY?.trim();
  delete process.env.OPENROUTER_API_KEY;
  if (!apiKey) throw Error("Missing OpenRouter credential");
  const lock = path.join(directory, "running");
  fs.writeFileSync(lock, String(process.pid), { flag: "wx" });
  try {
    if (command === "preflight") await preflight(directory, apiKey);
    else {
      if (command === "run" && attempts(directory).some((row) => row.phase === "primary")) {
        throw Error("Use resume for an existing run");
      }
      await execute(directory, apiKey);
      report(directory);
    }
  } finally {
    fs.unlinkSync(lock);
  }
}

if (require.main === module) {
  cli(process.argv.slice(2)).catch((error) => {
    console.error("Benchmark stopped", error.code || error.name, error.stack?.split("\n").find((line) =>
      line.includes("at ") && line.includes("benchmark-"))?.trim());
    process.exitCode = 1;
  });
}

module.exports = { cli, identity, schedule, verify, admitted };
