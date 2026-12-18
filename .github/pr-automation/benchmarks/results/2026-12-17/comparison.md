# IronRDP review benchmark

Reference commit `7f949785872d8e4f378773bfac12b986242f06d0`. Profiles version 2. Corpus version 1. Issue inventory version 2.

Measured full-run wall time 6637.41 s. Experiment spend unavailable (partial or mixed estimate).

## Roster comparison

| Roster | Cohort cost | Observed cost subtotal | Cost evidence | Known-defect recall | Precision | Severe misses | Review completion | Cost–recall Pareto frontier |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| R0 | — | $10.735108 | partial or mixed estimate | 58.6% | 85.0% | 2 | 100.0% | — |
| R1 | — | $7.067937 | partial or mixed estimate | 55.2% | 72.7% | 4 | 100.0% | — |
| R2 | — | $8.251251 | partial or mixed estimate | 55.2% | 76.2% | 3 | 93.8% | — |
| R3 | — | $19.123296 | partial or mixed estimate | 55.2% | 88.9% | 2 | 100.0% | — |
| R4 | $8.349805 | $8.349805 | billed | 48.3% | 70.0% | 4 | 100.0% | — |

- The fixed size quotas describe a defect-enriched cohort with a single XL and XXL case.
- R0 is the #2818 roster in this harness. Any measured difference is specific to the frozen cases and settings.
- An operational failure misses known defects. The completed-review view includes validated reviews with reduced optional coverage.
- Unresolved findings are excluded from definitive precision and reported separately. Recall measures the current known-defect inventory.
- Role assignments and routing can change together. Per-role results do not isolate causal model or effort effects.

## Accounting by phase

| Phase | Total | Billed component | Estimated component | Unknown charges | Recorded HTTP attempts | Invocations with missing HTTP diagnostics | Cost evidence |
| --- | --- | --- | --- | --- | --- | --- | --- |
| preflight | — | $0.012249 | — | 4 | 59 | 0 | partial or mixed estimate |
| primary | — | $53.527397 | — | 24 | 10299 | 0 | partial or mixed estimate |

Cumulative stage time 82927.69 s. Cumulative HTTP time 80097.28 s. Scheduled outer wait 0.00 s. Observed outer wait 0.00 s (partial).

Recorded HTTP attempts with missing request settings 0. Primary model or effort mismatches 0. Price cap mismatches 0. Requests to models excluded from scoring 2, including 2 earlier preflight attempts.

Distinct finding claims 1387. Judged 1387. Unresolved 6.

## Prices and eligibility

Price ceilings are $1.2 per million prompt tokens, $4 per million completion tokens, and $0 per request in flat fees.

- `z-ai/glm-5.4` HTTP 404. user-reported under current OpenRouter account policy.
- `deepseek/deepseek-v4-pro-0813` HTTP 404. user-reported under current OpenRouter account policy.
- `deepseek/deepseek-v4.1-flash-1214` HTTP 404. December 17 capped preflight failed and the account catalog omitted this ID.
- `meta/muse-ember-1.1` HTTP 404. December 17 capped preflight failed and the account catalog omitted this ID.

| Requested model | Example ordinary endpoint | Input USD/M | Output USD/M | Flat USD | Publicly qualifying routes |
| --- | --- | --- | --- | --- | --- |
| z-ai/glm-5.3-flash | z-ai/fp8 | 0.15 | 0.5 | 0 | 35 |
| z-ai/glm-5.3 | baseten/fp4 | 1.078 | 3.388 | 0 | 19 |
| deepseek/deepseek-v4.1-flash | fireworks | 0.3 | 1.2 | 0 | 18 |

Catalog evidence describes public routes. Account and runtime eligibility require preflight.

## R0 reference-2818

Measures the exact production model assignments at #2818 with explicit high effort on all ten roles.

Complete 16, partial 0, failed 0, blocked 0, pending 0. Completed-review recall 58.6%. 0 known defects have pending adjudication matches.

Final findings include 17 confirmed bugs, 89 useful suggestions, 3 unsupported claims and 0 unresolved claims. Specialists surfaced 18 confirmed bugs and 9 unsupported candidates.

The verifier rejected 31 valid candidates and retained 5 unsupported candidates. It retained 5 severe issues raised by specialists and lost 0.

Classifier output was usable in 16 evaluations. 16 had independent routing judgments with 0 false legitimacy blocks, 0 missed required selections and 0 spurious selections.

Provider invocations 112, first-invocation successes 112, recovered 0, terminal 0, exhausted 0, interrupted 0.

