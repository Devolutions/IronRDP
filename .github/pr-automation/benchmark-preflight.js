"use strict";

const fs = require("node:fs");
const path = require("node:path");
const { attempts, digest, read, save, stage } = require("./benchmark-ledger");
const { recordRouteBlock } = require("./benchmark-action");
const { loadProfiles, loadPublicCatalog, profilePairs, qualifiedProvider } = require("./benchmark-profiles");
const { probe } = require("./benchmark-probe");

function fingerprint() {
  const src = path.join(__dirname, "../actions/openai-agent/src");
  const files = [...fs.readdirSync(src).filter((file) => file.endsWith(".js")).map((file) => path.join(src, file)),
    path.join(src, "../package-lock.json"), __filename, require.resolve("./benchmark-probe"),
    require.resolve("./benchmark-action"), require.resolve("./benchmark-ledger"), require.resolve("./benchmark-profiles")];
  return digest(files.map((file) => [path.basename(file), fs.readFileSync(file, "utf8")]));
}

function planProbes() {
  const manifest = loadProfiles();
  const catalog = loadPublicCatalog(manifest);
  const pairs = profilePairs(manifest);
  const providers = {};
  for (const { model } of pairs) {
    providers[model] ??= qualifiedProvider(catalog[model], model, manifest.priceCap);
  }
  return { runtime: fingerprint(), catalog: digest(catalog), manifest, pairs, providers };
}

async function preflight(directory, apiKey, Client) {
  const plan = planProbes();
  const file = path.join(directory, "preflight.json");
  if (fs.existsSync(file)) {
    if (digest(read(file)) !== digest(plan)) throw Error("Preflight changed, use a new experiment");
  } else save(file, plan);
  const blocked = new Set();
  for (const row of attempts(directory)) {
    if (row.phase === "preflight") recordRouteBlock(row, blocked);
  }
  const results = [];
  // Keep calls for a model sequential so later probes observe confirmed route blocks.
  await Promise.all([...new Set(plan.pairs.map((pair) => pair.model))].map(async (model) => {
    const allowed = () => !blocked.has(model) && !blocked.has("*");
    for (const pair of plan.pairs.filter((entry) => entry.model === model)) {
      if (!allowed()) break;
      const input = { phase: "preflight", caseId: "tools", profileId: model, stage: pair.reasoning_effort,
        ...pair, hash: digest(plan) };
      const entry = await stage({ directory, allowed, ...input }, async () => {
        const workspace = fs.mkdtempSync(path.join(directory, "probe-"));
        return probe({ workspace, apiKey, Client }, pair, plan.providers[model]);
      });
      const status = entry.diagnostics?.providerAttempts?.at(-1)?.status;
      recordRouteBlock(entry, blocked);
      results.push(entry);
      console.log(model, pair.reasoning_effort, entry.outcome, status ?? "-", entry.diagnostics?.failureCategory ?? "");
    }
  }));
  if (results.length !== plan.pairs.length || results.some((entry) => !entry.ok)) {
    throw Error("Not all model settings passed preflight");
  }
  save(path.join(directory, "admission.json"), { plan: digest(plan), pairs: plan.pairs,
    results: results.map(({ id, resultHash }) => ({ id, resultHash })).sort((a, b) => a.id.localeCompare(b.id)) });
}

module.exports = { planProbes, preflight };
