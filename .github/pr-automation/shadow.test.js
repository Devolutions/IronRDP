"use strict";

const fs = require("node:fs");
const path = require("node:path");
const assert = require("node:assert/strict");
const test = require("node:test");
const { collect, summary } = require("./shadow");

const pr = {
  number: 42, title: "Paste on X11", body: "private",
  base: { sha: "a".repeat(40) }, head: { sha: "b".repeat(40) },
};
const env = {
  GITHUB_REPOSITORY: "Devolutions/IronRDP", GITHUB_SHA: pr.base.sha,
  GITHUB_RUN_ID: "123", GITHUB_RUN_ATTEMPT: "2",
  GITHUB_TOKEN: "github-secret", OPENROUTER_API_KEY: "router-secret",
};
const selected = { id: "clipboard-x11", reason: "direct", minutes: 5 };

async function simulate(picks, { response, files, environment = env } = {}) {
  const calls = [];
  const record = await collect(pr, environment, async (url, options) => {
    calls.push({ url, options });
    if (url.startsWith("https://api.github.com/")) {
      return Response.json({
        merge_base_commit: { sha: "c".repeat(40) },
        files: files ?? [{
          filename: "src/x11.rs", status: "modified", additions: 1, deletions: 0,
          patch: "@@ -1 +1 @@ fn paste() {\n+private",
        }],
      });
    }
    return response ?? Response.json({
      choices: [{ finish_reason: "stop", message: { content: JSON.stringify({ checks: picks }) } }],
      usage: { prompt_tokens: 30, completion_tokens: 12, total_tokens: 42, cost: 0.01 },
      reasoning: "private",
    });
  });
  record.timestamp = "2026-12-01T00:00:00Z";
  return { record, calls };
}

// oracle: reference .github/pr-automation/optional-checks.md and OpenRouter chat completions usage fields.
test("one immutable comparison and one request yield a sanitized, costed recommendation", async () => {
  const { record, calls } = await simulate([selected]);
  assert.equal(calls.length, 2);
  assert.equal(calls[0].url, `https://api.github.com/repos/Devolutions/IronRDP/compare/${pr.base.sha}...${pr.head.sha}?per_page=1`);
  assert.equal(calls[1].url, "https://openrouter.ai/api/v1/chat/completions");
  assert.doesNotMatch(JSON.stringify(calls[0]), /router-secret/);
  assert.doesNotMatch(JSON.stringify(calls[1]), /github-secret|private/);
  assert.match(calls[1].options.body, /Paste on X11/);
  assert.match(calls[1].options.body, /src\/x11.rs/);
  assert.match(calls[1].options.body, /external-corpus-correctness/);
  assert.equal(record.status, "selected");
  assert.deepEqual(record.recommendations, [{ ...selected, estimateSource: "model" }]);
  assert.equal(record.totalTokens, 42);
  assert.equal(record.costCredits, 0.01);
  assert.match(summary(record), /clipboard-x11/);
  assert.doesNotMatch(JSON.stringify(record) + summary(record), /private|secret|src\/x11.rs|Paste on X11/);
});

// oracle: reference .github/pr-automation/optional-checks.md
test("no recommendation differs from invalid or unavailable decisions", async () => {
  assert.equal((await simulate([])).record.status, "empty");
  for (const picks of [[selected, selected], [{ ...selected, id: "arbitrary" }],
    [{ ...selected, reason: "private" }], [{ ...selected, minutes: -1 }], [null], "private"]) {
    const { record } = await simulate(picks);
    assert.equal(record.status, "invalid-output");
    assert.equal(record.costCredits, 0.01);
    assert.equal(record.recommendations, null);
    assert.doesNotMatch(JSON.stringify(record), /private/);
  }
  const { record } = await simulate([], { response: new Response("private", { status: 429 }) });
  assert.equal(record.status, "service-error");
  assert.equal(record.httpStatus, 429);
  assert.equal(record.costCredits, null);
  assert.equal(record.recommendations, null);
  assert.doesNotMatch(summary(record), /private/);
});

// oracle: mutant sending incomplete evidence to the model
test("unavailable evidence or secrets do not prompt the provider", async () => {
  for (const options of [{ files: [] }, { environment: { ...env, OPENROUTER_API_KEY: "" } }]) {
    const { record, calls } = await simulate([], options);
    assert.equal(record.status, "input-unavailable");
    assert.equal(record.recommendations, null);
    assert.ok(calls.every(call => !call.url.includes("openrouter")));
  }
});

// oracle: mutant omitting the file limit or retaining raw hunks
test("bounded evidence reports omitted files and retains only function identifiers", async () => {
  const files = Array(75).fill({ filename: "example.rs", patch: "@@ -1 +1 @@ fn name() {\n+private" });
  const { record, calls } = await simulate([], { files });
  assert.equal(record.truncated, true);
  assert.equal(record.filesReturned, 75);
  const evidence = JSON.parse(JSON.parse(calls[1].options.body).messages[1].content);
  assert.equal(evidence.changes.length, 60);
  assert.deepEqual(evidence.changes[0].functions, ["name"]);
  assert.doesNotMatch(calls[1].options.body, /private/);
});

const { analyze } = require("./shadow-report");
const merge = {
  pr: 42, head: pr.head.sha, revision: "d".repeat(40), mergedAt: "2030-01-01T00:00:00Z",
};
const failure = {
  id: "clipboard-x11", revision: merge.revision, catalogVersion: 1, platform: "Linux",
  configuration: "default", outcome: "failure", run: "401", attempt: 1, completedAt: "2031-01-01T00:00:00Z",
};