| Cost per logical evaluation | Cost per completed review including failures | Cost per confirmed final defect | Outer-recovery cost | Retries and repair incl. outer recovery |
| --- | --- | --- | --- | --- |
| — | — | — | — | $2.124599 |

| Case | Size | Outcome | Known defects | Final bugs | Unsupported | Unresolved | Cost | Unknown charges | Measured wall time |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1494 | size/XS | complete | 1 | 0 | 0 | 0 | $0.057411 | 0 | 187.12 s |
| 2123 | size/XS | complete | 2 | 2 | 0 | 0 | $0.588975 | 0 | 287.82 s |
| 1540 | size/XS | complete | 1 | 1 | 0 | 0 | $0.253533 | 0 | 179.04 s |
| 2011 | size/XS | complete | 1 | 0 | 0 | 0 | — | 3 | 622.38 s |
| 2278 | size/XS | complete | 1 | 0 | 0 | 0 | $0.497324 | 0 | 267.07 s |
| 1447 | size/S | complete | 3 | 1 | 0 | 0 | — | 3 | 585.14 s |
| 1461 | size/S | complete | 2 | 1 | 1 | 0 | — | 4 | 987.35 s |
| 1685 | size/S | complete | 1 | 1 | 0 | 0 | $0.492254 | 0 | 259.80 s |
| 1489 | size/S | complete | 1 | 1 | 2 | 0 | $0.743919 | 0 | 344.51 s |
| 1773 | size/M | complete | 1 | 1 | 0 | 0 | $0.345101 | 0 | 288.18 s |
| 1987 | size/M | complete | 1 | 0 | 0 | 0 | $0.639122 | 0 | 403.26 s |
| 1699 | size/M | complete | 1 | 1 | 0 | 0 | $0.681721 | 0 | 281.03 s |
| 2175 | size/L | complete | 3 | 3 | 0 | 0 | $1.545486 | 0 | 385.34 s |
| 1631 | size/L | complete | 4 | 3 | 0 | 0 | $1.232346 | 0 | 593.06 s |
| 1543 | size/XL | complete | 4 | 1 | 0 | 0 | $0.675976 | 0 | 456.98 s |
| 2757 | size/XXL | complete | 2 | 1 | 0 | 0 | — | 1 | 712.06 s |

| Size | Cases | Completed reviews | Known-defect recall | Precision | Cost | Unknown charges |
| --- | --- | --- | --- | --- | --- | --- |
| size/XS | 5 | 5 | 50.0% | 100.0% | — | 3 |
| size/S | 4 | 4 | 57.1% | 57.1% | — | 7 |
| size/M | 3 | 3 | 66.7% | 100.0% | $1.665944 | 0 |
| size/L | 2 | 2 | 85.7% | 100.0% | $2.777832 | 0 |
| size/XL | 1 | 1 | 25.0% | 100.0% | $0.675976 | 0 |
| size/XXL | 1 | 1 | 50.0% | 100.0% | — | 1 |

| Role | Requested model | Effort | Invocations | Valid cases | Assessment | Cost | Cumulative stage time |
| --- | --- | --- | --- | --- | --- | --- | --- |
| classifier | z-ai/glm-5.3-flash | high | 16 | 16 | exercised | $0.071381 | 404.48 s |
| protocol | z-ai/glm-5.3 | high | 14 | 14 | exercised | — | 2666.15 s |
| skeptical | deepseek/deepseek-v4.1-flash | high | 15 | 15 | exercised | — | 3845.14 s |
| intent-drift | z-ai/glm-5.3 | high | 1 | 1 | exercised | $0.399410 | 209.54 s |
| intent-review | z-ai/glm-5.3 | high | 0 | 0 | unassessed | — | — |
| test | z-ai/glm-5.3 | high | 14 | 14 | exercised | — | 2713.92 s |
| dependency | z-ai/glm-5.3 | high | 6 | 6 | exercised | — | 702.44 s |
| code-compressor | z-ai/glm-5.3-flash | high | 16 | 16 | exercised | — | 1405.01 s |
| rust-style | z-ai/glm-5.3-flash | high | 14 | 14 | exercised | $0.226298 | 1324.00 s |
| general-reviewer | z-ai/glm-5.3 | high | 16 | 16 | exercised | — | 2319.96 s |

## R1 effort-allocation

Tests lower effort for classification and style, max effort for protocol and verification, and the stated mixed upstream roster.

Complete 16, partial 0, failed 0, blocked 0, pending 0. Completed-review recall 55.2%. 0 known defects have pending adjudication matches.

