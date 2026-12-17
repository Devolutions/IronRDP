"use strict";

const fs = require("node:fs");
const path = require("node:path");
const { randomUUID } = require("node:crypto");
const { main } = require("../actions/openai-agent/src/main");
const { read, save } = require("./benchmark-ledger");
const { candidateIndexPrompt, validateFinalReview } = require("./validate-final-review");
const { buildSpecialistAggregate, validateSpecialistRun, resolveRequiredReviewers } = require("./review-pipeline");
const { resolveClassificationState } = require("./resolve-state");
const { corpusFromDirectory } = require("./validate-protocol-review");

const source = path.resolve(__dirname, "../..");
const automation = ".github/pr-automation/";
const aggregateFile = "validated-specialist-findings.json";
const validationFile = "pr-evidence/validation-context.json";

function actionRuntimeFiles() {
  const action = ".github/actions/openai-agent";
  const src = action + "/src";
  return [action + "/package.json", action + "/package-lock.json",
    ...fs.readdirSync(path.join(source, src)).filter((file) => file.endsWith(".js"))
      .map((file) => src + "/" + file)].sort();
}

function trustedFiles() {
  const files = new Set();
  for (const file of fs.readdirSync(__dirname)) {
    if (/^(?:validate-.*|validation|agent-validator|output-normalizer|review-count|review-render|routing)\.js$/.test(file)) {
      files.add(automation + file);
    }
  }
  for (const name of fs.readdirSync(path.join(__dirname, "agents"))) {
    const relative = automation + "agents/" + name;
    const config = read(path.join(source, relative));
    for (const file of [relative, config.prompt_file, config.schema_file, ...config.methodology_files || []]) {
      files.add(file);
    }
  }
  return [...files].sort();
}

function prepareTrusted(workspace) {
  for (const file of trustedFiles()) {
    const target = path.join(workspace, file);
    fs.mkdirSync(path.dirname(target), { recursive: true });
    fs.copyFileSync(path.join(source, file), target);
  }
}

// Only the action receives the credential. Its diagnostics contain no model messages.
async function invoke({ workspace, apiKey, Client }, config, inputs = {}) {
  const configFile = "config-" + randomUUID() + ".json";
  save(path.join(workspace, configFile), config);
  const values = { ...inputs, "api-key": apiKey, "base-url": "https://openrouter.ai/api/v1",
    "config-file": configFile };
  const outputs = {};
  let failed = false;
  await main({
    getInput: (name) => values[name] ?? "",
    setOutput: (name, value) => { outputs[name] = value; },
    info() {}, setSecret() {}, setFailed() { failed = true; },
  }, { GITHUB_WORKSPACE: workspace }, Client);
  const diagnostics = JSON.parse(outputs.diagnostics);
  const file = inputs["structured-output-file"];
  return {
    ok: !failed, diagnostics, retryable: outputs.retryable,
    value: failed ? undefined : file ? read(path.join(workspace, file)) : JSON.parse(outputs["structured-output"]),
  };
}

function recordRouteBlock({ outcome, diagnostics, model }, blocked) {
  if (outcome !== "terminal") return;
  const category = diagnostics?.failureCategory;
  if (category === "provider-credential" || category === "provider-quota") {
    blocked.add("*");
  } else if (category === "provider-request" && diagnostics.providerAttempts?.at(-1)?.status === 404) {
    blocked.add(model);
  }
}

