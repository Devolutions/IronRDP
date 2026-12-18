"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");
const { attempts, stage } = require("./benchmark-ledger");

function experiment(t) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), "review-trial-"));
  t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
  return { directory, phase: "primary", caseId: "pr-1", profileId: "R0",
    stage: "classifier", model: "example", reasoning_effort: "high", hash: "inputs",
    pause: async () => {} };
}

// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("a rejected route is terminal when the step returns false despite retryable diagnostics", async (t) => {
  const input = experiment(t);
  let count = 0;
  const rejected = () => {
    count++;
    return { ok: false, retryable: "false", diagnostics: {
      retryable: true, failureCategory: "provider-request", providerAttempts: [{ status: 404 }],
    } };
  };
  assert.equal((await stage(input, rejected)).outcome, "terminal");
  assert.equal((await stage(input, rejected)).outcome, "terminal");
  assert.equal(count, 1);
});

// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("transient recovery resumes the first validated result with its original charges", async (t) => {
  const input = experiment(t);
  let count = 0;
  const failed = { status: 503, generationId: "gen-failed", usage: { cost: 0.125 } };
  const recovered = { status: 200, generationId: "gen-recovered", usage: { cost: 0.25 } };
  const invoke = () => ++count === 1
    ? { ok: false, retryable: "true", diagnostics: { providerAttempts: [failed] } }
    : { ok: true, value: { findings: [] }, diagnostics: { providerAttempts: [recovered] } };
  assert.equal((await stage(input, invoke)).outcome, "recovered");
  assert.deepEqual((await stage(input, invoke)).value, { findings: [] });
  assert.deepEqual(attempts(input.directory).map(({ outcome, diagnostics }) => ({
    outcome, providerAttempts: diagnostics?.providerAttempts,
  })), [
    { outcome: "retry", providerAttempts: [failed] },
    { outcome: "recovered", providerAttempts: [recovered] },
  ]);
  assert.equal(count, 2);
  await assert.rejects(stage({ ...input, hash: "changed aggregate" }, invoke), /inputs/);
  await assert.rejects(stage({ ...input, reasoning_effort: "max" }, invoke), /inputs/);
  assert.equal(count, 2);
});

test("unfinished work remains potentially billed and is never replayed on speculation", async (t) => {
  const input = experiment(t);
  await assert.rejects(stage(input, () => { throw Error("interrupted"); }));
  const result = await stage(input, () => assert.fail("duplicate invocation"));
  assert.equal(result.outcome, "interrupted");
});

test("bounded retry exhaustion is durable", async (t) => {
  const input = experiment(t);
  let calls = 0;
  const invoke = () => { calls++; return { ok: false, diagnostics: { retryable: true } }; };
  assert.equal((await stage(input, invoke)).outcome, "exhausted");
  assert.equal((await stage(input, invoke)).outcome, "exhausted");
  assert.equal(calls, 3);
});

const { evaluate, invoke, prepareTrusted } = require("./benchmark-action");

function replay(t, overrides = {}) {
  const { directory: workspace } = experiment(t);
  const head = "a".repeat(40);
  const item = { number: 123, head, semverStatus: "not-suspected" };
  fs.mkdirSync(path.join(workspace, "pr-evidence"));
  fs.writeFileSync(path.join(workspace, "pr-evidence/validation-context.json"), JSON.stringify({
    head_sha: head, changed_paths: ["module.rs"], changed_lines: { "module.rs": [2] },
  }));
  const classifier = { head_sha: head, risk: "medium", technical_debt: false, documentation_only: false,
    protocol_related: false, summary: "Handle errors.", cross_cutting: false,
    breaking_change_suspected: false, breaking_change_rationale: "", breaking_change_surface: "",
    likely_non_legitimate: false, non_legitimate_reason: "", non_legitimate_confidence: 0,
    overlap: { detected: false, similar_pr_number: null, similar_pr_url: null, confidence: 0, rationale: "" },
    ...overrides };
  return { workspace, item, classifier, deterministic: { ok: true, reviewers: ["test"] } };
}