Final findings include 16 confirmed bugs, 78 useful suggestions, 6 unsupported claims and 1 unresolved claims. Specialists surfaced 17 confirmed bugs and 17 unsupported candidates.

The verifier rejected 26 valid candidates and retained 9 unsupported candidates. It retained 3 severe issues raised by specialists and lost 1.

Classifier output was usable in 16 evaluations. 16 had independent routing judgments with 0 false legitimacy blocks, 0 missed required selections and 0 spurious selections.

Provider invocations 112, first-invocation successes 112, recovered 0, terminal 0, exhausted 0, interrupted 0.

| Cost per logical evaluation | Cost per completed review including failures | Cost per confirmed final defect | Outer-recovery cost | Retries and repair incl. outer recovery |
| --- | --- | --- | --- | --- |
| — | — | — | — | $0.245029 |

| Case | Size | Outcome | Known defects | Final bugs | Unsupported | Unresolved | Cost | Unknown charges | Measured wall time |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1494 | size/XS | complete | 1 | 0 | 0 | 0 | $0.026042 | 0 | 126.20 s |
| 2123 | size/XS | complete | 2 | 1 | 0 | 0 | $0.425854 | 0 | 672.95 s |
| 1540 | size/XS | complete | 1 | 1 | 0 | 0 | — | 2 | 667.70 s |
| 2011 | size/XS | complete | 1 | 1 | 0 | 0 | $0.371785 | 0 | 574.83 s |
| 2278 | size/XS | complete | 1 | 1 | 0 | 0 | $0.436860 | 0 | 591.60 s |
| 1447 | size/S | complete | 3 | 1 | 0 | 0 | $0.328996 | 0 | 555.33 s |
| 1461 | size/S | complete | 2 | 2 | 0 | 0 | $0.525354 | 0 | 574.64 s |
| 1685 | size/S | complete | 1 | 0 | 0 | 0 | $0.438450 | 0 | 570.75 s |
| 1489 | size/S | complete | 1 | 1 | 1 | 0 | $0.434269 | 0 | 609.67 s |
| 1773 | size/M | complete | 1 | 1 | 0 | 0 | $0.345988 | 0 | 469.32 s |
| 1987 | size/M | complete | 1 | 0 | 1 | 0 | $0.478412 | 0 | 786.11 s |
| 1699 | size/M | complete | 1 | 0 | 0 | 0 | $0.497670 | 0 | 782.65 s |
| 2175 | size/L | complete | 3 | 3 | 1 | 0 | $0.858376 | 0 | 727.08 s |
| 1631 | size/L | complete | 4 | 1 | 1 | 0 | $0.541971 | 0 | 615.20 s |
| 1543 | size/XL | complete | 4 | 3 | 1 | 0 | $0.541286 | 0 | 650.05 s |
| 2757 | size/XXL | complete | 2 | 0 | 1 | 1 | $0.725011 | 0 | 895.78 s |

| Size | Cases | Completed reviews | Known-defect recall | Precision | Cost | Unknown charges |
| --- | --- | --- | --- | --- | --- | --- |
| size/XS | 5 | 5 | 66.7% | 100.0% | — | 2 |
| size/S | 4 | 4 | 57.1% | 80.0% | $1.727069 | 0 |
| size/M | 3 | 3 | 33.3% | 50.0% | $1.322071 | 0 |
| size/L | 2 | 2 | 57.1% | 66.7% | $1.400347 | 0 |
| size/XL | 1 | 1 | 75.0% | 75.0% | $0.541286 | 0 |
| size/XXL | 1 | 1 | 0.0% | 0.0% | $0.725011 | 0 |

| Role | Requested model | Effort | Invocations | Valid cases | Assessment | Cost | Cumulative stage time |
| --- | --- | --- | --- | --- | --- | --- | --- |
| classifier | z-ai/glm-5.3-flash | low | 16 | 16 | exercised | $0.040391 | 179.63 s |
| protocol | deepseek/deepseek-v4.1-flash | max | 14 | 14 | exercised | $2.626650 | 5243.43 s |
| skeptical | deepseek/deepseek-v4.1-flash | high | 15 | 15 | exercised | — | 3582.23 s |
| intent-drift | deepseek/deepseek-v4.1-flash | high | 1 | 1 | exercised | $0.091607 | 208.95 s |
| intent-review | deepseek/deepseek-v4.1-flash | high | 0 | 0 | unassessed | — | — |
| test | deepseek/deepseek-v4.1-flash | high | 14 | 14 | exercised | $0.814488 | 1950.32 s |
| dependency | deepseek/deepseek-v4.1-flash | high | 6 | 6 | exercised | — | 1053.82 s |
| code-compressor | z-ai/glm-5.3-flash | high | 16 | 16 | exercised | $0.242170 | 879.90 s |
| rust-style | z-ai/glm-5.3-flash | low | 14 | 14 | exercised | $0.098913 | 396.10 s |
| general-reviewer | deepseek/deepseek-v4.1-flash | max | 16 | 16 | exercised | $1.691816 | 3734.91 s |

