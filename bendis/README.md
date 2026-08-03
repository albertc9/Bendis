
# Bendis

[![Crates.io](https://img.shields.io/crates/v/bendis.svg)](https://crates.io/crates/bendis)
[![Crates.io Downloads](https://img.shields.io/crates/d/bendis)](https://crates.io/crates/bendis)
[![GitHub](https://img.shields.io/badge/GitHub-Bendis-black?logo=github)](https://github.com/albertc9/Bendis)
[![GitLab](https://img.shields.io/badge/GitLab-IHEP%20Repo-orange?logo=gitlab)](https://code.ihep.ac.cn/heris/bendis)


A patch tool for Bender to work better in the HERIS project.

> Author: Albert L. ZHANG, IHEP 
> 
> Email: albert.cheung@cern.ch
---

### Links

- **Crates.io:** https://crates.io/crates/bendis  
- **GitHub:** https://github.com/albertc9/Bendis  
- **GitLab (IHEP internal):** https://code.ihep.ac.cn/heris/bendis  
- **Bendis For Users**: https://code.ihep.ac.cn/heris/gitlab-profile/-/wikis/Bendis-For-Users

---

### Features

- **IHEP Source Authority**: Resolves Pulp dependencies through IHEP SSH mirrors when they exist
- **Recursive Enforcement**: Covers direct and transitive Bender dependencies, plugins, submodules, and Git LFS
- **Safe Updates**: Resolves in disposable state and activates dependency files transactionally
- **Project-Local Inputs**: Recognizes and transactionally mirrors project-owned Bender inputs
- **Upstream Bender**: Uses an unmodified Bender installation
- **Fast**: Written in Rust for optimal performance  

---

### Installation

```bash
cargo install bendis
```

Bendis 0.6.5 requires Rust 1.89 or newer to build and Git in `PATH`.
Dependency updates require Bender 0.32.1 or newer on the 0.32 release line;
Bender 0.33 and later are rejected until the embedded schema is updated.
Git LFS 3.5.1 or newer is required only when the selected dependency graph uses
LFS. On macOS:

```bash
brew install git-lfs
git lfs install
```

On other systems, install Git LFS 3.5.1 or newer with the platform package
manager or from [git-lfs.com](https://git-lfs.com/), then run `git lfs install`.

---

### Usage

#### Initialize a project

```bash
bendis init
```

Creates a `bendis_workspace/` directory with blank `Bender.yml` and `.bender.yml`,
plus the default `source-policy.toml`.

If the workspace already exists, interactive initialization asks before replacing
the complete directory and defaults to No. Non-interactive replacement requires:

```bash
bendis init --force
```

Replacement is recoverable on ordinary failure. If a crash leaves a
`bendis_workspace.bendis-backup-*` directory, Bendis reports it for manual
recovery and does not delete it automatically.

#### Update dependencies

When using Bendis, **only edit the configuration files inside `bendis_workspace/`**.
The copies in the project root will be overwritten.

Update dependencies with:

```bash
bendis update
```

`bendis update` is the supported dependency-update entry point. The project
must track `bendis_workspace/source-policy.toml`. Its default policy is:

```toml
version = 1

[[rewrite]]
from = "github.com/pulp-platform/"
to = "git@code.ihep.ac.cn:heris/heris-platform/"
```

Bendis automatically scans resolved dependencies. Pulp GitHub repositories use
the corresponding IHEP repository over SSH. GitHub is allowed only for a
repository that is completely absent from IHEP and is declared explicitly:

```toml
[[exception]]
repository = "github.com/pulp-platform/example"
reason = "No corresponding IHEP repository"
```

Authentication, transport, and missing-version failures do not fall back to
GitHub. Bendis also rejects conflicting Git URL rewrites, custom Bender Git
commands, and Bender `db_dir` settings that bypass policy isolation. It does not
modify user Git or Bender configuration.

Before activation, Bendis recognizes every top-level project-local input used by
the authoritative Bender configuration. It stages and content-verifies complete
workspace mirrors, rejects concurrent input changes, then activates dependency
files, mirrors, and the managed workspace ignore block as one recoverable
transaction. The project-root `.gitignore` is never changed.

To prepare dependencies for RTL hardening and activate the resulting local RTL,
place the `aegisrtl` repository next to the project root and run:

```bash
bendis update --hard
```

Hard mode is supported only when run from the `heris-soc` project root and
requires a Bender version with `script template-json` support. If
`../aegisrtl/scripts/harden.sh` is missing, Bendis reports that hardening was skipped and
activates the local RTL without hardening. Bendis reuses existing Bender caches and only
retries checkout with remote access when local dependencies are incomplete.
If a dependency checkout already matches the locked revision but still has uninitialized
Git submodules, Bendis recreates only that incomplete checkout before the remote retry and
preserves unrelated checkout caches.
Project-local Path entries are normalized in workspace and active lock files before the
AegisRTL workspace is prepared. Generated dependency overrides are sorted by package name.
Generated local dependency directories are replaced on each hardening run.
After a successful update, Bendis removes numbered conflict copies of generated Bender files.
Possible conflict copies of editable workspace configuration are reported but not removed.
Project-local Path dependencies must remain inside the project and outside
`bendis_workspace/`. If hard mode fails after the normal update, Bendis restores the active
`Bender.yml`, `.bender.yml`, and `Bender.lock`. AegisRTL may modify only manifest inputs marked
`candidate: true`; every manifest input must remain present, non-candidate inputs must remain
unchanged, and independent report files are allowed.

If dependency access fails, the update stops without using GitHub as an
implicit fallback and restores tracked dependency configuration. If the process
is interrupted, the project lock is released by the operating system; the next
`bendis update` restores any journaled tracked files before starting a new
candidate. Incomplete ignored cache data may remain, but it is never activated.

#### Inspect project-local inputs

Run from the project root:

```bash
bendis local-inputs
bendis local-inputs --json
```

This read-only command validates `bendis_workspace/Bender.yml` and the optional
`bendis_workspace/.bender.yml`, then reports the top-level project entries read
through sources, include directories, local dependencies and overrides,
plugins, external flists, and vendor inputs. It does not invoke a system Bender,
access the network, create configuration, or change project or workspace state.

The result excludes machine-local `Bender.local` configuration and Bender output
or cache destinations. `bendis update` uses this same input set for mirroring,
candidate construction, ignore management, and hardening. JSON output uses
schema version 1 and reports `active_for_update: true`.

#### Other commands

All other commands are passed through to Bender transparently. Do not use
`bender update` for a policy-managed project because it bypasses Bendis.

---

### File Structure

> `(***)`: You may interest in and can be edited.
> `(-)`: Nobody, or generated automatically. Don't edit them if you don't understand Bendis.

```
project/
├── bendis_workspace/       # Bendis working directory
│   ├── .bender/            # (-)Bender cache folder (optional on Bendis config)
│   ├── Bender.yml          # (***)The config you need to edit
│   ├── .bender.yml         # (***)The overrides config you may need to edit
│   ├── source-policy.toml   # (***)Tracked dependency source policy
│   ├── Bender.lock         # (-)Generated by bendis automatically
│   └── <project-input>/     # (-)Mirror derived from Bender configuration
├── Bender.yml              # (-)Converted config
├── .bender.yml             # (-)Converted overrides (IHEP URLs)
├── Bender.lock             # (-)Final lock file generated automatically
├── .bender/                # (-)Dependencies directory generated automatically
├── <project-input>/         # (***)Project-owned source selected by Bender
└── ...
```
