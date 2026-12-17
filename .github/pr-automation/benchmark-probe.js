"use strict";

const fs = require("node:fs");
const path = require("node:path");

// Exercise semantic repair after the no-tools JSON turn. No production evaluator
// ever receives this fixture or validator.
function verify(candidate, { metadata, repairAttempt }) {
  if (repairAttempt === 0) return { ok: false, reason: "Change the field checked to true" };
  if (candidate.token !== metadata.token || candidate.checked !== true) {
    return { ok: false, reason: "Copy the marker value exactly and set checked to true" };
  }
  return { ok: true };
}

async function probe(context, pair, priceCap) {
  const { invoke } = require("./benchmark-action");
  const { digest, save } = require("./benchmark-ledger");
  const { workspace } = context;
  const token = digest(["read-file", pair]).slice(0, 16);
  fs.mkdirSync(path.join(workspace, "fixture"), { recursive: true });
  fs.writeFileSync(path.join(workspace, "fixture/item.txt"), "marker=" + token);
  fs.writeFileSync(path.join(workspace, "task.md"), [
    "Use exactly three tools, one at a time. First list_files on fixture.",
    "Then search_text in fixture for marker. Finally read_file on fixture/item.txt.",
    "Copy the value after marker= to token and set checked to false.",
    "If validation requests a correction, change only the requested field.",
  ].join(" "));
  fs.copyFileSync(__filename, path.join(workspace, "verify.js"));
  save(path.join(workspace, "answer.json"), { type: "object", additionalProperties: false,
    properties: { token: { type: "string" }, checked: { type: "boolean" } }, required: ["token", "checked"] });
  const SDK = context.Client || require("node:module").createRequire(
    require.resolve("../actions/openai-agent/src/main"))("openai");
  const seen = new Set();
  class ObservedClient extends SDK {
    constructor(options) {
      super(options);
      const completions = this.chat.completions;
      const create = completions.create.bind(completions);
      completions.create = (request, opts) => {
        const names = new Map();
        for (const message of request.messages) {
          for (const call of message.tool_calls || []) names.set(call.id, call.function.name);
          if (message.role !== "tool") continue;
          const name = names.get(message.tool_call_id);
          if (name && JSON.parse(message.content).ok === true &&
              message.content.includes(name === "list_files" ? "item.txt" : token)) seen.add(name);
        }
        return create(request, opts);
      };
    }
  }
  const result = await invoke({ ...context, Client: ObservedClient }, {
    id: "probe", ...pair, provider: { max_price: priceCap, require_parameters: true },
    prompt_file: "task.md", schema_file: "answer.json", allowed_files: [], allowed_roots: ["fixture"],
    max_turns: 8, max_tool_calls: 3, max_output_repair_attempts: 2, max_request_retries: 4,
    stage_timeout_ms: 300000,
  }, { validator: "verify.js#verify", "validator-metadata": JSON.stringify({ token }) });
  const { toolCallCount, outputRepairCount, providerAttempts } = result.diagnostics;
  if (result.ok && (toolCallCount !== 3 || seen.size !== 3 || !outputRepairCount ||
      !providerAttempts.some((row) => row.activity === "finalizing"))) {
    return { ok: false, retryable: "false", diagnostics: { ...result.diagnostics, failureCategory: "probe" } };
  }
  return result;
}

module.exports = { probe, verify };