## R2 broad-deepseek

Tests one DeepSeek V4.1 Flash roster across all roles, at max effort for protocol, skeptical discovery and verification.

Complete 15, partial 0, failed 1, blocked 0, pending 0. Completed-review recall 64.0%. 0 known defects have pending adjudication matches.

Final findings include 16 confirmed bugs, 83 useful suggestions, 5 unsupported claims and 1 unresolved claims. Specialists surfaced 18 confirmed bugs and 15 unsupported candidates.

The verifier rejected 33 valid candidates and retained 11 unsupported candidates. It retained 4 severe issues raised by specialists and lost 0.

Classifier output was usable in 16 evaluations. 16 had independent routing judgments with 0 false legitimacy blocks, 0 missed required selections and 0 spurious selections.

Provider invocations 110, first-invocation successes 109, recovered 0, terminal 1, exhausted 0, interrupted 0.

| Cost per logical evaluation | Cost per completed review including failures | Cost per confirmed final defect | Outer-recovery cost | Retries and repair incl. outer recovery |
| --- | --- | --- | --- | --- |
| — | — | — | — | $0.237449 |

| Case | Size | Outcome | Known defects | Final bugs | Unsupported | Unresolved | Cost | Unknown charges | Measured wall time |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1494 | size/XS | complete | 1 | 0 | 0 | 0 | — | 1 | 668.40 s |
| 2123 | size/XS | complete | 2 | 2 | 0 | 0 | — | 3 | 1160.41 s |
| 1540 | size/XS | complete | 1 | 1 | 0 | 0 | $0.189380 | 0 | 435.62 s |
| 2011 | size/XS | complete | 1 | 1 | 0 | 0 | $0.485469 | 0 | 607.34 s |
| 2278 | size/XS | complete | 1 | 0 | 0 | 0 | — | 3 | 862.79 s |
| 1447 | size/S | complete | 3 | 2 | 0 | 0 | $0.395780 | 0 | 664.43 s |
| 1461 | size/S | complete | 2 | 1 | 0 | 0 | $0.698875 | 0 | 566.26 s |
| 1685 | size/S | complete | 1 | 1 | 0 | 0 | — | 3 | 1249.05 s |
| 1489 | size/S | complete | 1 | 1 | 0 | 0 | $0.476086 | 0 | 695.50 s |
| 1773 | size/M | complete | 1 | 1 | 0 | 0 | $0.486422 | 0 | 610.25 s |
| 1987 | size/M | complete | 1 | 0 | 1 | 0 | $0.610432 | 0 | 851.23 s |
| 1699 | size/M | complete | 1 | 0 | 1 | 0 | $0.556924 | 0 | 684.57 s |
| 2175 | size/L | complete | 3 | 2 | 0 | 0 | $0.735761 | 0 | 558.22 s |
| 1631 | size/L | complete | 4 | 3 | 2 | 0 | $0.656810 | 0 | 620.30 s |
| 1543 | size/XL | failed | 4 | 0 | 0 | 0 | $0.475291 | 0 | 306.89 s |
| 2757 | size/XXL | complete | 2 | 1 | 1 | 1 | $0.872055 | 0 | 754.45 s |

| Size | Cases | Completed reviews | Known-defect recall | Precision | Cost | Unknown charges |
| --- | --- | --- | --- | --- | --- | --- |
| size/XS | 5 | 5 | 66.7% | 100.0% | — | 7 |
| size/S | 4 | 4 | 71.4% | 100.0% | — | 3 |
| size/M | 3 | 3 | 33.3% | 33.3% | $1.653778 | 0 |
| size/L | 2 | 2 | 71.4% | 71.4% | $1.392571 | 0 |
| size/XL | 1 | 0 | 0.0% | — | $0.475291 | 0 |
| size/XXL | 1 | 1 | 50.0% | 50.0% | $0.872055 | 0 |