// oracle: reference two identical exports and one distinct rerun of a five-minute recommendation
test("first decisions count once, even though reruns also incur inference cost", async () => {
  const { record } = await simulate([selected]);
  const rerun = { ...record, attempt: "3", recommendations: [], status: "empty" };
  const missed = { ...failure, id: "clipboard-wayland" };
  const report = analyze([rerun, record, record], [merge], [failure, missed], "Linux", "default");
  assert.equal(report.selectionRate, 1);
  assert.equal(report.attempts, 2);
  assert.equal(report.estimatedMinutes, 5);
  assert.equal(report.knownCredits, 0.02);
  assert.equal(report.matched, 1);
  assert.equal(report.missed, 1);
  assert.equal(report.unknown, 3);
});

// oracle: reference .github/pr-automation/optional-checks.md
test("unrelated failures, invalid predictions and conflicting reruns stay unknown", async () => {
  const { record } = await simulate([]);
  for (const change of [
    { completedAt: undefined }, { completedAt: record.timestamp }, { completedAt: merge.mergedAt },
    { revision: "f".repeat(40) }, { platform: "Windows" }, { configuration: "other" }, { catalogVersion: 2 },
  ]) {
    const report = analyze([record], [merge], [{ ...failure, ...change }], "Linux", "default");
    assert.equal(report.missed, 0);
  }
  const flaky = analyze([record], [merge], [failure, { ...failure, attempt: 2, outcome: "pass" }], "Linux", "default");
  assert.equal(flaky.missed, 0);
  assert.equal(flaky.rows.find(row => row.id === failure.id).outcome, "flaky");
  const invalid = await simulate([{ ...selected, id: "other" }]);
  const report = analyze([invalid.record], [merge], [failure], "Linux", "default");
  assert.equal(report.missed, 0);
  assert.equal(report.selectionRate, null);
});

// oracle: reference .github/pr-automation/optional-checks.md
test("corpus correctness requires the same manifest and successful acquisition", async () => {
  const { record } = await simulate([]);
  const result = { ...failure, id: "external-corpus-correctness", corpusVersion: record.corpusVersion };
  const report = changes => analyze([record], [merge], [{ ...result, ...changes }], "Linux", "default");
  assert.equal(report({ acquired: true }).missed, 1);
  assert.equal(report({ acquired: true, corpusVersion: "other" }).missed, 0);
  assert.equal(report({}).missed, 0);
  const unavailable = report({ outcome: "acquisition-failure" });
  assert.equal(unavailable.missed, 0);
  assert.equal(unavailable.rows.find(row => row.id === result.id).outcome, "acquisition-failure");
});

// oracle: spec .github/PR_AUTOMATION.md `Configuration and upgrades
test("OpenRouter uses the protected environment and a read-only default branch checkout", () => {
  const workflow = fs.readFileSync(path.join(__dirname, "../workflows/optional-checks.yml"), "utf8");
  assert.match(workflow, /^    environment: llm-providers\r?$/m);
  assert.match(workflow, /OPENROUTER_API_KEY: \$\{\{ secrets\.OPENROUTER_API_KEY \}\}/);
  assert.match(workflow, /ref: \$\{\{ github\.sha \}\}/);
  assert.doesNotMatch(workflow, /: write|pull_request\.head\.(ref|sha)/);
});

// oracle: mutant matching a prediction to a merge that predates it
test("a late prediction cannot explain an earlier merge", async () => {
  const { record } = await simulate([]);
  const earlier = { ...merge, mergedAt: record.timestamp };
  const report = analyze([record], [earlier], [failure], "Linux", "default");
  assert.equal(report.missed, 0);
  assert.equal(report.selectionRate, null);

  const otherHead = { ...merge, head: "e".repeat(40) };
  const direct = { ...failure, revision: record.head };
  const late = analyze([record], [{ ...otherHead, mergedAt: record.timestamp }], [direct], "Linux", "default");
  assert.equal(late.missed, 0);
  assert.equal(late.selectionRate, null);
  assert.equal(analyze([record], [otherHead], [failure], "Linux", "default").missed, 0);
});

// oracle: mutant counting a Windows-only recommendation on Linux
test("a subsequent result for this head takes precedence over a merge proxy", async () => {
  const { record } = await simulate([{ ...selected, id: "clipboard-windows" }]);
  const head = { ...failure, revision: record.head };
  const report = analyze([record], [merge], [head, { ...failure, outcome: "pass" }], "Linux", "default");
  assert.equal(report.missed, 1);
  assert.equal(report.estimatedMinutes, 0);
  assert.equal(report.selectionRate, 0);
  assert.equal(report.rows.find(row => row.id === failure.id).source, "head");
  const earlier = { ...head, completedAt: record.timestamp };
  assert.equal(analyze([record], [], [earlier], "Linux", "default").missed, 0);
});

// oracle: reference .github/pr-automation/optional-checks.md
test("a failed acquisition and a later verified discrepancy remain distinct", async () => {
  const { record } = await simulate([]);
  const result = { ...failure, id: "external-corpus-correctness", corpusVersion: record.corpusVersion };
  const report = analyze([record], [merge], [
    { ...result, outcome: "acquisition-failure" }, { ...result, attempt: 2, acquired: true },
  ], "Linux", "default");
  assert.equal(report.missed, 1);
  assert.equal(report.rows.find(row => row.id === result.id).results.length, 2);
});
