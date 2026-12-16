What observable regression would existing scenarios miss?
Extend an existing scenario when that keeps the failure clear.
A refactoring that preserves observable behavior should leave the tests passing.

When repeating a [Core](../ironrdp-testsuite-core/AGENTS.md) case, identify the distinct failure that I/O, a native backend or another Extra dependency can expose.
For subprocesses, follow the [executable selection and isolation rules](../../ARCHITECTURE.md#exercising-a-process).