test("a failed mandatory reviewer stops replay before verification", async (t) => {
  const example = replay(t);
  const called = [];
  const row = await evaluate({ ...example, run(reviewer) {
    called.push(reviewer);
    return reviewer === "classifier" ? { ok: true, value: example.classifier } : { ok: false };
  } });
  assert.deepEqual(called, ["classifier", "skeptical", "test", "code-compressor"]);
  assert.deepEqual(row.requiredReviewers, ["skeptical"]);
  assert.equal(row.status, "failed");
});

test("an incoherent classification cannot open a historical review", async (t) => {
  const example = replay(t, { documentation_only: true });
  const row = await evaluate({ ...example, run(name) {
    assert.equal(name, "classifier");
    return { ok: true, value: example.classifier };
  } });
  assert.equal(row.status, "failed");
  assert.match(row.reason, /documentation-only/);
});

test("the production action accepts a historical route through optional failure and final validation", async (t) => {
  const example = replay(t);
  const { workspace, item, classifier } = example;
  prepareTrusted(workspace);
  fs.mkdirSync(path.join(workspace, "pr-head"));
  for (const name of ["pr-automation-context.json", "pr-evidence/changed-files.txt",
    "pr-evidence/overlap-candidates.json", "pr-evidence/pull-request.diff", "pr-evidence/pull-request-context.json"]) {
    fs.writeFileSync(path.join(workspace, name), "{}");
  }
  const row = await evaluate({ ...example, async run(name, inputs) {
    if (name === "test") return { ok: false };
    const value = name === "classifier" ? classifier : {
      head_sha: item.head, summary: "No issues.", findings: [],
      ...(name === "general-reviewer" ? { candidate_dispositions: [] } : { reviewer: name }),
    };
    class Client {
      constructor(options) {
        this.baseURL = options.baseURL;
        this.chat = { completions: { async *create() {
          yield { choices: [{ index: 0, finish_reason: "stop", delta: { content: JSON.stringify(value) } }] };
        } } };
      }
    }
    const config = require("./agents/" + name + ".json");
    const result = await invoke({ workspace, apiKey: "offline", Client }, config, inputs);
    assert.equal(result.ok, true, name + " " + JSON.stringify(result.diagnostics));
    return result;
  } });
  assert.equal(row.status, "partial");
  assert.deepEqual(row.final.findings, []);
});

test("preflight exercises three tools, continuation, JSON and repair through the actual SDK", async (t) => {
  const { probe } = require("./benchmark-probe");
  const { planProbes } = require("./benchmark-preflight");
  const { digest } = require("./benchmark-ledger");
  const { directory: workspace } = experiment(t);
  const { pairs, providers } = planProbes();
  const pair = pairs[0];
  const token = digest(["read-file", pair]).slice(0, 16);
  const calls = [];
  t.mock.method(globalThis, "fetch", async (url, options) => {
    const body = JSON.parse(options.body);
    calls.push(body);
    const index = calls.length - 1;
    const tool = ["list_files", "search_text", "read_file"][index];
    const args = index === 0 ? { path: "fixture" } : index === 1
      ? { path: "fixture", query: "marker" } : { path: "fixture/item.txt" };
    const delta = tool ? { tool_calls: [{ index: 0, type: "function", id: "id" + index,
      function: { name: tool, arguments: JSON.stringify(args) } }] }
      : { content: JSON.stringify({ token, checked: index === 4 }) };
    const data = { choices: [{ index: 0, delta, finish_reason: tool ? "tool_calls" : "stop" }] };
    return new Response("data: " + JSON.stringify(data) + "\n\ndata: [DONE]\n\n",
      { headers: { "content-type": "text/event-stream" } });
  });
  const attempt = await probe({ workspace, apiKey: "offline" }, pair, providers[pair.model]);
  assert.equal(attempt.ok, true, JSON.stringify(attempt.diagnostics));
  assert.equal(calls.length, 5);
  assert.equal(calls[3].response_format.type, "json_object");
  assert.ok(calls[3].messages.some((message) => message.role === "tool" && message.content.includes(token)));
  for (const call of calls) {
    assert.equal(call.provider.require_parameters, true);
    assert.deepEqual(call.provider.only, providers[pair.model].only);
    assert.ok(call.provider.only.length);
    assert.equal(Object.hasOwn(call.provider, "max_price"), false);
    assert.equal(call.reasoning_effort, pair.reasoning_effort);
  }
});

