# Instructions for AI coding agents

## Start here

Inspect `git status --short` and the existing diff. Preserve unrelated changes, including formatting, and make the smallest change that meets the request. Read the [CLI and configuration guide](README.md#run-and-configure-injection), then inspect the relevant callers and tests.

| Area | Entry points |
| --- | --- |
| CLI, setup, and recovery | [src/main.rs](src/main.rs) |
| Mount moves and FUSE setup | [src/mount_injector.rs](src/mount_injector.rs), [src/mount.rs](src/mount.rs), [src/fuse_device.rs](src/fuse_device.rs) |
| Filesystem operations, handles, and FUSE callbacks | [src/hookfs/](src/hookfs/) |
| JSON-RPC handlers and rule dispatch | [src/jsonrpc.rs](src/jsonrpc.rs), [src/injector/](src/injector/) |
| Process-reference replacement and rollback | [src/replacer/](src/replacer/) |
| Trace stops, registers, and syscalls | [src/ptrace/](src/ptrace/) |

Keep FUSE operations in `hookfs`, rule behavior in `injector`, replacement transactions in `replacer`, and traced execution in `ptrace`. Declare shared modules in [src/lib.rs](src/lib.rs) and import them from `toda` in the binary.

## Preserve behavior

Keep these contracts unless the request changes them.

- **Mount and process recovery.** Trace both `Injection::start` and `Injection::recover`. Recover mounts explicitly because dropping `MountInjectionGuard` leaves the mount in place. Keep unfinished replacement and mount state owned after errors. After reverse replacement succeeds, clean up retained FUSE references while targets stay stopped, restore the mount, then release targets. Preserve best-effort backing-directory cleanup. Treat an absent directory as already clean, warn on other removal failures, and preserve remaining contents.
- **Paths and file attributes.** Match filters against visible paths. When changing paths, check `hookfs` and mount management against the backing-path convention in [src/utils.rs](src/utils.rs). Read open-file attributes from the backing descriptor after unlink or rename-overwrite. For GETATTR filters, use the newest tracked path whose backing device and inode match the descriptor. Fall back to the saved opening path when no candidate can be verified. Release the file and inode table locks before filesystem calls or injected delays.
- **Rule dispatch.** Preserve rule order and first-error behavior in fallible hooks. Build the full replacement list before taking the write lock in `update`. Check lock scope and affected FUSE call sites when changing injectors. When adding an injector, update `InjectorConfig`, `MultiInjector::build`, the affected hooks, and the [examples](examples/) together.
- **Configuration and RPC.** Preserve the rule format, including `type` tags, camelCase fields, flattened filters, and the complete rule array as the single argument to `update`. Unknown method names are discarded, invalid glob patterns leave paths unrestricted, and `percent` is unchecked. `get_status` reports the initial setup result. Preserve application failure strings in `result` and JSON-RPC errors for malformed parameters. Reserve stdout for JSON-RPC and use the existing tracing setup for diagnostics on stderr. Update the README and examples when CLI or configuration behavior changes.
- **Traced execution and mappings.** For architecture changes, inspect both register and syscall backends and the shared replacement transactions. Check syscall restart, instruction alignment, page size, signal state, rollback, and thread release. Preserve original mappings until the batch can commit. Reject unsupported mappings before changing originals. See the [mapping backup and move code](src/replacer/mmap_replacer.rs) for the reservation and move flags.

## Verify the affected behavior

Check the host and toolchain before running Cargo or runtime checks. Use Linux x86-64 or AArch64, including for `--mount-only`. On other hosts, use a disposable Linux environment. Run Cargo from the repository root with the pinned stable toolchain. Keep [rust-toolchain](rust-toolchain) and `Cargo.lock` unless the task changes the toolchain or dependencies. Resolve dependency mismatches on stable Rust and follow the repository's [rustfmt settings](rustfmt.toml).

Use [the build guide](README.md#build) for prerequisites and [the Rust workflow](.github/workflows/rust.yml) for build, format, and Clippy commands. For packaging, use [the release workflow](.github/workflows/release.yml) and the build guide. Each Docker packaging build writes `./toda`. When comparing outputs, build sequentially and save each binary before starting the next build.

- **RPC and mount recovery checks.** Use the matching commands in [Develop and test](README.md#develop-and-test). For RPC changes, check both `result` and JSON-RPC errors. Run the ignored mount recovery tests when changing mount rollback or backing-directory cleanup.
- **POSIX tests.** Follow the FUSE setup in [Develop and test](README.md#develop-and-test), including `fusectl`. The tests delete and recreate directories under `/tmp/test_mnt` and `/tmp/test_mnt_backend`. Use a disposable Linux environment and run serially with one test process at a time. Keep the FUSE session guard bound throughout the test. When changing inode paths, handles, or attributes, run the deleted-open-file and rename-overwrite cases.
- **Injector behavior.** Verify the affected operation with an active rule through FUSE. Use an existing test if it covers that operation and rule. Otherwise, exercise the rule with a real mount.
- **CLI, mounts, and process replacement.** Run an injection and recovery cycle on native Linux or in full-system emulation. Use [the example workload](README.md#try-the-docker-workload) or an equivalent workload in the target PID and mount namespaces. Check baseline I/O, the active fault, rule updates or clearing, and restored I/O after SIGINT or SIGTERM. Exercise affected open descriptors, working directories, or mappings. Check pending delays, rollback, mount restoration, and traced-thread detachment where affected.
- **Architecture changes.** Verify on Linux x86-64 and AArch64. Report the architectures, kernels, and page sizes you exercised if they affect the change.
- **Documentation only.** Check affected paths, commands, and JSON examples against the source. Run `git diff --check` without installing a toolchain, changing host mount settings, or running a build.

If a prerequisite is unavailable, finish the checks you can run and report the checks you skipped and why. State the changes, actual verification, and release status separately when applicable. A build or a configured CI job establishes no runtime coverage.

## Commits, pull requests, and changelog

- Summarize the main change in a short commit subject. Omit the body unless the reason needs explanation.
- In PR descriptions, briefly explain the problem and what changed. Include only essential technical details and any required validation summary. Leave debugging history, local test details, commands, and logs out of the PR.
- Keep changelog entries short. Focus on user-visible changes and essential compatibility or upgrade notes. For changes merged via PRs, end each entry with Markdown links to all relevant PRs.

## Release Toda

1. Record notable changes under [Unreleased](CHANGELOG.md#unreleased). In the release PR against `master`, bump `toda` in `Cargo.toml` and `Cargo.lock`, move those entries into a dated version section, and update the comparison links.
2. Merge after checks pass. Push an annotated `vX.Y.Z` tag on the merged commit and wait for [Create Release](.github/workflows/release.yml).
3. The workflow publishes the matching `## [X.Y.Z]` section from [CHANGELOG.md](CHANGELOG.md). Verify the published notes match that section and check both Linux archives (amd64 and arm64) before reporting success.
