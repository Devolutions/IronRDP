# Corpus changes

## Discovery timestamps

The frozen pool records 437 leads from 1,071 merged PRs.
Discovery originally compared Git timestamps with explicit offsets and GitHub timestamps in UTC as strings.
Comparing the instants instead yields 444 leads from the same inputs.
It removes #1564 and adds #1456, #1492, #1843, #1844, #1845, #1846, #2410 and #2718.

With the recorded seed, only #1845 and #1843 enter the screened prefix, both in XS.
[The referring change](https://github.com/Devolutions/IronRDP/commit/0c3fc7027cd02a49f892379ced124304b84ee2c9) fixes fast-path input flags and cites those PRs as related work.
It corrects neither the GCC encryption methods changed by #1845 nor the client information flags changed by #1843.
Both fail defect attribution, so all 16 accepted snapshots remain unchanged.
Use the archived pool and selection record to replay the original comparison.

## Evaluator correction

[Inventory v2](../results/2026-12-17/inventory-v2.json) withdraws the pre-existing interpolation claim on #1494, records the empty token defect in that diff and adds 13 independently verified defects.
Use the corrected inventory for scoring.
The original cards remain bound to the selection record for provenance.

## Version 1

Freeze 16 historical comparisons with independently checked defect cards and source-object restoration.