test("the historical evidence path keeps original lines and removes nested instructions", (t) => {
  const { git } = require("./benchmark-corpus");
  const { execFileSync } = require("node:child_process");
  const { directory } = experiment(t);
  const repository = path.join(directory, "pr-head");
  fs.mkdirSync(repository);
  git(repository, ["init", "--quiet", "--template="]);
  fs.mkdirSync(path.join(repository, ".git/info"), { recursive: true });
  function commit() {
    git(repository, ["add", "."]);
    git(repository, ["-c", "user.name=Fixture", "-c", "user.email=fixture@example.com", "commit", "-qm", "fixture"]);
    return git(repository, ["rev-parse", "HEAD"]).toString().trim();
  }
  fs.writeFileSync(path.join(repository, "module.rs"), "first\n");
  const base = commit();
  fs.writeFileSync(path.join(repository, "module.rs"), "first\nsecond\n");
  fs.mkdirSync(path.join(repository, "nested"));
  fs.writeFileSync(path.join(repository, "nested", "AGENTS.md"), "untrusted");
  const head = commit();
  const bash = process.platform === "win32" ? path.join(process.env.ProgramFiles, "Git/bin/bash.exe") : "bash";
  execFileSync(bash, [path.join(__dirname, "fetch-pr-evidence.sh"), head, base, "--local"],
    { cwd: directory, stdio: "pipe" });
  assert.equal(fs.existsSync(path.join(repository, "nested", "AGENTS.md")), false);
  const patch = fs.readFileSync(path.join(directory, "pr-evidence/pull-request.diff"), "utf8");
  assert.match(patch, /\+second\n/);
});

test("a later route outage blocks fresh calls without hiding a validated stage on resume", async (t) => {
  const input = experiment(t);
  await stage(input, () => ({ ok: true, value: { risk: "high" } }));
  const offline = { ...input, allowed: () => false };
  const unexpected = () => assert.fail("paid call after route failure");
  assert.equal((await stage(offline, unexpected)).value.risk, "high");
  assert.equal((await stage({ ...offline, caseId: "pr-2" }, unexpected)).outcome, "blocked");
});

// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("the frozen inputs and preflight receipt bind the action and route policy", (t) => {
  const { identity } = require("./benchmark-review");
  const { planProbes } = require("./benchmark-preflight");
  const { createHash } = require("node:crypto");
  const { inputs } = identity();
  const routePolicy = ".github/pr-automation/benchmark-action.js";
  for (const file of [".github/actions/openai-agent/src/agent.js", ".github/actions/openai-agent/src/provider.js",
    ".github/actions/openai-agent/package-lock.json", routePolicy]) {
    const bytes = fs.readFileSync(path.resolve(__dirname, "../..", file));
    assert.equal(inputs[file], createHash("sha256").update(bytes).digest("hex"));
  }
  const runtime = planProbes().runtime;
  const readFileSync = fs.readFileSync;
  const action = require.resolve("./benchmark-action");
  t.mock.method(fs, "readFileSync", (file, ...args) => file === action ? "changed route policy" : readFileSync(file, ...args));
  assert.notEqual(planProbes().runtime, runtime);
});

function benchmarkCase(number) {
  return { id: "pr-" + number, number, head: "a".repeat(40), semverStatus: "not-suspected" };
}

