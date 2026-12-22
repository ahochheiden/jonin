# jonin

A Ninja replacement in Rust that runs the same build files with smarter scheduling.

*Jōnin* (上忍, pronounced "JOH-neen") means "high ninja".

- **Critical path scheduling.** Starts the work that the rest of the build waits on first, ranked by a built in weighting or by recorded durations (`--critical-path=duration`).
- **Jobserver support.** Shares job slots with `make`, `cargo` and `rustc` as a GNU jobserver client, or hosts the pool itself (`--jobserver-pool`).
- **Memory aware.** Starts fewer jobs when the machine runs low on memory.
- **Content digests.** With `--digest`, a file that was touched but did not change does not trigger a rebuild.
- **Watchman integration.** Asks Watchman what changed, without a stat of every file.
- **Machine readable output.** `--events=json` streams build events for tools to consume.
- **Tuned on Firefox.** Developed and benchmarked against full Firefox builds.