| Role | Requested model | Effort | Invocations | Valid cases | Assessment | Cost | Cumulative stage time |
| --- | --- | --- | --- | --- | --- | --- | --- |
| classifier | deepseek/deepseek-v4.1-flash | low | 16 | 16 | exercised | $0.133424 | 488.79 s |
| protocol | deepseek/deepseek-v4.1-flash | max | 13 | 13 | exercised | — | 5594.27 s |
| skeptical | deepseek/deepseek-v4.1-flash | max | 15 | 14 | exercised | — | 6201.80 s |
| intent-drift | deepseek/deepseek-v4.1-flash | high | 1 | 1 | exercised | $0.073632 | 120.79 s |
| intent-review | deepseek/deepseek-v4.1-flash | high | 0 | 0 | unassessed | — | — |
| test | deepseek/deepseek-v4.1-flash | high | 14 | 14 | exercised | — | 2909.51 s |
| dependency | deepseek/deepseek-v4.1-flash | high | 6 | 6 | exercised | $0.272909 | 724.01 s |
| code-compressor | deepseek/deepseek-v4.1-flash | high | 16 | 16 | exercised | — | 2745.78 s |
| rust-style | deepseek/deepseek-v4.1-flash | low | 14 | 14 | exercised | $0.453796 | 1696.17 s |
| general-reviewer | deepseek/deepseek-v4.1-flash | max | 15 | 15 | exercised | $1.686872 | 3738.39 s |

## R3 glm-upstream

Compare GLM 5.3 with DeepSeek V4.1 Flash upstream at matched requested efforts and the same DeepSeek verifier.

Complete 16, partial 0, failed 0, blocked 0, pending 0. Completed-review recall 55.2%. 0 known defects have pending adjudication matches.

Final findings include 16 confirmed bugs, 77 useful suggestions, 2 unsupported claims and 0 unresolved claims. Specialists surfaced 16 confirmed bugs and 13 unsupported candidates.

The verifier rejected 39 valid candidates and retained 8 unsupported candidates. It retained 5 severe issues raised by specialists and lost 0.

Classifier output was usable in 16 evaluations. 16 had independent routing judgments with 0 false legitimacy blocks, 1 missed required selections and 0 spurious selections.

Provider invocations 110, first-invocation successes 110, recovered 0, terminal 0, exhausted 0, interrupted 0.

| Cost per logical evaluation | Cost per completed review including failures | Cost per confirmed final defect | Outer-recovery cost | Retries and repair incl. outer recovery |
| --- | --- | --- | --- | --- |
| — | — | — | — | $2.604959 |

| Case | Size | Outcome | Known defects | Final bugs | Unsupported | Unresolved | Cost | Unknown charges | Measured wall time |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1494 | size/XS | complete | 1 | 0 | 0 | 0 | $0.101976 | 0 | 260.76 s |
| 2123 | size/XS | complete | 2 | 2 | 0 | 0 | $1.137721 | 0 | 576.75 s |
| 1540 | size/XS | complete | 1 | 1 | 0 | 0 | $0.085610 | 0 | 162.31 s |
| 2011 | size/XS | complete | 1 | 0 | 0 | 0 | $0.782847 | 0 | 491.07 s |
| 2278 | size/XS | complete | 1 | 0 | 0 | 0 | $1.044598 | 0 | 540.31 s |
| 1447 | size/S | complete | 3 | 2 | 0 | 0 | $0.921187 | 0 | 566.75 s |
| 1461 | size/S | complete | 2 | 1 | 0 | 0 | $1.282347 | 0 | 460.00 s |
| 1685 | size/S | complete | 1 | 1 | 0 | 0 | $1.148550 | 0 | 440.16 s |
| 1489 | size/S | complete | 1 | 0 | 0 | 0 | $1.042626 | 0 | 544.71 s |
| 1773 | size/M | complete | 1 | 1 | 0 | 0 | $1.200807 | 0 | 552.85 s |
| 1987 | size/M | complete | 1 | 0 | 1 | 0 | $1.159488 | 0 | 439.75 s |
| 1699 | size/M | complete | 1 | 0 | 0 | 0 | $1.207885 | 0 | 364.92 s |
| 2175 | size/L | complete | 3 | 1 | 0 | 0 | $2.037621 | 0 | 724.81 s |
| 1631 | size/L | complete | 4 | 4 | 0 | 0 | $2.107323 | 0 | 612.91 s |
| 1543 | size/XL | complete | 4 | 3 | 0 | 0 | $1.144385 | 0 | 440.21 s |
| 2757 | size/XXL | complete | 2 | 0 | 1 | 0 | — | 1 | 777.71 s |