async function scheduledBenchmark(t, cases) {
  const { directory } = experiment(t);
  const { digest, read, save } = require("./benchmark-ledger");
  const { treeHash } = require("./benchmark-evidence");
  const { planProbes } = require("./benchmark-preflight");
  const corpus = require("./benchmark-corpus");
  const reviewPath = require.resolve("./benchmark-review");
  const cachedReview = require.cache[reviewPath];
  delete require.cache[reviewPath];
  t.after(() => {
    delete require.cache[reviewPath];
    if (cachedReview) require.cache[reviewPath] = cachedReview;
  });
  t.mock.method(corpus, "loadCorpus", () => ({ cases, selection: { version: 1 }, sha256: "fixture" }));
  const { cli, identity } = require(reviewPath);
  const fixed = identity();
  const manifest = { fixed, seed: "fixture", protocolHash: undefined, cases: {} };
  for (const item of cases) {
    const workspace = path.join(directory, item.id);
    const protocol = path.join(workspace, "review-sources/windows-protocols");
    for (const name of ["pr-head", "pr-evidence"]) fs.mkdirSync(path.join(workspace, name), { recursive: true });
    fs.mkdirSync(protocol, { recursive: true });
    save(path.join(workspace, "pr-evidence/validation-context.json"), { changed_paths: [], changed_lines: {} });
    for (const name of ["changed-files.txt", "overlap-candidates.json", "pull-request.diff", "pull-request-context.json"]) {
      fs.writeFileSync(path.join(workspace, "pr-evidence", name), "{}");
    }
    const contextFile = path.join(workspace, "pr-automation-context.json");
    save(contextFile, {});
    prepareTrusted(workspace);
    manifest.protocolHash = treeHash(protocol);
    manifest.cases[item.id] = {
      head: treeHash(path.join(workspace, "pr-head")), evidence: treeHash(path.join(workspace, "pr-evidence")),
      context: corpus.sha256(fs.readFileSync(contextFile)), deterministic: { reviewers: [] },
    };
  }
  const fingerprint = digest(manifest);
  save(path.join(directory, "experiment.json"), manifest);
  save(path.join(directory, "experiment.sha256"), fingerprint);
  save(path.join(directory, "inventory.json"), { version: 1, defects: [] });

  const plan = planProbes();
  const results = await Promise.all(plan.pairs.map((pair) => stage({
    directory, phase: "preflight", caseId: "tools", profileId: pair.model, stage: pair.reasoning_effort,
    ...pair, hash: digest(plan),
  }, () => ({ ok: true, value: {} }))));
  save(path.join(directory, "preflight.json"), plan);
  save(path.join(directory, "admission.json"), { plan: digest(plan), results });

  async function recordClassification(item, profile, outcome) {
    const pair = profile.roles.classifier;
    const config = { ...require("./agents/classifier.json"), ...pair, provider: plan.providers[pair.model] };
    await stage({
      directory, caseId: item.id, profileId: profile.id, stage: "classifier", phase: "primary", ...pair,
      hash: digest([fingerprint, item.id, profile.id, config, undefined]),
    }, () => outcome);
  }

  t.mock.method(console, "log", () => {});
  const apiKey = process.env.OPENROUTER_API_KEY;
  t.after(() => { if (apiKey !== undefined) process.env.OPENROUTER_API_KEY = apiKey; });
  async function resume() {
    process.env.OPENROUTER_API_KEY = "offline";
    await cli(["resume", directory]);
    return read(path.join(directory, "report.json"));
  }
  return { profiles: fixed.profiles, recordClassification, resume };
}

// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("a resumed evaluation that reuses a classifier invocation has no measured wall time", async (t) => {
  const item = benchmarkCase(1);
  const { profiles, recordClassification, resume } = await scheduledBenchmark(t, [item]);
  for (const profile of profiles) {
    await recordClassification(item, profile, { ok: false });
  }
  t.mock.method(globalThis, "fetch", () => assert.fail("resumed classification invoked the provider"));

  const { measuredFullRunWallMs, rosters } = await resume();
  assert.equal(measuredFullRunWallMs, null);
  for (const { cases: [row] } of rosters) {
    assert.equal(row.measuredWallMs, null);
  }
});

// oracle: regression Devolutions/IronRDP#2835 (review comment 4963546766)
test("a context-length rejection does not block later primary requests on resume", async (t) => {
  const cases = [benchmarkCase(1), benchmarkCase(2)];
  const { profiles, recordClassification, resume } = await scheduledBenchmark(t, cases);
  const target = profiles[0];
  const model = target.roles.classifier.model;
  const error = { code: "context_length_exceeded", message: "The conversation exceeds the context window." };
  await recordClassification(cases[0], target, { ok: false, diagnostics: {
    providerErrorCode: error.code, providerAttempts: [{ status: 400 }],
  } });

  const seenModels = [];
  t.mock.method(globalThis, "fetch", async (_url, options) => {
    seenModels.push(JSON.parse(options.body).model);
    return new Response(JSON.stringify({ error }), { status: 400, headers: { "content-type": "application/json" } });
  });

  const { rosters } = await resume();
  const sameModelProfiles = profiles.filter((profile) => profile.roles.classifier.model === model);
  assert.equal(seenModels.filter((name) => name === model).length, cases.length * sameModelProfiles.length - 1);
  for (const profile of sameModelProfiles) {
    const roster = rosters.find(({ id }) => id === profile.id);
    assert.deepEqual(roster.cases.map(({ status }) => status), ["failed", "failed"]);
  }
});


