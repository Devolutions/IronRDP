"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");

// oracle: reference crates/ironrdp-agent/tests/live_e2e.rs and crates/ironrdp-testsuite-extra/tests/cliprdr_native.
test("optional checks identify ignored tests or unprovisioned corpus validation", () => {
  const catalog = require("./optional-checks.json");
  assert.deepEqual(Object.keys(catalog).sort(), ["checks", "version"]);
  assert.equal(catalog.version, 1);
  const ids = catalog.checks.map(check => check.id);
  assert.deepEqual(ids.sort(), [
    "agent-desktop", "agent-remoteapp", "clipboard-wayland", "clipboard-windows", "clipboard-x11",
    "external-corpus-correctness",
  ]);

  const selectors = new Set();
  for (const check of catalog.checks) {
    const { id, platform, prerequisites, recommendWhen, selector } = check;
    assert.deepEqual(Object.keys(check).sort(), ["id", "platform", "prerequisites", "recommendWhen", "selector"], id);
    for (const field of [platform, prerequisites, recommendWhen]) {
      assert.match(field, /\S/, id);
    }
    if (id === "external-corpus-correctness") {
      assert.equal(selector, null);
      continue;
    }

    assert.deepEqual(Object.keys(selector).sort(), ["case", "package", "target"], id);
    const agent = id.startsWith("agent-");
    assert.equal(selector.package, agent ? "ironrdp-agent" : "ironrdp-testsuite-extra", id);
    assert.equal(selector.target, agent ? "live_e2e" : "integration_tests_extra", id);
    assert.ok(!selectors.has(selector.case), id);
    selectors.add(selector.case);

    const module = {
      "clipboard-wayland": "live",
      "clipboard-windows": "windows_live",
      "clipboard-x11": "linux",
    }[id];
    const source = agent ? "live_e2e.rs" : "cliprdr_native/" + module + ".rs";
    const file = path.resolve(__dirname, "../../crates", selector.package, "tests", source);
    const rust = fs.readFileSync(file, "utf8");
    const prefix = agent ? "" : "cliprdr_native::" + module + "::";
    const ignored = rust.matchAll(/^#\[test\]\s+#\[ignore[^\n]*\]\s+fn (\w+)\(/gm);
    assert.ok(Array.from(ignored, match => prefix + match[1]).includes(selector.case), id);
  }
});