| Size | Cases | Completed reviews | Known-defect recall | Precision | Cost | Unknown charges |
| --- | --- | --- | --- | --- | --- | --- |
| size/XS | 5 | 5 | 50.0% | 100.0% | $3.152752 | 0 |
| size/S | 4 | 4 | 57.1% | 100.0% | $4.394709 | 0 |
| size/M | 3 | 3 | 33.3% | 50.0% | $3.568180 | 0 |
| size/L | 2 | 2 | 71.4% | 100.0% | $4.144945 | 0 |
| size/XL | 1 | 1 | 75.0% | 100.0% | $1.144385 | 0 |
| size/XXL | 1 | 1 | 0.0% | 0.0% | — | 1 |

| Role | Requested model | Effort | Invocations | Valid cases | Assessment | Cost | Cumulative stage time |
| --- | --- | --- | --- | --- | --- | --- | --- |
| classifier | z-ai/glm-5.3 | low | 16 | 16 | exercised | $0.210666 | 170.02 s |
| protocol | z-ai/glm-5.3 | max | 13 | 13 | exercised | — | 3802.77 s |
| skeptical | z-ai/glm-5.3 | max | 14 | 14 | exercised | $6.377102 | 4259.41 s |
| intent-drift | z-ai/glm-5.3 | high | 1 | 1 | exercised | $0.298130 | 253.64 s |
| intent-review | z-ai/glm-5.3 | high | 0 | 0 | unassessed | — | — |
| test | z-ai/glm-5.3 | high | 14 | 14 | exercised | $2.205047 | 1513.88 s |
| dependency | z-ai/glm-5.3 | high | 6 | 6 | exercised | $0.387404 | 347.43 s |
| code-compressor | z-ai/glm-5.3 | high | 16 | 16 | exercised | $1.558616 | 1088.63 s |
| rust-style | z-ai/glm-5.3 | low | 14 | 14 | exercised | $0.562649 | 416.63 s |
| general-reviewer | deepseek/deepseek-v4.1-flash | max | 16 | 16 | exercised | $1.475102 | 3248.99 s |

## R4 mixed-families

Test GLM discovery with DeepSeek protocol, test, dependency and verification at high effort.

Complete 16, partial 0, failed 0, blocked 0, pending 0. Completed-review recall 48.3%. 0 known defects have pending adjudication matches.

Final findings include 14 confirmed bugs, 86 useful suggestions, 6 unsupported claims and 0 unresolved claims. Specialists surfaced 14 confirmed bugs and 13 unsupported candidates.

The verifier rejected 25 valid candidates and retained 8 unsupported candidates. It retained 3 severe issues raised by specialists and lost 0.

Classifier output was usable in 16 evaluations. 16 had independent routing judgments with 0 false legitimacy blocks, 0 missed required selections and 0 spurious selections.

Provider invocations 111, first-invocation successes 111, recovered 0, terminal 0, exhausted 0, interrupted 0.

| Cost per logical evaluation | Cost per completed review including failures | Cost per confirmed final defect | Outer-recovery cost | Retries and repair incl. outer recovery |
| --- | --- | --- | --- | --- |
| $0.521863 | $0.521863 | $0.596415 | — | $1.382343 |

| Case | Size | Outcome | Known defects | Final bugs | Unsupported | Unresolved | Cost | Unknown charges | Measured wall time |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1494 | size/XS | complete | 1 | 0 | 0 | 0 | $0.056485 | 0 | 171.02 s |
| 2123 | size/XS | complete | 2 | 0 | 0 | 0 | $0.395853 | 0 | 343.91 s |
| 1540 | size/XS | complete | 1 | 1 | 0 | 0 | $0.097447 | 0 | 347.79 s |
| 2011 | size/XS | complete | 1 | 1 | 0 | 0 | $0.225608 | 0 | 227.91 s |
| 2278 | size/XS | complete | 1 | 0 | 0 | 0 | $0.494185 | 0 | 362.90 s |
| 1447 | size/S | complete | 3 | 1 | 0 | 0 | $0.281887 | 0 | 200.66 s |
| 1461 | size/S | complete | 2 | 1 | 1 | 0 | $0.702163 | 0 | 385.91 s |
| 1685 | size/S | complete | 1 | 1 | 0 | 0 | $0.633645 | 0 | 395.23 s |
| 1489 | size/S | complete | 1 | 0 | 0 | 0 | $0.262409 | 0 | 324.13 s |
| 1773 | size/M | complete | 1 | 1 | 0 | 0 | $0.518492 | 0 | 402.67 s |
| 1987 | size/M | complete | 1 | 0 | 0 | 0 | $0.326844 | 0 | 179.72 s |
| 1699 | size/M | complete | 1 | 0 | 1 | 0 | $0.727668 | 0 | 484.52 s |
| 2175 | size/L | complete | 3 | 3 | 0 | 0 | $1.017176 | 0 | 350.20 s |
| 1631 | size/L | complete | 4 | 3 | 2 | 0 | $0.730942 | 0 | 397.16 s |
| 1543 | size/XL | complete | 4 | 1 | 1 | 0 | $0.634711 | 0 | 315.44 s |
| 2757 | size/XXL | complete | 2 | 1 | 1 | 0 | $1.244292 | 0 | 454.56 s |

