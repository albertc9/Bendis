# Changelog

All notable changes to this project will be documented in this file.

## Unreleased

## 0.6.5 - 08-02-2026
### Fixed
- Recreate only an incomplete dependency checkout before the remote Bender retry when its Git submodules remain uninitialized, preserving unrelated checkout caches.

## 0.6.4 - 08-01-2026
### Changed
- Replace the initialization banner with a concise result and next action.
- Use restrained recovery messages that avoid internal transaction terminology.

### Fixed
- Report a missing workspace without a duplicated error prefix.

## 0.6.3 - 08-01-2026
### Added
- Activate the Project-Local Input Set for dependency updates, candidate construction, hardening, mirroring, update summaries, and workspace ignore management.
- Add deterministic content digests, concurrent-input detection, atomic mirror activation, rollback, and interrupted-update recovery.
- Add explicit confirmation for destructive workspace reinitialization and `bendis init --force` for non-interactive replacement.

### Changed
- Require Bender `>=0.32.1,<0.33.0` for updates so the executable matches the embedded Bender 0.32 schema line.
- Manage only a delimited block in `bendis_workspace/.gitignore`, preserve user rules, remove owned stale mirrors, and stop editing the project-root `.gitignore`.
- Derive all mirrored entries from authoritative Bender inputs instead of defaulting to `hw/` and `target/`.
- Limit `bendis update --hard` to the `heris-soc` project root.

### Fixed
- Preserve ordinary permission bits while excluding tool metadata from mirrors, reject unsafe workspace symlinks, and replace active files without mutating external hard links.
- Recover a committed update without rolling back only its configuration or mirror half when cleanup was interrupted.
- Accept an absent optional authoritative `.bender.yml` without recreating it in `bendis_workspace/`.
- Accept an empty dependency graph when Bender correctly produces no `.bender/` checkout directory.

## 0.6.2 - 08-01-2026
### Added
- Add read-only `bendis local-inputs` human output and JSON schema v1 with input origins.
- Recognize project-local sources, include directories, local dependencies and overrides, plugins, external flists, and vendor inputs through the pinned Bender 0.32.1 parser.

### Changed
- Raise the minimum supported Rust version to 1.89.

### Fixed
- Reject absolute and escaping inputs, unsafe symlinks, unsupported file types, reserved-name collisions, and configuration changes detected during recognition.
- Keep `Bender.local`, Bender output destinations, caches, and generated state outside the read-only preview.
- Leave `bendis update`, initialization, hardening, mirroring, and ignore management unchanged until 0.6.3.

## 0.6.1 - 07-30-2026
### Fixed
- Remove stale dependency candidates left by interrupted updates before starting the next update.

## 0.6.0 - 07-29-2026
### Added
- Add a tracked source policy that maps the Pulp GitHub namespace to IHEP SSH mirrors.
- Enforce the policy recursively through Bender Git operations, plugins, submodules, Git LFS, and hardening.
- Add isolated policy databases, disposable resolution candidates, interruption recovery, and concise source summaries.

### Changed
- Require unmodified Bender 0.32.1 or newer for dependency updates.
- Require Git LFS 3.5.1 or newer only when selected dependencies use LFS, and force IHEP LFS transfers over SSH.
- Make `bendis update` the supported update path for policy-managed projects.

### Fixed
- Reject conflicting Git URL rewrites and Bender settings that could bypass source enforcement.
- Serialize updates per project and preserve tracked dependency inputs across failures and interruptions.

## 0.5.13 - 07-29-2026
### Fixed
- Reject project-local path dependencies that escape the project or overlap `bendis_workspace/`.
- Restore the normal active Bender configuration when hard-mode activation fails.
- Drain Bender stdout and stderr concurrently to prevent update deadlocks.
- Reject AegisRTL changes to non-candidate manifest inputs and missing manifest inputs.

### Added
- Add CLI integration coverage for update safety and hardening contracts.
- Add Rust formatting, Clippy, and test checks to GitHub Actions.

