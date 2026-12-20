# Review benchmark configurations

`rosters-v2.json` fixes five complete assignments across the ten production review roles.
R0 records the [#2818 roster](https://github.com/Devolutions/IronRDP/pull/2818) with explicit high effort on every role.
The proposed R1–R4 assignments used DeepSeek V4.1 Flash 1214 for every DeepSeek role and Muse Ember 1.1 for every GLM 5.3 role.
The substitutions left R0 and all requested efforts unchanged.
The account catalog omitted DeepSeek V4.1 Flash 1214 and Muse Ember 1.1, and both returned HTTP 404 during preflight.
The new grid uses the same `deepseek/deepseek-v4.1-flash` as R0 in place of 1214 and GLM 5.3 in place of Ember.
R1 allocates low effort to classification and Rust style while requesting max for protocol and final verification.
R2 uses DeepSeek throughout.
R3 uses GLM 5.3 upstream with the same DeepSeek verifier and requested efforts as R2.
R4 pairs GLM 5.3 discovery with DeepSeek verification at high effort.
Price and quality differences apply to whole configurations.
No dated DeepSeek or Ember score transfers to a replacement model.

## Candidate evidence

`model-evidence-v1.json` records published results with exact model versions, effort, harness, dataset, scores, and limitations.
The result rows represent separate metrics and different tasks.
The broader coding scores inform which families to try across roles and the direct-review evidence informs defect-discovery and verification hypotheses.
No exact published scores validate IronRDP classifier decisions, RDP specification interpretation, applicable intent boundaries, dependency necessity, or Rust test oracles.

The classifier and Rust style assignments test whether lowering effort preserves rule adherence.
Protocol assignments test DeepSeek and GLM source reasoning at the declared efforts, with semantic specification checks in local adjudication.
Skeptical discovery and final verification use the CodeReviewBench comparisons as whole-review evidence, with false acceptance and false rejection judged locally.
Intent drift, intent review, test review, dependency review, and behavior-preserving simplification use coding and comprehension proxies where direct evidence is unavailable.
The dated DeepSeek precision result motivates testing a related model as verifier.
R0 retains its GLM verifier and the whole-roster comparison cannot isolate the verifier model.

Luna remains outside the executable grid. Its high-effort Chat Completions tool compatibility needs account-specific verification. [OpenAI model documentation](https://developers.openai.com/api/docs/models/gpt-6-luna)

## Benchmark references

The comparison tests whether different assignments and reasoning efforts can lower cost without losing confirmed findings or missing more severe defects.
The sources below describe the tasks named in the reviewer selection guidance.
Only the scores in `model-evidence-v1.json` informed this comparison.

| Reference | Scope and limits |
| --- | --- |
| [ReviewBench](https://review-bench.ai/methodology/) | Review findings on pull requests. The methodology describes its categories as provisional. |
| [CodeReviewBench](https://codereviewbench.com/model/deepseek-v4.1-flash-1214) | Review results for a specific model version. |
| [SecPRBench](https://github.com/secprbench/secprbench) | Security review of vulnerable changes and paired fixes. |
| [MacroscopeBench](https://macroscope.com/benchmark) | Precision and recall on bug-introducing changes. |
| [AACR-Bench](https://arxiv.org/abs/2601.19494) | Code review with repository context. |
| [LongBench v2](https://github.com/THUDM/LongBench) | Comprehension across long inputs. |
| [IFBench](https://github.com/allenai/IFBench) | Adherence to verifiable instructions. |
| [TestGenEval](https://github.com/facebookresearch/testgeneval) | Generating and completing unit tests. |
| [SWE-bench Multilingual](https://www.swebench.com/multilingual) | Issue resolution in several languages, including Rust. |

## Public catalog

The six model files record public OpenRouter endpoint metadata retrieved on 2026-12-17.
The `fields` array names the columns in each `rows` record.
Each capture includes the catalog source, requested ID, advertised endpoint snapshot, provider, route tag, prices, context limits, relevant supported parameters, and declared tool-choice compatibility.
The GLM 5.4 reference is the `primeintellect` row identified by `priceReference` in `rosters-v2.json`.
The optional `exampleTag` is a local display preference for the report and has no effect on routing.
The excluded DeepSeek Pro model has no executable profile.
The public endpoint prices are per token except `request`, which is per call.
The ordinary-rate check excludes promotional discounts and opt-in flex, batch, and spot routes and checks advertised pricing overrides.
The runner freezes the qualifying route tags for each model and sends them in `provider.only` during preflight and evaluation.
A tag is excluded if it would also match a disqualified variant in the catalog.
When refreshing the catalog, update the matching lists in the production agent configurations and repeat account preflight.
Account restrictions still apply, and the static snapshot cannot detect later changes to discounts or tiers.
The trial applies the ceiling of $1.20 per million input tokens, $4.00 per million output tokens and $0 per request in flat fees using the enforced OpenRouter routing parameters. [OpenRouter routing documentation](https://openrouter.ai/docs/guides/routing/provider-selection)

An endpoint appearing in the capture does not establish account access, a particular effort mapping, or correct structured output after tool calls.
Refresh and archive metadata and verify the actual model, requested effort, tool continuation, structured output and required price constraints through eligible account routes before primary execution.
Both user-reported HTTP 404 exclusions remain in force for model requests across the whole experiment.
Keep uncertainty about resolved endpoint identity explicit when provider metadata is unavailable.

## Adjudication and accounting

Pass the combined specialist and final artifacts to `buildBlindPacket` and share its claim rows with independent adjudicators.
The packet removes profile, model and reviewer provenance and collapses identical claims for a case.
Assess each unique claim against the frozen case evidence.
Use the same `issueId` for distinct descriptions of one confirmed bug and an optional common `groupId` for duplicate non-bug claims.
Add validated novel bugs to a new shared inventory version before rescoring.
Keep model output, private provenance, and defect cards outside reviewer access.

Pass adjudication as a JSON object with `inventoryVersion` and a `judgments` array.
Each judgment contains its packet `id`, `verdict` (`bug`, `suggestion`, `unsupported` or `unresolved`), `rationale`, and frozen `source` location.
The `bug` verdict requires an `issueId` from the same case in the specified inventory.
Use `additionalIssueIds` for distinct verified bugs described in a single claim with one disposition.
An unresolved claim may reference a tentative `issueId`.
Set `inventoryMatch` to `false` only when the disputed behavior is independent of every known issue on that PR.
An optional `routing` array contains independent case judgments with `caseId`, `legitimate`, `requiredReviewers`, `allowedReviewers`, `rationale`, and `source`.
Adjudication without direct evidence stays unresolved.

The report consumes the append-only invocation ledger with bounded per-HTTP-attempt diagnostics.
To reconcile missing charges without another model request, save a private `reconciled-costs.json` object mapping generation IDs to verified USD totals in the experiment directory and rerun `report`.
Use the [generation metadata endpoint](https://openrouter.ai/docs/api/api-reference/generations/get-generation) and omit unresolved IDs.
A price estimate requires an unambiguous, sourced rate matched to the requested model and reported provider, with explicitly labeled historical estimate or current repricing.
Supply supported rates in dollars per million tokens for `prompt`, `completion`, and any `cacheRead` or `cacheWrite` components, and dollars per call for `request`.
Cache counts are interpreted as components already included in input, and reasoning tokens as part of output.
An estimate with unreported cache counts explicitly assumes no charge through the missing component.
Unknown charges remain visible alongside observed spending.