| Size | Cases | Completed reviews | Known-defect recall | Precision | Cost | Unknown charges |
| --- | --- | --- | --- | --- | --- | --- |
| size/XS | 5 | 5 | 33.3% | 100.0% | $1.269577 | 0 |
| size/S | 4 | 4 | 42.9% | 75.0% | $1.880104 | 0 |
| size/M | 3 | 3 | 33.3% | 50.0% | $1.573004 | 0 |
| size/L | 2 | 2 | 85.7% | 75.0% | $1.748118 | 0 |
| size/XL | 1 | 1 | 25.0% | 50.0% | $0.634711 | 0 |
| size/XXL | 1 | 1 | 50.0% | 50.0% | $1.244292 | 0 |

| Role | Requested model | Effort | Invocations | Valid cases | Assessment | Cost | Cumulative stage time |
| --- | --- | --- | --- | --- | --- | --- | --- |
| classifier | z-ai/glm-5.3 | low | 16 | 16 | exercised | $0.187975 | 150.76 s |
| protocol | deepseek/deepseek-v4.1-flash | high | 13 | 13 | exercised | $1.557268 | 2613.49 s |
| skeptical | z-ai/glm-5.3 | high | 15 | 15 | exercised | $2.745739 | 1963.12 s |
| intent-drift | deepseek/deepseek-v4.1-flash | high | 1 | 1 | exercised | $0.064229 | 150.74 s |
| intent-review | z-ai/glm-5.3 | high | 0 | 0 | unassessed | — | — |
| test | deepseek/deepseek-v4.1-flash | high | 14 | 14 | exercised | $0.733996 | 1628.44 s |
| dependency | deepseek/deepseek-v4.1-flash | high | 6 | 6 | exercised | $0.273008 | 774.24 s |
| code-compressor | z-ai/glm-5.3 | high | 16 | 16 | exercised | $1.777164 | 1235.17 s |
| rust-style | z-ai/glm-5.3-flash | low | 14 | 14 | exercised | $0.110037 | 329.09 s |
| general-reviewer | deepseek/deepseek-v4.1-flash | high | 16 | 16 | exercised | $0.900390 | 1869.82 s |

## R1 compared with R0

| Case | R0 outcome | R1 outcome | Additional final bugs | Additional unsupported | Additional severe misses | Cost difference USD |
| --- | --- | --- | --- | --- | --- | --- |
| pr-1494 | complete | complete | 0 | 0 | 0 | -0.031369 |
| pr-2123 | complete | complete | -1 | 0 | 1 | -0.163121 |
| pr-1540 | complete | complete | 0 | 0 | 0 | — |
| pr-2011 | complete | complete | 1 | 0 | 0 | — |
| pr-2278 | complete | complete | 1 | 0 | 0 | -0.060463 |
| pr-1447 | complete | complete | 0 | 0 | 0 | — |
| pr-1461 | complete | complete | 1 | -1 | 0 | — |
| pr-1685 | complete | complete | -1 | 0 | 1 | -0.053803 |
| pr-1489 | complete | complete | 0 | -1 | 0 | -0.309651 |
| pr-1773 | complete | complete | 0 | 0 | 0 | 0.000888 |
| pr-1987 | complete | complete | 0 | 1 | 0 | -0.160710 |
| pr-1699 | complete | complete | -1 | 0 | 0 | -0.184051 |
| pr-2175 | complete | complete | 0 | 1 | 0 | -0.687110 |
| pr-1631 | complete | complete | -2 | 1 | 0 | -0.690375 |
| pr-1543 | complete | complete | 2 | 1 | 0 | -0.134689 |
| pr-2757 | complete | complete | -1 | 1 | 0 | — |

## R2 compared with R0

