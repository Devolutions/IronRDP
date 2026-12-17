"use strict";

const assert = require("node:assert/strict");
const test = require("node:test");

const { loadProfiles } = require("./benchmark-profiles");

test("the reference retains every exact #2818 assignment and explicitly requests high", () => {
  // oracle: reference Devolutions/IronRDP@7f949785872d8e4f378773bfac12b986242f06d0:.github/pr-automation/agents
  const manifest = loadProfiles();
  assert.equal(manifest.baselineCommit, "7f949785872d8e4f378773bfac12b986242f06d0");
  const reference = manifest.profiles.find((profile) => profile.id === "R0");
  assert.deepEqual(Object.entries(reference.roles).map(([role, settings]) =>
    [role, settings.model, settings.reasoning_effort]).sort(), [
    ["classifier", "z-ai/glm-5.3-flash", "high"],
    ["code-compressor", "z-ai/glm-5.3-flash", "high"],
    ["dependency", "z-ai/glm-5.3", "high"],
    ["general-reviewer", "z-ai/glm-5.3", "high"],
    ["intent-drift", "z-ai/glm-5.3", "high"],
    ["intent-review", "z-ai/glm-5.3", "high"],
    ["protocol", "z-ai/glm-5.3", "high"],
    ["rust-style", "z-ai/glm-5.3-flash", "high"],
    ["skeptical", "deepseek/deepseek-v4.1-flash", "high"],
    ["test", "z-ai/glm-5.3", "high"],
  ]);
});

test("paid candidate assignments cannot use an excluded model or an inherited effort", () => {
  // oracle: intent .github/pr-automation/benchmark-review.intent.md §Local review benchmark
  const { validateProfiles } = require("./benchmark-profiles");
  const drafts = [
    ["excluded", { model: "z-ai/glm-5.4", reasoning_effort: "high" }],
    ["excluded", { model: "deepseek/deepseek-v4-pro-0813", reasoning_effort: "max" }],
    ["explicit reasoning effort", { model: "z-ai/glm-5.3" }],
  ];
  for (const [expected, assignment] of drafts) {
    const manifest = loadProfiles();
    manifest.profiles[0].roles.classifier = assignment;
    assert.throws(() => validateProfiles(manifest), new RegExp(expected));
  }
});

test("ordinary route eligibility checks every context tier and flat fee component", () => {
  // oracle: intent .github/actions/openai-agent/INTENT.md §Provider price constraints
  const { qualifyPublicEndpoints } = require("./benchmark-profiles");
  const model = "z-ai/glm-5.3-flash";
  const supported_parameters = ["reasoning_effort", "tools", "tool_choice", "response_format",
    "structured_outputs"];
  const pricing = { prompt: "0.0000012", completion: "0.000004" };
  const endpoints = [
    { tag: "ordinary", pricing },
    { tag: "surcharge", pricing: { ...pricing, request: "0.000000001" } },
    { tag: "long", pricing: { ...pricing, overrides: [{ min_prompt_tokens: 200000, completion: "0.0000041" }] } },
    { tag: "discount", pricing: { ...pricing, discount: 0.2 } },
    { tag: "ordinary/flex", pricing },
    { tag: "unrecognized-tier", pricing: { ...pricing, context_tiers: [{ completion: "0.0000041" }] } },
  ].map((endpoint) => ({ ...endpoint, supported_parameters }));
  assert.deepEqual(qualifyPublicEndpoints({ id: model, endpoints }, model).map(({ tag }) => tag), ["ordinary"]);
});