function actionInputs(workspace, reviewer, expectedSha, protocolSha, aggregate) {
  const general = reviewer === "general-reviewer";
  const classifier = reviewer === "classifier";
  const suffix = classifier ? "Classifier" : general ? "General" : "Specialist";
  const inputs = { normalizer: automation + "output-normalizer.js#normalize" + suffix };
  if (classifier) return inputs;
  const metadata = { stage: general ? "general" : "specialist", expected_sha: expectedSha,
    validation_context_file: path.join(workspace, validationFile) };
  if (general) {
    metadata.aggregate_file = path.join(workspace, aggregateFile);
    save(metadata.aggregate_file, aggregate);
    inputs["prompt-context"] = candidateIndexPrompt(aggregate, expectedSha);
  } else {
    metadata.reviewer = reviewer;
    if (reviewer === "protocol") {
      metadata.corpus_dir = path.join(workspace, "review-sources/windows-protocols");
      metadata.corpus_sha = protocolSha;
    }
  }
  inputs.validator = automation + "agent-validator.js#validate" + suffix;
  inputs["validator-metadata"] = JSON.stringify(metadata);
  inputs["structured-output-file"] = ".openai-agent-output/" + randomUUID() + ".json";
  return inputs;
}

async function evaluate({ item, workspace, protocolSha, deterministic, run }) {
  const { head: expectedSha, number: prNumber, semverStatus } = item;
  const result = { status: "failed", selectedReviewers: [], requiredReviewers: [] };
  const fail = (reason) => ({ ...result, reason });
  const validation = read(path.join(workspace, validationFile));
  const changedPaths = validation.changed_paths;
  const changedLines = validation.changed_lines;
  const inputs = (name, aggregate) => actionInputs(workspace, name, expectedSha, protocolSha, aggregate);
  const classifier = await run("classifier", inputs("classifier"));
  if (!classifier.ok) return fail("classification failed");
  const state = resolveClassificationState({
    expectedSha, deterministic, classifier: JSON.stringify(classifier.value),
    changedPaths, overlapCandidates: [], prNumber,
    semver: { head_sha: expectedSha, status: semverStatus },
  });
  if (!state.ok || state.failed) return fail(state.reason);
  result.classification = classifier.value;
  if (classifier.value.likely_non_legitimate) return fail("legitimacy stop");
  const { specialistReviewers: selectedReviewers, risk, protocolRelated } = state.check.machineState;
  const plan = resolveRequiredReviewers({ selectedReviewers, risk, protocolRelated });
  if (!plan.ok) return fail(plan.reason);
  result.selectedReviewers = selectedReviewers;
  result.requiredReviewers = plan.reviewers;

  const runs = await Promise.all(selectedReviewers.map(async (reviewer) => {
    const request = inputs(reviewer);
    const stage = await run(reviewer, request, classifier.value);
    const corpus = reviewer === "protocol"
      ? corpusFromDirectory(path.join(workspace, "review-sources/windows-protocols"),
        { expectedCorpusSha: protocolSha }) : undefined;
    const check = validateSpecialistRun(stage.ok ? JSON.stringify(stage.value) : "", {
      reviewer, expectedSha, changedPaths, changedLines, corpus, expectedCorpusSha: protocolSha,
      failureReason: stage.ok ? "" : "specialist failed",
    });
    return check.value || { reviewer, status: "failed", reason: "specialist validation failed" };
  }));
  const aggregate = buildSpecialistAggregate({ expectedSha, selectedReviewers, runs,
    requiredReviewers: plan.reviewers });
  if (!aggregate.ok) return fail(aggregate.reason);
  result.aggregate = aggregate.value;
  if (aggregate.mandatoryFailure) return fail(aggregate.mandatoryFailure);
  const general = await run("general-reviewer", inputs("general-reviewer", aggregate.value),
    [classifier.value, aggregate.value]);
  if (!general.ok) return fail("general review failed");
  const final = validateFinalReview(JSON.stringify(general.value), {
    expectedSha, changedPaths, changedLines, specialistAggregate: aggregate.value,
  });
  if (!final.ok) return fail(final.reason);
  return { ...result, status: runs.some((row) => row.status !== "valid") ? "partial" : "complete",
    final: final.value, candidateDispositions: general.value.candidate_dispositions };
}

module.exports = { actionRuntimeFiles, evaluate, invoke, prepareTrusted, recordRouteBlock, source, trustedFiles };
