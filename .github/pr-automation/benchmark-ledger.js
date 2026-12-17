"use strict";

const fs = require("node:fs");
const path = require("node:path");
const { createHash, randomUUID } = require("node:crypto");
const { setTimeout: wait } = require("node:timers/promises");

const digest = (value) => createHash("sha256").update(JSON.stringify(value)).digest("hex");
const read = (file) => JSON.parse(fs.readFileSync(file, "utf8"));
function save(file, value) {
  const tmp = file + "." + randomUUID();
  fs.writeFileSync(tmp, JSON.stringify(value, null, 2) + "\n", { flag: "wx", mode: 0o600, flush: true });
  fs.renameSync(tmp, file);
}

function attempts(directory, prefix = "") {
  const entries = [];
  for (const name of fs.readdirSync(directory).filter((file) => file.startsWith(prefix) && file.endsWith(".start.json"))) {
    const start = read(path.join(directory, name));
    const file = path.join(directory, name.replace(".start.", ".finish."));
    const entry = fs.existsSync(file) ? read(file) : { ...start, ok: false, outcome: "interrupted" };
    if (entry.id !== start.id || entry.hash !== start.hash) throw Error("Invalid ledger entry");
    entries.push(entry);
  }
  return entries.sort((a, b) => a.started - b.started || a.invocation - b.invocation);
}

async function stage({ directory, pause = wait, allowed = () => true, ...input }, invoke) {
  const id = digest([input.phase, input.caseId, input.profileId, input.stage]);
  const history = attempts(directory, id + ".");
  let last = history.at(-1);
  if (last && last.hash !== digest(input)) throw Error("Changed stage inputs");
  if (last && last.outcome !== "retry") {
    if (!last.ok) return last;
    const value = read(path.join(directory, id + ".result.json"));
    if (digest(value) !== last.resultHash) throw Error("Changed stage artifact");
    return { ...last, value };
  }
  for (let invocation = history.length + 1; invocation <= 3; invocation++) {
    const beforeWait = Date.now();
    if (last) await pause(Math.max(0, last.started + last.durationMs + last.waitMs - Date.now()));
    if (!allowed()) return { ok: false, outcome: "blocked" };
    const stem = path.join(directory, id + "." + invocation);
    const started = Date.now();
    const start = { ...input, id, hash: digest(input), invocation, started,
      actualWaitMs: last ? started - beforeWait : 0 };
    save(stem + ".start.json", start);
    const { ok, value, retryable, diagnostics } = await invoke();
    const transient = retryable === "true" || (retryable === undefined && diagnostics?.retryable === true);
    const outcome = ok ? (invocation === 1 ? "success" : "recovered")
      : !transient ? "terminal" : invocation === 3 ? "exhausted" : "retry";
    // At most two waits, totalling under 57 s even with jitter.
    const waitMs = outcome === "retry"
      ? Math.round(15000 * 2 ** (invocation - 1) * (1 + Math.random() / 4)) : 0;
    last = { ...start, ok, diagnostics, durationMs: Date.now() - start.started, outcome, waitMs };
    if (ok) {
      save(path.join(directory, id + ".result.json"), value);
      last.resultHash = digest(value);
    }
    save(stem + ".finish.json", last);
    if (outcome !== "retry") return { ...last, value };
  }
  throw Error("Invalid stage history");
}

module.exports = { attempts, digest, read, save, stage };
