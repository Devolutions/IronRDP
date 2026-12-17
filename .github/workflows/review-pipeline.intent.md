## Reviewer pipeline

`review-pipeline.yml` is a reusable GitHub Actions workflow with `workflow_call` as its only trigger.
The caller owns publication.

```text
evidence -> specialist reviewers running in parallel -> general reviewer aggregating everything
```

The general reviewer independently inspects the pull request, attempts to falsify every candidate, and records exactly one `accepted`, `refined`, or `rejected` disposition per candidate.
It can merge overlapping candidates and add findings that no specialist reported.
Reviewer findings use severity and a question boolean.

- Configure reviewer actions for at most four request retries after the initial attempt.
- Stream provider responses under idle, byte, and monotonic stage budgets.
- Keep each provider job alive long enough to persist a bounded stage failure.

### Specialist reviewers

The caller selects specialists and identifies which are required.
Supported specialists include:

- protocol
- skeptical
- intent drift
- intent review
- test
- dependency
- code compressor
- Rust style

Run selected specialists in a matrix without a parallelism cap.

### Model selection

Choose reviewer models for the task each reviewer performs.
Use published benchmark scores as references for candidate selection, with the model version, reasoning setting, harness and dataset limitations recorded.
Do not treat broad reasoning or coding scores as direct evidence of review quality.
Account and provider-policy eligibility is a prerequisite; a public catalog listing or acceptable price does not establish access.
Exclude unavailable models from execution without relaxing access, privacy or routing restrictions.
Candidate comparisons may change models and explicitly configured reasoning efforts for any reviewer whose task evidence supports the hypothesis.
Missing direct task scores remain an evidence limitation rather than an automatic exclusion.

Use these references where comparable scores are available:

| Reviewer | Benchmark references |
| --- | --- |
| protocol | ReviewBench correctness and security, SecPRBench security, and LongBench v2 as a secondary source-comprehension reference |
| skeptical | ReviewBench, CodeReviewBench and MacroscopeBench; SecPRBench for security |
| intent-drift | LongBench v2 as a secondary reference; no public benchmark directly measures repository-intent drift |
| intent-review | IFBench as a secondary reference; no public benchmark directly measures human-owned repository-intent quality |
| test | ReviewBench testing and TestGenEval as a secondary reference |
| dependency | SWE-bench Multilingual Rust as a secondary reference; no public benchmark directly measures dependency-review quality |
| code-compressor | ReviewBench maintainability and AACR-Bench maintainability and readability |
| rust-style | IFBench and SWE-bench Multilingual Rust as secondary references |
| general-reviewer | ReviewBench, CodeReviewBench and MacroscopeBench precision and recall; SecPRBench fixed-code controls |

Use local IronRDP comparisons with fixed evidence and production review behavior to decide model assignments and reasoning effort.
Record each requested effort and any documented provider mapping; do not infer equal compute from equal effort labels.
Evaluate valid findings, unsupported findings, severe misses, completion reliability, latency and total cost.
For the general reviewer, evaluate both unsupported candidates accepted and valid candidates rejected.
Keep unexercised roles and inconclusive results explicit.

Every reviewer request, including repair and retry attempts, must enforce provider-specific input and output unit-price ceilings no greater than the recorded GLM 5.4 reference.
Use ordinary uncached rates and applicable context tiers; temporary discounts do not establish eligibility.
Preserve provider access and privacy restrictions, and fail explicitly when no permitted endpoint satisfies the constraints.
Record the reference prices and effective ceilings with the model-selection evidence.

### Failure and repair

- Retry transient provider failures only within the logical call that failed.
- Never restart a reviewer stage or discard its completed conversation.
- Set the 130-minute reviewer job timeout to cover one stage and cleanup.
- Produce schema-conforming output with minimal, bounded repair and review-specific semantic validation.
- Report each rejected output attempt's validation reason with bounded, sanitized diagnostics.
- Never discard findings during output repair; fail the stage if repair cannot produce valid output.

Reusing results across workflow runs is not required.
A later run starts fresh.

### Outputs

- Return a validated general review only when every required specialist succeeds.
- Return every stage's outcome and failure reason, distinguishing reduced coverage from full completion.

Return metrics only for LLM-powered stages, including failed attempts and marking unavailable data:

- Clearly labeled input, output, and total token usage, accumulated across requests.
- Elapsed time in seconds; label summed durations as cumulative rather than wall-clock time.
- Request-retry count.
- Output-repair count.

Count each provider attempt only once.