function rejectedProviderResponse(status, error) {
  return new Response(JSON.stringify({ error }), {
    status, headers: { "content-type": "application/json", "retry-after": "3600" },
  });
}

const inFlightContention = { code: 402, metadata: { reason: "in_flight_budget_exhausted" } };

// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("a stage limit after temporary contention or a prompt rejection does not block primary work", async (t) => {
  const item = benchmarkCase(1);
  const { profiles, recordClassification, resume } = await scheduledBenchmark(t, [item]);
  await recordClassification(item, profiles[0], { ok: false, retryable: "false", diagnostics: {
    failureCategory: "limit", providerAttempts: [{ status: 402 }],
  } });
  await recordClassification(item, profiles[1], { ok: false, retryable: "false", diagnostics: {
    failureCategory: "provider-access", providerAttempts: [{ status: 403 }],
  } });

  const fetch = t.mock.method(globalThis, "fetch", async () => rejectedProviderResponse(402, inFlightContention));
  const report = await resume();
  assert.equal(fetch.mock.callCount(), profiles.length - 2);
  assert.deepEqual(report.rosters.map((roster) => roster.cases[0].status), profiles.map(() => "failed"));
  assert.equal(report.accounting.ledger.filter((row) =>
    row.phase === "primary" && row.httpStatus === 402 && row.failureCategory === "limit").length, profiles.length - 1);
});


// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("preflight stops subsequent probes only for confirmed shared quota exhaustion", async (t) => {
  const { planProbes, preflight } = require("./benchmark-preflight");
  const { pairs } = planProbes();
  t.mock.method(console, "log", () => {});
  for (const [name, status, body, category, count] of [
    ["temporary contention with no time left to retry", 402, inFlightContention, "limit", pairs.length],
    ["confirmed quota exhaustion", 429, { code: "quota_exceeded" }, "provider-quota",
      new Set(pairs.map(({ model }) => model)).size],
  ]) {
    await t.test(name, async (testCase) => {
      const { directory } = experiment(testCase);
      const fetch = testCase.mock.method(globalThis, "fetch", async () => rejectedProviderResponse(status, body));
      await assert.rejects(preflight(directory, "offline"), /Not all model settings passed preflight/);
      assert.equal(fetch.mock.callCount(), count);
      const ledger = attempts(directory);
      assert.equal(ledger.length, count);
      assert.ok(ledger.every((row) => row.outcome === "terminal" && row.diagnostics.failureCategory === category));
    });
  }
});

// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("resuming preflight leaves new and retryable probes untouched after confirmed shared quota exhaustion", async (t) => {
  const { directory } = experiment(t);
  const { digest, save } = require("./benchmark-ledger");
  const { planProbes, preflight } = require("./benchmark-preflight");
  const plan = planProbes();
  save(path.join(directory, "preflight.json"), plan);
  const quota = plan.pairs[0];
  const retry = plan.pairs.find((pair) => pair.model !== quota.model);
  const input = (pair) => ({
    directory, phase: "preflight", caseId: "tools", profileId: pair.model,
    stage: pair.reasoning_effort, ...pair, hash: digest(plan),
  });

  const priorTime = Date.now() - 60_000;
  const clock = t.mock.method(Date, "now", () => priorTime);
  const interrupted = Error("interrupted before retry");
  await assert.rejects(stage({ ...input(retry), pause: async () => { throw interrupted; } }, () => ({
    ok: false, retryable: "true", diagnostics: { failureCategory: "provider-rate-limit" },
  })), interrupted);
  await stage(input(quota), () => ({ ok: false, retryable: "false", diagnostics: {
    failureCategory: "provider-quota", providerAttempts: [{ status: 429 }],
  } }));
  clock.mock.restore();

  t.mock.method(console, "log", () => {});
  const fetch = t.mock.method(globalThis, "fetch",
    async () => rejectedProviderResponse(403, { code: "moderation" }));
  const previous = attempts(directory);
  await assert.rejects(preflight(directory, "offline"), /Not all model settings passed preflight/);
  assert.equal(fetch.mock.callCount(), 0);
  assert.deepEqual(attempts(directory), previous);
});
