# Review model comparison, 17 December 2026

Keep the [#2818](https://github.com/Devolutions/IronRDP/pull/2818) assignments at high effort.
No replacement demonstrated a quality-preserving saving on this cohort.
R0 delivered the most confirmed bugs, including five of seven high-severity bugs, with complete reviews on all 16 cases.
The one-bug gap to three challengers is too small to establish general superiority.
All five missed two high-severity defects and no configuration exercised intent review.

The measured requests used `max_price` and `require_parameters`, without a list of eligible endpoint tags.
Provider names alone cannot confirm which pricing variant served each request.
New runs use the configured route lists, require strict parameter support and require fresh account preflight.
The GLM 5.4 rate is a reference for selecting models.

## Results

| Roster | Reviews | Corrected reference hits / 16 | Known bugs / 29 | Recall | Precision | High misses | Unsupported | Suggestions | USD observed | Unknown charges |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| R0 | 16 | 9 | 17 | 58.6% | 85.0% | 2 | 3 | 89 | 10.7351 | 11 |
| R1 | 16 | 7 | 16 | 55.2% | 72.7% | 4 | 6 | 78 | 7.0679 | 2 |
| R2 | 15 | 9 | 16 | 55.2% | 76.2% | 3 | 5 | 83 | 8.2513 | 10 |
| R3 | 16 | 7 | 16 | 55.2% | 88.9% | 2 | 2 | 77 | 19.1233 | 1 |
| R4 | 16 | 8 | 14 | 48.3% | 70.0% | 4 | 6 | 86 | 8.3498 | 0 |

Precision divides confirmed final bugs by confirmed bugs plus unsupported findings.
Suggestions, duplicate reports and unresolved claims stay separate.
Recall includes failures, with a second diagnostic view limited to delivered reviews in the [full comparison](comparison.md).
The failed R2 evaluation contributed four misses, giving 64% recall on its 15 completed reviews.
The five rosters share a single issue inventory.
Any increase in recall from finding a novel bug is subject to discovery bias because the evaluated configurations contributed to that inventory.

On observed cost and recall alone R1 and R0 form the provisional Pareto frontier.
Missing charges prevent a definitive financial ranking.
The less expensive alternatives by observed subtotal each lost at least one high-severity issue relative to R0.
The paired counts below compare final bugs per PR with R0.
A tie in counts can hide a different set of bugs.

| Roster | More / tied / fewer | Observed USD per PR | Per completed review | Per confirmed bug | Retry and repair USD | Mean evaluation seconds |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| R0 | baseline | 0.6709 | 0.6709 | 0.6315 | 2.1246 | 428 |
| R1 | 4 / 7 / 5 | 0.4417 | 0.4417 | 0.4417 | 0.2450 | 617 |
| R2 | 2 / 11 / 3 | 0.5157 | 0.5501 | 0.5157 | 0.2374 | 706 |
| R3 | 3 / 9 / 4 | 1.1952 | 1.1952 | 1.1952 | 2.6050 | 497 |
| R4 | 1 / 12 / 3 | 0.5219 | 0.5219 | 0.5964 | 1.3823 | 334 |

All ratios include failed work and use the reported subtotal.
Retry and repair spending is already included in the totals.
Time per evaluation includes parallel specialists and excludes time waiting for another configuration to finish.

## Reasons to keep R0

- All configurations missed the empty checkout token on #1494 and the smart-card gateway constructor on #1987.
  The pinned SSPI 0.23.1 source no longer defines the previous constructor.
  No configuration identified that caller.
- R1 missed the framing overhead on #2123 and rejected a valid warning on #1685.
  Its final review relied on an encoding check to catch invalid quantization fields.
  Public fields allow invalid inputs before that check.
  This was the only high-severity candidate lost during completed verification.
  Credit for identifying the late validation boundary does not imply recognition of every failure mode.
- R2 exhausted a required skeptical review limit on #1543 after 119 tool calls.
  The action returned a terminal limit failure, so the runner stopped that evaluation before final review.
  The failed evaluation cost $0.4753, including $0.1397 for that invocation, and missed the high-severity publication issue.
- R3 matched R0 on high-severity findings and produced one fewer unsupported finding.
  It cost substantially more and missed the independently expected skeptical review on #1540 by assigning low risk.
  The workflow enforced the same routing rules across all five configurations.
- R4 finished fastest by mean evaluation time and found the inverted NSCodec image on #2757.
  It missed both framing overhead and excessive work with small budgets on #2123.
  Its unsupported count was twice R0's.

Every classifier returned usable output.
There were no false legitimacy stops or spurious specialist selections.
The single missed selection above is relative to independent routing judgments, which may differ from the mandatory subset for the risk the classifier actually returned.
The intent drift reviewer ran once per configuration.
Intent review never ran and remains unassessed.
Per-role assignments have whole-roster evidence only, since upstream inputs and selected specialists varied.
The data cannot isolate a particular verifier, provider or reasoning setting.

## Evidence and scoring

The [sampling record](../../corpus-v1/selection.json) fixes one stratified sample from 437 leads across 1,071 merged PRs.
The [case manifest](../../corpus-v1/cases.json) records each pre-fix snapshot and its source hashes.
Five XS, four S, three M, two L, one XL and one XXL change form a deliberately defect-enriched cohort.
The mix cannot estimate the natural defect rate, population precision on clean changes or performance on large PRs.
Titles and descriptions are neutral reconstructions.
Replay omits discussion, overlap candidates and live publication gates, and uses source-inspection assessments for facade compatibility.
Historical test programs were not run.

Independent adjudication inspected 1,387 distinct candidate and final claims without model or configuration identifiers.
It classified 190 as bug reports, 1,095 as suggestions, 96 as unsupported and six as unresolved.
The six disputed reports concern which surface SaveBitmap reads after an offscreen switch on #2757.
They affect one final review each for R1 and R2 and are independent of both known defects on that PR.
They receive no definitive credit or penalty.
A report of a correct underlying defect can earn credit despite an incomplete account of its consequences.
Three compound findings on #2175 each cover two distinct smart-card failure encodings and consume one disposition apiece.

[Inventory v2](inventory-v2.json) amends the [initial cards](../../corpus-v1/evaluator/defects.json) for every roster.
Withdraw `pr-1494-1` because the output interpolation and its inputs predate the diff.
The same snapshot adds an empty checkout token at line 172, overriding a required [checkout v6.1.0 input](https://github.com/actions/checkout/blob/v6.1.0/src/input-helper.ts#L145).
The [subsequent change](https://github.com/Devolutions/IronRDP/commit/f50d31b6ffb1ba05d6b4b8102f70be11ae121450) replaces the checkout with a direct fetch.
This leaves 16 corrected reference defects plus 13 newly verified issues.
No PR or input was substituted.
For #2757 the [FreeRDP reference](https://github.com/FreeRDP/FreeRDP/blob/16a7c2ec2fd0d074689d03d76b3b01ea1442bb51/libfreerdp/gdi/graphics.c) requests vertical flipping for NSCodec in the bitmap cache.

- [Per-PR outcomes, routing, skips, costs, retries and dispositions](cases.csv)
- [Per-issue discovery and delivery](defects.csv)
- [Role coverage, contributions, timing and charges](roles.csv)
- [Requested and observed model, effort and provider combinations](routes.csv)
- [Per-size, per-PR and paired diagnostics](comparison.md)

The CSV token columns use an asterisk for incomplete observations.
Blank numeric cells indicate unavailable or inapplicable values.
The cases file lists selected specialists and failures, so the other specialists were skipped.
Candidate rejection counts include duplicate reports, even when another report preserved the issue.
All 79 delivered reviews accounted for every candidate disposition.
No punctuation-only summary, title or rationale appeared in validated outputs.

## Runtime and accounting

The [profiles](../../profiles/README.md) and [five assignments](../../profiles/rosters-v2.json) give the evidence and exact settings.
The account could not run the previous GLM 5.4 and DeepSeek Pro assignments.
Neither received any requests.
Two earlier capped probes returned 404 for dated DeepSeek V4.1 Flash 1214 and Muse Ember 1.1.
The admitted configurations use undated DeepSeek V4.1 Flash and GLM 5.3 respectively.
Both GLMs passed strict routing when the unsupported parallel tool preference was omitted uniformly.
Eight admitted model and effort combinations passed 40 requests with tools, continuation, structured output and repair.
All recorded requests carried the configured price cap.
No primary model or requested effort differed from its assignment.
BaseTen and Together served the identifiable requests.
The account controls provider eligibility.
Accepting a requested effort does not establish the provider's internal reasoning budget.

The primary run took 6,637.407 seconds from the first recorded invocation to the last completion.
The archived comparison retains that measurement.
Regenerating the report marks full-run timing unavailable because the original ledger lacks the execution identifiers needed to rule out resumed work.
It made 555 stage invocations and 10,299 HTTP attempts, including 25 request retries and 269 output repairs.
No stage required an outer recovery invocation.
Observed primary charges were $53.5273974 for 10,275 attempts.
The 59 preflight attempts, including the earlier diagnostics, added $0.0122487604 in observed charges.
The observed OpenRouter subtotal was **$53.5396461608**.
Adjudication used no OpenRouter requests.
The [generation endpoint](https://openrouter.ai/docs/api/api-reference/generations/get-generation) confirmed one missing charge at $0 and returned 404 for two IDs.
Twenty-four primary and four preflight charges remain unavailable.
No estimates replace those missing amounts.
Observed primary usage included 458,623,726 input tokens, of which 416,301,888 were cached, and 10,782,764 output tokens, of which 9,142,541 were reasoning tokens.
These are incomplete counts with no double counting of components.

Use the [local commands](../../../../PR_AUTOMATION.md#comparing-review-models-locally) with Node 24.24.0.
The executed source revision was `92b627d3a3bce9138bdd2d8bb5bd549ca517e7d2` with the separately prepared corpus v1.
The action sources and dependency lock matched that revision after execution.
The released runner also hashes them individually for future resume checks.
Scoring joins each specialist ID to its final source reference, with compound defects scored from the saved outputs.
Scoring changes required no additional model work.

| Frozen input | Value |
| --- | --- |
| Corpus digest | `86d6fe7c53df34d4204384e87e934cb280058a512eadb4e5627e9707aff3ecf6` |
| Protocol corpus | `15b1926cd8804c48aa9453640cdc30b38f7c4791` |
| Schedule seed | `4e06590d2c2e621cdfbd17fc46cc10e5bce2b75f66d48ca1ee96ce7f590c81d7` |
| Private manifest digest | `cc1cf0a9cf511dac10228def836d5f00679041ba096c9f9ecf6a767630fd3206` |
