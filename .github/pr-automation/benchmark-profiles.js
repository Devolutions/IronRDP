"use strict";

const { readFileSync } = require("node:fs");
const { join } = require("node:path");

const ROLES = Object.freeze([
  "classifier", "protocol", "skeptical", "intent-drift", "intent-review", "test",
  "dependency", "code-compressor", "rust-style", "general-reviewer",
]);
const EFFORTS = new Set(["low", "high", "max"]);
const EXCLUDED_MODELS = ["deepseek/deepseek-v4.1-flash-1214", "meta/muse-ember-1.1", "z-ai/glm-5.4", "deepseek/deepseek-v4-pro-0813"];
const CEILING = Object.freeze({ prompt: 1.2, completion: 4, request: 0 });
const PROFILE_IDS = new Set(["R0", "R1", "R2", "R3", "R4"]);
const MODEL_ID = /^[a-z0-9][a-z0-9-]*\/[a-z0-9][a-z0-9.-]*$/;
const REQUIRED_PARAMETERS = ["reasoning_effort", "tools", "tool_choice", "response_format",
  "structured_outputs"];

function isRecord(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function hasKeys(value, keys) {
  return isRecord(value) && Object.keys(value).length === keys.length &&
    keys.every((key) => Object.hasOwn(value, key));
}

function validatePriceCap(cap) {
  const keys = Object.keys(CEILING);
  if (!hasKeys(cap, keys) || keys.some((key) =>
    !Number.isFinite(cap[key]) || cap[key] < 0 || cap[key] > CEILING[key])) {
    throw new Error("benchmark prices exceed the GLM 5.4 ceiling or omit a price component");
  }
  return cap;
}

function validateAssignment(settings, excludedModels = EXCLUDED_MODELS) {
  if (!hasKeys(settings, ["model", "reasoning_effort"]) ||
      typeof settings.model !== "string" || !MODEL_ID.test(settings.model) ||
      /(?:^|[-/])latest(?:$|[-.])/.test(settings.model) ||
      !EFFORTS.has(settings.reasoning_effort)) {
    throw new Error("benchmark assignments require an exact model and an explicit reasoning effort");
  }
  if (EXCLUDED_MODELS.includes(settings.model) || excludedModels.includes(settings.model)) {
    throw new Error(`benchmark model is excluded: ${settings.model}`);
  }
  return settings;
}

function validateProfiles(manifest) {
  if (!isRecord(manifest) || !Number.isSafeInteger(manifest.version) || manifest.version < 1 ||
      !/^[a-f0-9]{40}$/.test(manifest.baselineCommit)) {
    throw new Error("benchmark profiles require a version and frozen baseline commit");
  }
  validatePriceCap(manifest.priceCap);
  if (!Array.isArray(manifest.excludedModels) ||
      EXCLUDED_MODELS.some((model) => !manifest.excludedModels.includes(model))) {
    throw new Error("benchmark profiles must keep the account exclusions");
  }
  if (!Array.isArray(manifest.profiles) || manifest.profiles.length !== PROFILE_IDS.size ||
      new Set(manifest.profiles.map((profile) => profile?.id)).size !== PROFILE_IDS.size ||
      manifest.profiles.some((profile) => !PROFILE_IDS.has(profile?.id))) {
    throw new Error("benchmark requires exactly the five profiles R0 through R4");
  }
  const rosters = new Set();
  for (const profile of manifest.profiles) {
    if (!hasKeys(profile.roles, ROLES)) {
      throw new Error(`benchmark profile ${profile.id} must explicitly assign all ten roles`);
    }
    const fingerprint = JSON.stringify(ROLES.map((role) => {
      const { model, reasoning_effort } =
        validateAssignment(profile.roles[role], manifest.excludedModels);
      return [model, reasoning_effort];
    }));
    if (rosters.has(fingerprint)) throw new Error("benchmark profiles must have distinct rosters");
    rosters.add(fingerprint);
  }
  return manifest;
}

function profilePairs(manifest) {
  validateProfiles(manifest);
  const pairs = new Map();
  for (const profile of manifest.profiles) {
    for (const role of ROLES) {
      const { model, reasoning_effort } = profile.roles[role];
      pairs.set(`${model}:${reasoning_effort}`, { model, reasoning_effort });
    }
  }
  return [...pairs.values()];
}

function readProfileData(filename) {
  return JSON.parse(readFileSync(join(__dirname, "benchmarks", "profiles", filename), "utf8"));
}

function loadProfiles() {
  return validateProfiles(readProfileData("rosters-v2.json"));
}

function catalogRate(value) {
  if (typeof value === "string" && /^\d+(?:\.\d+)?(?:e-\d+)?$/i.test(value)) value = Number(value);
  return Number.isFinite(value) && value >= 0 ? value : null;
}

const PRICING_KEYS = new Set([
  "prompt", "completion", "request", "input_cache_read", "input_cache_write", "discount",
  "image", "audio", "video", "web_search", "overrides",
]);
const OVERRIDE_KEYS = new Set([
  ...PRICING_KEYS, "utc_start", "utc_end", "utc_days", "min_prompt_tokens", "max_prompt_tokens",
]);

function capMatches(pricing, cap) {
  const prompt = catalogRate(pricing.prompt);
  const completion = catalogRate(pricing.completion);
  // A catalog endpoint omits the optional request price when it has token pricing alone.
  const request = Object.hasOwn(pricing, "request") ? catalogRate(pricing.request) : 0;
  return prompt !== null && completion !== null && request !== null &&
    prompt <= cap.prompt / 1_000_000 && completion <= cap.completion / 1_000_000 &&
    request <= cap.request;
}

function qualifyPublicEndpoints(catalogEntry, model, cap = CEILING) {
  validatePriceCap(cap);
  if (catalogEntry?.id !== model || !Array.isArray(catalogEntry.endpoints)) {
    throw new Error(`public endpoint data is unavailable for exact model ${model}`);
  }
  return catalogEntry.endpoints.filter((endpoint) => {
    const pricing = endpoint?.pricing;
    if (!isRecord(pricing) || typeof endpoint.tag !== "string" ||
        Object.keys(pricing).some((key) => !PRICING_KEYS.has(key)) ||
        isDiscounted(endpoint, pricing) || !capMatches(pricing, cap) ||
        endpoint.supports_tool_choice?.auto === false ||
        !Array.isArray(endpoint.supported_parameters) ||
        !REQUIRED_PARAMETERS.every((parameter) => endpoint.supported_parameters.includes(parameter))) {
      return false;
    }
    // OpenRouter can attach price overrides for a context tier or schedule. Every advertised
    // override must fit after inheriting only the components omitted by that override.
    return pricing.overrides === undefined ||
      (Array.isArray(pricing.overrides) && pricing.overrides.every((override) =>
        isRecord(override) && Object.keys(override).every((key) => OVERRIDE_KEYS.has(key)) &&
        !isDiscounted(endpoint, override) && capMatches({ ...pricing, ...override }, cap)));
  });
}

function qualifiedProvider(catalog, model, cap = CEILING) {
  const eligible = qualifyPublicEndpoints(catalog, model, cap);
  const rejected = catalog.endpoints.filter((endpoint) => !eligible.includes(endpoint));
  // OpenRouter matches slug prefixes. A provider or variant may also select a
  // more specific route with an ineligible rate, even under the price cap.
  const tags = eligible.map(({ tag }) => tag).filter((tag) =>
    !rejected.some((endpoint) => endpoint.tag === tag || endpoint.tag?.startsWith(tag + "/")));
  const only = [...new Set(tags)].sort();
  if (!only.length) throw new Error("No unambiguous qualifying endpoints for " + model);
  return { max_price: cap, require_parameters: true, only };
}

function isDiscounted(endpoint, pricing) {
  return (pricing.discount !== undefined && catalogRate(pricing.discount) !== 0) ||
    /(?:^|\/)(?:batch|flex|free|spot|promo)(?:\/|$)/i.test(endpoint.tag) ||
    (endpoint.service_tier != null && endpoint.service_tier !== "standard");
}

function loadPublicCatalog(manifest = loadProfiles()) {
  const ids = new Set(profilePairs(manifest).map(({ model }) => model));
  ids.add(manifest.priceReference.model);
  return Object.fromEntries([...ids].map((id) => {
    const { fields, rows, ...metadata } = readProfileData(id.replace("/", "--") + ".json");
    const endpoints = rows.map((row) => Object.fromEntries(fields.map((key, index) =>
      [key, row[index]])));
    return [id, { ...metadata, endpoints }];
  }));
}

function loadModelEvidence() {
  return readProfileData("model-evidence-v1.json");
}

module.exports = {
  ROLES, loadModelEvidence, loadProfiles, loadPublicCatalog, profilePairs, qualifiedProvider, qualifyPublicEndpoints, validateAssignment, validatePriceCap,
  validateProfiles,
};
