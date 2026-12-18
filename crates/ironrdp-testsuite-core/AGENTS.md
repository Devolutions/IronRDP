What observable regression would existing scenarios miss?
Extend an existing scenario when that keeps the failure clear.
A refactoring that preserves observable behavior should leave the tests passing.

Keep Core portable and free of I/O.
Supply inputs such as bytes and time directly.
Put cases that need Extra dependencies in [Extra](../ironrdp-testsuite-extra/AGENTS.md), even if Core already builds those dependencies.