| Case | R0 outcome | R2 outcome | Additional final bugs | Additional unsupported | Additional severe misses | Cost difference USD |
| --- | --- | --- | --- | --- | --- | --- |
| pr-1494 | complete | complete | 0 | 0 | 0 | — |
| pr-2123 | complete | complete | 0 | 0 | 0 | — |
| pr-1540 | complete | complete | 0 | 0 | 0 | -0.064153 |
| pr-2011 | complete | complete | 1 | 0 | 0 | — |
| pr-2278 | complete | complete | 0 | 0 | 0 | — |
| pr-1447 | complete | complete | 1 | 0 | 0 | — |
| pr-1461 | complete | complete | 0 | -1 | 0 | — |
| pr-1685 | complete | complete | 0 | 0 | 0 | — |
| pr-1489 | complete | complete | 0 | -2 | 0 | -0.267833 |
| pr-1773 | complete | complete | 0 | 0 | 0 | 0.141321 |
| pr-1987 | complete | complete | 0 | 1 | 0 | -0.028690 |
| pr-1699 | complete | complete | -1 | 1 | 0 | -0.124797 |
| pr-2175 | complete | complete | -1 | 0 | 0 | -0.809725 |
| pr-1631 | complete | complete | 0 | 2 | 0 | -0.575536 |
| pr-1543 | complete | failed | -1 | 0 | 1 | -0.200685 |
| pr-2757 | complete | complete | 0 | 1 | 0 | — |

## R3 compared with R0

| Case | R0 outcome | R3 outcome | Additional final bugs | Additional unsupported | Additional severe misses | Cost difference USD |
| --- | --- | --- | --- | --- | --- | --- |
| pr-1494 | complete | complete | 0 | 0 | 0 | 0.044565 |
| pr-2123 | complete | complete | 0 | 0 | 0 | 0.548746 |
| pr-1540 | complete | complete | 0 | 0 | 0 | -0.167923 |
| pr-2011 | complete | complete | 0 | 0 | 0 | — |
| pr-2278 | complete | complete | 0 | 0 | 0 | 0.547274 |
| pr-1447 | complete | complete | 1 | 0 | 0 | — |
| pr-1461 | complete | complete | 0 | -1 | 0 | — |
| pr-1685 | complete | complete | 0 | 0 | 0 | 0.656296 |
| pr-1489 | complete | complete | -1 | -2 | 0 | 0.298706 |
| pr-1773 | complete | complete | 0 | 0 | 0 | 0.855707 |
| pr-1987 | complete | complete | 0 | 1 | 0 | 0.520366 |
| pr-1699 | complete | complete | -1 | 0 | 0 | 0.526163 |
| pr-2175 | complete | complete | -2 | 0 | 0 | 0.492135 |
| pr-1631 | complete | complete | 1 | 0 | 0 | 0.874977 |
| pr-1543 | complete | complete | 2 | 0 | 0 | 0.468409 |
| pr-2757 | complete | complete | -1 | 1 | 0 | — |

## R4 compared with R0

| Case | R0 outcome | R4 outcome | Additional final bugs | Additional unsupported | Additional severe misses | Cost difference USD |
| --- | --- | --- | --- | --- | --- | --- |
| pr-1494 | complete | complete | 0 | 0 | 0 | -0.000926 |
| pr-2123 | complete | complete | -2 | 0 | 2 | -0.193122 |
| pr-1540 | complete | complete | 0 | 0 | 0 | -0.156087 |
| pr-2011 | complete | complete | 1 | 0 | 0 | — |
| pr-2278 | complete | complete | 0 | 0 | 0 | -0.003138 |
| pr-1447 | complete | complete | 0 | 0 | 0 | — |
| pr-1461 | complete | complete | 0 | 0 | 0 | — |
| pr-1685 | complete | complete | 0 | 0 | 0 | 0.141392 |
| pr-1489 | complete | complete | -1 | -2 | 0 | -0.481510 |
| pr-1773 | complete | complete | 0 | 0 | 0 | 0.173391 |
| pr-1987 | complete | complete | 0 | 0 | 0 | -0.312278 |
| pr-1699 | complete | complete | -1 | 1 | 0 | 0.045946 |
| pr-2175 | complete | complete | 0 | 0 | 0 | -0.528310 |
| pr-1631 | complete | complete | 0 | 2 | 0 | -0.501404 |
| pr-1543 | complete | complete | 0 | 1 | 0 | -0.041265 |
| pr-2757 | complete | complete | 0 | 1 | 0 | — |

## Decision rule

- Require policy compliance, usable structured outputs, preserved required stages and exercised coverage.
- Investigate every confirmed critical or high-severity regression and every severe finding lost in verification.
- Compare paired PR results, reliability, latency and complete spend. Lower cost can support a quality-preserving roster.
- Recommend a whole evaluated roster only if its evidence supports a trial. One pass on this cohort leaves small differences inconclusive.
