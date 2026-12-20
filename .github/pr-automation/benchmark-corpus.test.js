"use strict";

const assert = require("node:assert/strict");
const { test } = require("node:test");
const { rankCandidates } = require("./benchmark-corpus");

// SHA-256 independently checked over the UTF-8 JSON tuples in the corpus description.
test("the frozen seed ranks candidates within their production sizes", () => {
  const repository = "Devolutions/IronRDP";
  const head = "a".repeat(40);
  const pool = [
    { repository, number: 4, head, size: { label: "size/M" } },
    { repository, number: 1, head, size: { label: "size/XS" } },
    { repository, number: 3, head, size: { label: "size/XS" } },
    { repository, number: 2, head, size: { label: "size/XS" } },
  ];
  const expected = [3, 1, 2];
  assert.deepEqual(rankCandidates(pool, "testing", "size/XS").map((candidate) => candidate.number), expected);
  assert.deepEqual(rankCandidates(pool.toReversed(), "testing", "size/XS").map((candidate) => candidate.number), expected);
});

test("discovery freezes the first correction's Git parent rather than the preceding listed commit", () => {
  const { discover } = require("./benchmark-corpus-discover");
  const commits = [
    { oid: "1".repeat(40), messageHeadline: "feat: start the change", parents: { nodes: [] } },
    { oid: "2".repeat(40), messageHeadline: "docs: explain behavior", parents: { nodes: [{ oid: "1".repeat(40) }] } },
    { oid: "3".repeat(40), messageHeadline: "fix: retain the selected value", parents: { nodes: [{ oid: "1".repeat(40) }] } },
    { oid: "4".repeat(40), messageHeadline: "fix: report a failed lookup", parents: { nodes: [{ oid: "3".repeat(40) }] } },
  ];
  const pr = {
    number: 10, baseRefName: "master", mergeCommit: { oid: "5".repeat(40) },
    commits: { totalCount: commits.length, nodes: commits.map((commit) => ({ commit })) },
  };
  const [candidate] = discover([pr], []);
  assert.equal(candidate.head, commits[0].oid);
  assert.equal(candidate.correction, commits[2].oid);
});

test("the committed corpus is complete and follows its recorded screened order", () => {
  const { loadCorpus } = require("./benchmark-corpus");
  const { cases, selection } = loadCorpus();
  const labels = [
    ...Array(5).fill("size/XS"), ...Array(4).fill("size/S"), ...Array(3).fill("size/M"),
    ...Array(2).fill("size/L"), "size/XL", "size/XXL",
  ];
  assert.deepEqual(cases.map((row) => row.size.label), labels);
  assert.equal(new Set(cases.map((row) => row.number)).size, 16);
  assert.equal(selection.screening.filter((row) => row.disposition === "accepted").length, 16);
});

// oracle: regression https://github.com/Devolutions/IronRDP/commit/f50d31b6ffb1ba05d6b4b8102f70be11ae121450
test("the default inventory attributes checkout failure to the added token input", () => {
  const { loadInventory, loadCorpus } = require("./benchmark-corpus");
  const { cases } = loadCorpus();
  const inventory = loadInventory();
  assert.equal(inventory.version, 2);
  const labeler = inventory.defects.filter((item) => item.caseId === "pr-1494");
  assert.deepEqual(labeler.map((item) => item.correctiveCommit), ["f50d31b6ffb1ba05d6b4b8102f70be11ae121450"]);
  assert.equal(new Set(inventory.defects.map((item) => item.id)).size, inventory.defects.length);
  assert.deepEqual(new Set(inventory.defects.map((item) => item.caseId)), new Set(cases.map((item) => item.id)));
});


// oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
test("a later correction must strictly follow the original commit and merge instants", async (t) => {
  const { discover } = require("./benchmark-corpus-discover");
  const originalAt = "2026-02-20T09:00:00Z";
  const mergedAt = "2026-02-20T10:00:00Z";
  const correctionAt = "2026-02-20T11:00:00Z";
  const head = "a".repeat(40);
  for (const [name, committedDate, mergeDate, date, expected] of [
    ["later despite an earlier clock time", originalAt, mergedAt, "2026-02-20T06:00:00-05:00", 1],
    ["earlier despite a later clock time", originalAt, mergedAt, "2026-02-20T18:30:00+09:00", 0],
    ["equal to the merge", originalAt, mergedAt, "2026-02-20T19:00:00+09:00", 0],
    ["equal to the original commit", originalAt, "2026-02-20T08:00:00Z", "2026-02-20T18:00:00+09:00", 0],
    ["malformed original timestamp", "2026-01-xxT09:00:00Z", mergedAt, correctionAt, 0],
    ["missing merge timestamp", originalAt, undefined, correctionAt, 0],
    ["missing correction timestamp", originalAt, mergedAt, undefined, 0],
    ["timezone-free correction timestamp", originalAt, mergedAt, "2026-02-20T11:00:00", 0],
    ["impossible correction date", originalAt, mergedAt, "2026-02-30T19:00:00+09:00", 0],
  ]) {
    await t.test(name, () => {
      const pr = { number: 10, baseRefName: "master", headRefOid: head, mergedAt: mergeDate,
        mergeCommit: { oid: "b".repeat(40) }, commits: {
          totalCount: 1, nodes: [{ commit: { oid: head, committedDate } }],
        } };
      const later = { number: 11, title: "fix: correct the behavior", body: "Fixes #10.", date, oid: "c".repeat(40) };
      assert.equal(discover([pr], [later]).length, expected);
    });
  }
});