## 0.5.12 - 07-12-2026
### Fixed
- Remove numbered conflict copies of generated Bender configuration and lock files after a successful update.
- Preserve and report numbered configuration copies in `bendis_workspace/` because they may contain user changes.

## 0.5.11 - 07-12-2026
### Changed
- Replace generated local dependency directories instead of merging with content from earlier hardening runs.
- Reject local dependency directories that conflict with tracked AegisRTL tool content.

## 0.5.10 - 07-12-2026
### Changed
- Sort generated dependency overrides by package name for deterministic Bender configuration output.
- Keep dependency-only Git diffs stable across repeated updates.

## 0.5.9 - 07-12-2026
### Fixed
- Normalize project-local Path entries in `bendis_workspace/Bender.lock` as well as the active root lock.
- Preserve the workspace lock's original Git sources while generating IHEP sources for the root lock.

## 0.5.8 - 07-12-2026
### Fixed
- Resolve relative project and workspace directories before normalizing absolute Path entries.
- Handle Bender lock paths correctly when Bendis is run from `heris-soc/` with `root_dir` set to `.`.

## 0.5.7 - 07-12-2026
### Fixed
- Normalize project-local absolute Path entries from Bender lock files before preparing AegisRTL.
- Keep generated mirror and hardening configuration free of machine-specific local paths.

## 0.5.6 - 07-12-2026
### Changed
- Reuse exact Bender lock files and local dependency caches during IHEP and AegisRTL checkout.
- Preserve the root Bender cache and AegisRTL Git databases across updates.

### Fixed
- Report skipped and failed hardening without describing unmodified RTL as hardened.
- Pair dependency checkouts by package name without copying Git metadata or path-specific checkout suffixes.

## 0.5.5 - 07-11-2026
### Fixed
- Restore the root override from `bendis_workspace/.bender.yml` before updating workspace dependencies.

## 0.5.4 - 07-11-2026
### Fixed
- Generate complete local Path overrides while preserving dependency manifests and rebasing only root source paths.

## 0.5.3 - 07-11-2026
### Fixed
- Match locked package names and checkout package names without ASCII case differences.

## 0.5.2 - 07-11-2026
### Fixed
- Accept both plain paths and source annotation objects in Bender `template-json` output.

## 0.5.1 - 07-11-2026
### Fixed
- Show `bendis update --hard` in the root command help.
- Use the Clap command definition for both `bendis --help` and the no-argument help output.
- Make `--help` and `--version` independent of user configuration and network access.

### Changed
- Exclude legacy project-specific `.bendis/` files from the crates.io package.

## 0.5.0 - 07-11-2026
### Added
- Add `bendis update --hard` for preparing and activating RTL through AegisRTL.
- Add RTL manifests, source metadata, and a placeholder hardening script for integration testing.

### Changed
- Update the package version to 0.5.0.
- Allow normal `bendis update` to restore the standard dependency configuration after hard mode.

## 0.4.0 - 11-22-2025
### Fixed

### Added
- Support different path for rtl code only for the target module. Not only in `hw/` or something others.
- Add function `extract_path_dependencies()`

### Changed
- Now the workspace for rtl code only for the target module is in root directory, not in `bendis_workspace`.
- Changed function `copy_root_dirs_to_bendis_workspace()`, `ensure_bendis_workspace_gitignore_entries()`, and `ensure_root_gitignore_excludes_hw_target()`.

## 0.3.0 - 11-19-2025
### Fixed

### Added
- Support debug mode for better logging.

### Changed
- Workspace from `bendis` to `bendis_workspace`.

## 0.2.5 - 11-17-2025

## 0.2.4 - 11-16-2025

## 0.2.3 - 11-16-2025

## 0.2.2 - 11-16-2025

## 0.2.1 - 11-15-2025

## 0.2.0 - 11-15-2025

## 0.1.1 - 11-15-2025

## 0.1.0 - 11-15-2025

## 0.0.0 - 11-15-2025
### Added
- First commit.
