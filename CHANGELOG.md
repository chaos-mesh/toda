# Changelog

Notable changes since Toda 0.3.0 follow [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Fixed

- Raised the soft `RLIMIT_NOFILE` limit to the hard limit at startup, preventing `EMFILE` when targets have more than about 1,000 open files. [#72](https://github.com/chaos-mesh/toda/pull/72)

## [0.5.1] - 2026-12-13

### Changed

- Sped up replacement of open file descriptors and memory mappings during fault injection. [#69](https://github.com/chaos-mesh/toda/pull/69)

### Fixed

- Fixed handling of rename flags. `RENAME_EXCHANGE` now swaps files or directories and updates the tracked paths of both entries and their descendants. [#57](https://github.com/chaos-mesh/toda/pull/57)

## [0.5.0] - 2026-12-07

### Added

- Added passthrough and fault injection for four read-only `ioctl` commands on files and directories (`FS_IOC_GETFLAGS`, `FS_IOC_GETVERSION`, `FS_IOC_FSGETXATTR`, and `FS_IOC_GETFSLABEL`). Unsupported commands are rejected before injection. [#64](https://github.com/chaos-mesh/toda/pull/64), [#66](https://github.com/chaos-mesh/toda/pull/66)

### Changed

- Rules targeting all operations now include supported `ioctl` requests. With Chaos Mesh v2.8.9, omit `methods` to select all operations because its webhook rejects updates with `methods: []`. [#64](https://github.com/chaos-mesh/toda/pull/64)

### Fixed

- Preserved inode identity across renames and hard links, distinguished recreated files from deleted ones, and made directory listings agree with lookups on submounts and OverlayFS. [#65](https://github.com/chaos-mesh/toda/pull/65)
- Kept metadata, truncation, sync, and extended attribute operations working on open handles after unlink or rename-overwrite. Preserved errors from the backing filesystem. [#67](https://github.com/chaos-mesh/toda/pull/67)

## [0.4.1] - 2026-12-06

### Fixed

- Restored rule matching for symlinked mount paths. Filters use the path supplied to `--path`, including symlink components. [#62](https://github.com/chaos-mesh/toda/pull/62)

## [0.4.0] - 2026-12-06

### Added

- Added Linux arm64 releases with support for replacing open file descriptors, working directories, and memory mappings. [#55](https://github.com/chaos-mesh/toda/pull/55)

### Changed

- Updated the example workload and JSON-RPC rules to demonstrate latency, errors, attribute overrides, and data corruption. [#60](https://github.com/chaos-mesh/toda/pull/60)

### Fixed

- Applied configured faults to directory sync operations (`FSYNCDIR`). [#58](https://github.com/chaos-mesh/toda/pull/58)

## [0.3.0] - 2026-10-16

### Changed

- Switched to stable Rust 1.99.1. The Linux amd64 release binary requires glibc 2.34 or newer. [#51](https://github.com/chaos-mesh/toda/pull/51)
- Removed empty backing directories after successful mount recovery while preserving any remaining files. [#52](https://github.com/chaos-mesh/toda/pull/52)

### Removed

- Removed the shutdown channel argument from `RpcImpl::new`. The JSON-RPC wire format stayed the same. [#53](https://github.com/chaos-mesh/toda/pull/53)

### Fixed

- Returned the original setup error from `get_status` when mounting failed. [#53](https://github.com/chaos-mesh/toda/pull/53)

[Unreleased]: https://github.com/chaos-mesh/toda/compare/v0.5.1...master
[0.5.1]: https://github.com/chaos-mesh/toda/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/chaos-mesh/toda/compare/v0.4.1...v0.5.0
[0.4.1]: https://github.com/chaos-mesh/toda/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/chaos-mesh/toda/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/chaos-mesh/toda/compare/v0.2.5...v0.3.0
