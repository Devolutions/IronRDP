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
