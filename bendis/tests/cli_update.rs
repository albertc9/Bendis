#[cfg(unix)]
mod unix {
    use std::fs;
    use std::fs::File;
    use std::os::unix::fs::symlink;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, ExitStatus, Output, Stdio};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    struct TimedOutput {
        status: ExitStatus,
        stderr: String,
        timed_out: bool,
    }

    struct Fixture {
        base: PathBuf,
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let base = std::env::temp_dir()
                .join(format!("bendis-cli-{label}-{}-{nonce}", std::process::id()));
            fs::create_dir_all(&base).unwrap();
            Self { base }
        }

        fn project(&self) -> PathBuf {
            self.base.join("heris-soc")
        }

        fn run_bendis(&self, arguments: &[&str]) -> Output {
            let bin_dir = self.base.join("bin");
            let mut paths = vec![bin_dir];
            if let Some(existing) = std::env::var_os("PATH") {
                paths.extend(std::env::split_paths(&existing));
            }
            let path = std::env::join_paths(paths).unwrap();

            Command::new(env!("CARGO_BIN_EXE_bendis"))
                .args(arguments)
                .current_dir(self.project())
                .env("PATH", path)
                .env("HOME", self.base.join("home"))
                .env("XDG_CONFIG_HOME", self.base.join("config"))
                .output()
                .unwrap()
        }

        fn run_bendis_with_timeout(&self, arguments: &[&str], timeout: Duration) -> TimedOutput {
            let bin_dir = self.base.join("bin");
            let mut paths = vec![bin_dir];
            if let Some(existing) = std::env::var_os("PATH") {
                paths.extend(std::env::split_paths(&existing));
            }
            let path = std::env::join_paths(paths).unwrap();
            let stdout_path = self.base.join("bendis.stdout");
            let stderr_path = self.base.join("bendis.stderr");
            let stdout = File::create(&stdout_path).unwrap();
            let stderr = File::create(&stderr_path).unwrap();
            let mut child = Command::new(env!("CARGO_BIN_EXE_bendis"))
                .args(arguments)
                .current_dir(self.project())
                .env("PATH", path)
                .env("HOME", self.base.join("home"))
                .env("XDG_CONFIG_HOME", self.base.join("config"))
                .stdout(Stdio::from(stdout))
                .stderr(Stdio::from(stderr))
                .spawn()
                .unwrap();

            let started = Instant::now();
            let (status, timed_out) = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break (status, false);
                }
                if started.elapsed() >= timeout {
                    child.kill().unwrap();
                    break (child.wait().unwrap(), true);
                }
                thread::sleep(Duration::from_millis(20));
            };

            TimedOutput {
                status,
                stderr: fs::read_to_string(stderr_path).unwrap(),
                timed_out,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.base).unwrap();
        }
    }

    fn write(path: impl AsRef<Path>, content: &str) {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn run_git(cwd: &Path, arguments: &[&str]) -> Output {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=Bendis Test",
                "-c",
                "user.email=bendis@example.invalid",
            ])
            .args(arguments)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            arguments,
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn install_incomplete_submodule_recovery_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'bender 0.32.1\n'; exit 0; fi
if [ "${1:-}" = "config" ]; then printf '{"db_dir":"%s","git":"git"}\n' "${BENDER_DB_DIR:-}"; exit 0; fi
if [ "${1:-}" = "-d" ]; then
  printf 'packages: {}\n' > ./bendis_workspace/Bender.lock
  exit 0
fi
checkout=.bender/git/checkouts/hwpe-mac-engine-test
if [ -e "$checkout" ]; then exit 0; fi
mkdir -p .bender/git/checkouts
if [ "${1:-}" = "--local" ]; then
  cp -R "$BENDIS_PROJECT_ROOT/test-fixtures/incomplete/." "$checkout"
elif [ "${1:-}" = "checkout" ]; then
  cp -R "$BENDIS_PROJECT_ROOT/test-fixtures/complete/." "$checkout"
fi
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn prepare_submodule_checkout_templates(fixture: &Fixture) {
        let project = fixture.project();
        let fixtures = project.join("test-fixtures");
        let submodule = fixtures.join("hwpe-ctrl-origin");
        let complete = fixtures.join("complete");
        let incomplete = fixtures.join("incomplete");
        fs::create_dir_all(&submodule).unwrap();
        run_git(&submodule, &["init", "-q"]);
        write(submodule.join("core.txt"), "initialized\n");
        run_git(&submodule, &["add", "core.txt"]);
        run_git(&submodule, &["commit", "-qm", "initial submodule"]);

        fs::create_dir_all(&complete).unwrap();
        run_git(&complete, &["init", "-q"]);
        run_git(
            &complete,
            &[
                "remote",
                "add",
                "origin",
                "git@code.ihep.ac.cn:heris/heris-platform/hwpe-mac-engine.git",
            ],
        );
        write(complete.join("README.md"), "dependency checkout\n");
        run_git(&complete, &["add", "README.md"]);
        run_git(&complete, &["commit", "-qm", "initial dependency"]);
        run_git(
            &complete,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                submodule.to_str().unwrap(),
                "ips/hwpe-ctrl",
            ],
        );
        write(
            complete.join(".gitmodules"),
            "[submodule \"ips/hwpe-ctrl\"]\n\
             \tpath = ips/hwpe-ctrl\n\
             \turl = git@code.ihep.ac.cn:heris/heris-platform/hwpe-ctrl.git\n",
        );
        run_git(
            &complete.join("ips/hwpe-ctrl"),
            &[
                "remote",
                "set-url",
                "origin",
                "git@code.ihep.ac.cn:heris/heris-platform/hwpe-ctrl.git",
            ],
        );
        run_git(&complete, &["add", ".gitmodules", "ips/hwpe-ctrl"]);
        run_git(&complete, &["commit", "-qm", "add hwpe-ctrl submodule"]);

        run_git(
            &fixtures,
            &[
                "clone",
                "-q",
                "--no-local",
                "--no-recurse-submodules",
                complete.to_str().unwrap(),
                incomplete.to_str().unwrap(),
            ],
        );
    }

    fn fixture_path(fixture: &Fixture) -> std::ffi::OsString {
        let mut paths = vec![fixture.base.join("bin")];
        if let Some(existing) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&existing));
        }
        std::env::join_paths(paths).unwrap()
    }

    fn install_source_policy(fixture: &Fixture) {
        write(
            fixture
                .project()
                .join("bendis_workspace/source-policy.toml"),
            "version = 1\n\
             [[rewrite]]\n\
             from = \"github.com/pulp-platform/\"\n\
             to = \"git@code.ihep.ac.cn:heris/heris-platform/\"\n",
        );
    }

    fn install_fake_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'bender 0.32.1\n'; exit 0; fi
if [ "${1:-}" = "config" ]; then printf '{"db_dir":"%s","git":"git"}\n' "${BENDER_DB_DIR:-}"; exit 0; fi
if [ "${1:-}" = "-d" ]; then
  printf 'packages: {}\n' > ./bendis_workspace/Bender.lock
elif [ "${1:-}" = "--local" ] || [ "${1:-}" = "checkout" ]; then
  mkdir -p .bender
fi
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_empty_graph_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'bender 0.32.1\n'; exit 0; fi
if [ "${1:-}" = "config" ]; then printf '{"db_dir":"%s","git":"git"}\n' "${BENDER_DB_DIR:-}"; exit 0; fi
if [ "${1:-}" = "-d" ]; then
  printf 'packages: {}\n' > ./bendis_workspace/Bender.lock
fi
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_recording_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'bender 0.32.1\n'; exit 0; fi
if [ "${1:-}" = "config" ]; then printf '{"db_dir":"%s","git":"git"}\n' "${BENDER_DB_DIR:-}"; exit 0; fi
: > "${BENDIS_PROJECT_ROOT:-.}/bender-invoked"
exit 0
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_custom_git_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'bender 0.32.1\n'; exit 0; fi
if [ "${1:-}" = "config" ]; then
  printf '{"db_dir":"%s","git":"/opt/custom/git"}\n' "${BENDER_DB_DIR:-}"
  exit 0
fi
: > "${BENDIS_PROJECT_ROOT:-.}/bender-invoked"
exit 0
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_custom_db_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'bender 0.32.1\n'; exit 0; fi
if [ "${1:-}" = "config" ]; then
  printf '{"db_dir":"/tmp/shared-bender-db","git":"git"}\n'
  exit 0
fi
: > "${BENDIS_PROJECT_ROOT:-.}/bender-invoked"
exit 0
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_lfs_dependency_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'bender 0.32.1\n'; exit 0; fi
if [ "${1:-}" = "config" ]; then printf '{"db_dir":"%s","git":"git"}\n' "${BENDER_DB_DIR:-}"; exit 0; fi
if [ "${1:-}" = "-d" ]; then
  printf 'packages: {}\n' > ./bendis_workspace/Bender.lock
elif [ "${1:-}" = "--local" ] || [ "${1:-}" = "checkout" ]; then
  mkdir -p .bender/git/checkouts/lfs_dep
  printf '*.bin filter=lfs diff=lfs merge=lfs -text\n' > .bender/git/checkouts/lfs_dep/.gitattributes
fi
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_summary_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'bender 0.32.1\n'; exit 0; fi
if [ "${1:-}" = "config" ]; then printf '{"db_dir":"%s","git":"git"}\n' "${BENDER_DB_DIR:-}"; exit 0; fi
if [ "${1:-}" = "-d" ]; then
  cat > ./bendis_workspace/Bender.lock <<'EOF'
packages:
  common_cells:
    revision: abc123
    source:
      Git: https://github.com/pulp-platform/common_cells.git
    dependencies: []
  missing_core:
    revision: def456
    source:
      Git: https://github.com/pulp-platform/missing_core.git
    dependencies: []
  opentitan:
    revision: fedcba
    source:
      Git: https://github.com/lowRISC/opentitan.git
    dependencies: []
EOF
elif [ "${1:-}" = "--local" ] || [ "${1:-}" = "checkout" ]; then
  mkdir -p .bender/git/checkouts/fpnew/.git
  cat > .bender/git/checkouts/fpnew/.gitmodules <<'EOF'
[submodule "fpu_div_sqrt_mvp"]
	path = src/fpu_div_sqrt_mvp
	url = https://github.com/pulp-platform/fpu_div_sqrt_mvp.git
[submodule "export_fig"]
	path = tb/export_fig
	url = https://github.com/altmany/export_fig.git
EOF
fi
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_local_source_checking_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'bender 0.32.1\n'; exit 0; fi
if [ "${1:-}" = "config" ]; then printf '{"db_dir":"%s","git":"git"}\n' "${BENDER_DB_DIR:-}"; exit 0; fi
if [ "${1:-}" = "-d" ]; then
  printf 'packages: {}\n' > ./bendis_workspace/Bender.lock
elif [ "${1:-}" = "--local" ] || [ "${1:-}" = "checkout" ]; then
  test -f rtl/includes/core.sv
  mkdir -p .bender
fi
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_summary_git(fixture: &Fixture) {
        let executable = fixture.base.join("bin/git");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "config" ]; then exit 1; fi
if [ "${1:-}" = "ls-remote" ]; then
  printf 'remote: Repository not found.\n' >&2
  exit 128
fi
exit 0
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_git_gate(fixture: &Fixture) -> PathBuf {
        let gate = fixture.base.join("gate/git");
        fs::create_dir_all(gate.parent().unwrap()).unwrap();
        symlink(env!("CARGO_BIN_EXE_bendis"), &gate).unwrap();
        gate
    }

    fn install_recording_git(fixture: &Fixture) -> PathBuf {
        let executable = fixture.base.join("real-bin/git");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > "$BENDIS_TEST_GIT_LOG"
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&executable, permissions).unwrap();
        executable
    }

    fn install_lfs_recording_git(fixture: &Fixture) -> PathBuf {
        let executable = fixture.base.join("real-bin/git");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "config" ] && [ "${2:-}" = "--get" ] && [ "${3:-}" = "lfs.url" ]; then
  printf 'git@code.ihep.ac.cn:heris/heris-platform/common_cells.git\n'
  exit 0
fi
printf '%s\n' "$@" > "$BENDIS_TEST_GIT_LOG"
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&executable, permissions).unwrap();
        executable
    }

    fn install_submodule_recording_git(fixture: &Fixture) -> PathBuf {
        let executable = fixture.base.join("real-bin/git");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "config" ] && [ "${2:-}" = "--file" ]; then
  printf 'submodule.common_cells.url ../common_cells.git\n'
  exit 0
fi
if [ "${1:-}" = "remote" ] && [ "${2:-}" = "get-url" ]; then
  printf '%s\n' "$BENDIS_TEST_PARENT_DB"
  exit 0
fi
if [ "${1:-}" = "-C" ] && [ "${3:-}" = "remote" ]; then
  printf 'git@code.ihep.ac.cn:heris/heris-platform/fpnew.git\n'
  exit 0
fi
printf '%s\n' "$@" > "$BENDIS_TEST_GIT_LOG"
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&executable, permissions).unwrap();
        executable
    }

    fn install_absolute_submodule_recording_git(fixture: &Fixture) -> PathBuf {
        let executable = fixture.base.join("real-bin/git");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "config" ] && [ "${2:-}" = "--file" ]; then
  printf 'submodule.common_cells.url https://github.com/pulp-platform/common_cells.git\n'
  exit 0
fi
printf '%s\n' "$@" > "$BENDIS_TEST_GIT_LOG"
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&executable, permissions).unwrap();
        executable
    }

    fn install_fake_git_lfs(fixture: &Fixture, version: &str) {
        let executable = fixture.base.join("bin/git-lfs");
        write(
            &executable,
            &format!("#!/bin/sh\nset -eu\nprintf 'git-lfs/{version} (test)\\n'\n"),
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_path_recording_git(fixture: &Fixture) {
        let executable = fixture.base.join("bin/git");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > "$BENDIS_TEST_GIT_LOG"
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_policy_exercising_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'bender 0.32.1\n'; exit 0; fi
if [ "${1:-}" = "config" ]; then printf '{"db_dir":"%s","git":"git"}\n' "${BENDER_DB_DIR:-}"; exit 0; fi
if [ "${1:-}" = "-d" ]; then
  printf '%s\n' "${BENDER_DB_DIR:-missing}" > "${BENDIS_PROJECT_ROOT:-.}/bender-db-dir"
  git clone https://github.com/pulp-platform/common_cells.git checkout
  cat > ./bendis_workspace/Bender.lock <<'EOF'
packages:
  common_cells:
    revision: abc123
    version: 1.0.0
    source:
      Git: https://github.com/pulp-platform/common_cells.git
    dependencies: []
EOF
elif [ "${1:-}" = "--local" ] || [ "${1:-}" = "checkout" ]; then
  mkdir -p .bender
fi
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_unavailable_ihep_git(fixture: &Fixture) {
        let executable = fixture.base.join("bin/git");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "config" ]; then exit 1; fi
printf 'ssh: connect to host code.ihep.ac.cn port 22: Operation timed out\n' >&2
exit 128
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_absent_ihep_git(fixture: &Fixture) {
        let executable = fixture.base.join("bin/git");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "ls-remote" ]; then
  printf 'remote: Repository not found.\n' >&2
  exit 128
fi
printf '%s\n' "$@" > "$BENDIS_TEST_GIT_LOG"
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_available_ihep_git(fixture: &Fixture) {
        let executable = fixture.base.join("bin/git");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "ls-remote" ]; then
  printf 'abc123\trefs/heads/main\n'
  exit 0
fi
printf '%s\n' "$@" > "$BENDIS_TEST_GIT_LOG"
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_exception_exercising_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'bender 0.32.1\n'; exit 0; fi
if [ "${1:-}" = "config" ]; then printf '{"db_dir":"%s","git":"git"}\n' "${BENDER_DB_DIR:-}"; exit 0; fi
if [ "${1:-}" = "-d" ]; then
  git clone https://github.com/pulp-platform/missing_core.git checkout
  cat > ./bendis_workspace/Bender.lock <<'EOF'
packages:
  missing_core:
    revision: abc123
    version: 1.0.0
    source:
      Git: https://github.com/pulp-platform/missing_core.git
    dependencies: []
EOF
elif [ "${1:-}" = "--local" ] || [ "${1:-}" = "checkout" ]; then
  mkdir -p .bender
fi
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_failing_candidate_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'bender 0.32.1\n'; exit 0; fi
if [ "${1:-}" = "config" ]; then printf '{"db_dir":"%s","git":"git"}\n' "${BENDER_DB_DIR:-}"; exit 0; fi
if [ "${1:-}" = "-d" ]; then
  printf 'packages:\n  partial: {}\n' > ./bendis_workspace/Bender.lock
  exit 23
fi
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_input_mutating_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'bender 0.32.1\n'; exit 0; fi
if [ "${1:-}" = "config" ]; then printf '{"db_dir":"%s","git":"git"}\n' "${BENDER_DB_DIR:-}"; exit 0; fi
if [ "${1:-}" = "-d" ]; then
  printf 'changed during dependency resolution\n' > "${BENDIS_PROJECT_ROOT}/rtl/core.sv"
  printf 'packages: {}\n' > ./bendis_workspace/Bender.lock
elif [ "${1:-}" = "--local" ] || [ "${1:-}" = "checkout" ]; then
  mkdir -p .bender
fi
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_activation_blocking_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'bender 0.32.1\n'; exit 0; fi
if [ "${1:-}" = "config" ]; then printf '{"db_dir":"%s","git":"git"}\n' "${BENDER_DB_DIR:-}"; exit 0; fi
if [ "${1:-}" = "-d" ]; then
  printf 'packages: {}\n' > ./bendis_workspace/Bender.lock
  chmod 0555 "${BENDIS_PROJECT_ROOT}/bendis_workspace"
elif [ "${1:-}" = "--local" ] || [ "${1:-}" = "checkout" ]; then
  mkdir -p .bender
fi
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_old_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then
  printf 'bender 0.32.0\n'
  exit 0
fi
: > "${BENDIS_PROJECT_ROOT:-.}/bender-invoked"
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_newer_schema_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then
  printf 'bender 0.33.0\n'
  exit 0
fi
: > "${BENDIS_PROJECT_ROOT:-.}/bender-invoked"
exit 91
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_blocking_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'bender 0.32.1\n'; exit 0; fi
if [ "${1:-}" = "config" ]; then printf '{"db_dir":"%s","git":"git"}\n' "${BENDER_DB_DIR:-}"; exit 0; fi
if [ "${1:-}" = "-d" ]; then
  : > "${BENDIS_PROJECT_ROOT:-.}/bender-started"
  while [ ! -f "${BENDIS_PROJECT_ROOT:-.}/release-bender" ]; do
    sleep 0.02
  done
  printf 'packages: {}\n' > ./bendis_workspace/Bender.lock
elif [ "${1:-}" = "--local" ] || [ "${1:-}" = "checkout" ]; then
  mkdir -p .bender
fi
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_interruptible_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'bender 0.32.1\n'; exit 0; fi
if [ "${1:-}" = "config" ]; then printf '{"db_dir":"%s","git":"git"}\n' "${BENDER_DB_DIR:-}"; exit 0; fi
if [ "${1:-}" = "-d" ]; then
  printf '%s\n' "$$" > "${BENDIS_PROJECT_ROOT:-.}/bender-pid"
  printf 'packages:\n  interrupted: {}\n' > ./bendis_workspace/Bender.lock
  : > "${BENDIS_PROJECT_ROOT:-.}/bender-started"
  while :; do
    sleep 0.05
  done
fi
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_failing_hard_update_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'bender 0.32.1\n'; exit 0; fi
if [ "${1:-}" = "config" ]; then printf '{"db_dir":"%s","git":"git"}\n' "${BENDER_DB_DIR:-}"; exit 0; fi
if [ "${3:-}" = "script" ]; then
  printf '{"srcs":[]}\n'
elif [ "${1:-}" = "-d" ]; then
  printf 'packages: {}\n' > ./bendis_workspace/Bender.lock
elif [ "${1:-}" = "--local" ] && [ "${2:-}" = "--git-submodules" ]; then
  mkdir -p .bender/git/checkouts
elif [ "${1:-}" = "checkout" ]; then
  mkdir -p .bender/git/checkouts
elif [ "${1:-}" = "--local" ] && [ "${2:-}" = "update" ]; then
  printf 'packages:\n  partial: {}\n' > Bender.lock
  exit 23
fi
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_gate_exercising_hard_update_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'bender 0.32.1\n'; exit 0; fi
if [ "${1:-}" = "config" ]; then printf '{"db_dir":"%s","git":"git"}\n' "${BENDER_DB_DIR:-}"; exit 0; fi
if [ "${3:-}" = "script" ]; then
  printf '{"srcs":[]}\n'
elif [ "${1:-}" = "-d" ]; then
  printf 'packages: {}\n' > ./bendis_workspace/Bender.lock
elif [ "${1:-}" = "--local" ] && [ "${2:-}" = "--git-submodules" ]; then
  case "$PWD" in
    */aegisrtl)
      git clone https://github.com/pulp-platform/common_cells.git .bender/git/checkouts/core
      ;;
  esac
  mkdir -p .bender/git/checkouts
elif [ "${1:-}" = "checkout" ]; then
  mkdir -p .bender/git/checkouts
elif [ "${1:-}" = "--local" ] && [ "${2:-}" = "update" ]; then
  printf 'packages: {}\n' > Bender.lock
fi
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_stderr_saturating_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'bender 0.32.1\n'; exit 0; fi
if [ "${1:-}" = "config" ]; then printf '{"db_dir":"%s","git":"git"}\n' "${BENDER_DB_DIR:-}"; exit 0; fi
(
  i=0
  while [ "$i" -lt 4096 ]; do
    printf 'bender stdout line that fills its pipe while stderr is also active\n'
    i=$((i + 1))
  done
) &
stdout_pid=$!
i=0
while [ "$i" -lt 4096 ]; do
  printf 'bender diagnostic line that fills the stderr pipe before stdout closes\n' >&2
  i=$((i + 1))
done
wait "$stdout_pid"
exit 17
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    fn install_non_candidate_mutating_hardener(fixture: &Fixture) {
        let executable = fixture.base.join("aegisrtl/scripts/harden.sh");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
test "$1" = ".aegis/effective-rtl.json"
printf '# changed by hardener\n' >> target/fpga/kcu105/tcl/run.tcl
printf '{"status":"complete"}\n' > .aegis/aegisrtl-report.json
"#,
        );
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }

    #[test]
    fn update_rejects_path_dependencies_outside_the_project() {
        for unsafe_path in [
            "/tmp/bendis-outside-project",
            "../outside-project",
            ".",
            "hw/../../outside-project",
            "bendis_workspace/local",
        ] {
            let fixture = Fixture::new("unsafe-path");
            let project = fixture.project();
            install_source_policy(&fixture);
            write(
                project.join("bendis_workspace/Bender.yml"),
                &format!(
                    "package:\n  name: root\ndependencies:\n  unsafe: {{ path: \"{unsafe_path}\" }}\n"
                ),
            );
            write(
                project.join("bendis_workspace/.bender.yml"),
                "overrides: {}\n",
            );
            write(project.join("sentinel.txt"), "must remain\n");
            install_fake_bender(&fixture);

            let output = fixture.run_bendis(&["update"]);
            let stderr = String::from_utf8_lossy(&output.stderr);

            assert!(
                !output.status.success(),
                "unsafe path {unsafe_path:?} was accepted"
            );
            assert!(
                [
                    "Absolute project input",
                    "outside the project root",
                    "invalid project input",
                    "portable collision",
                ]
                .iter()
                .any(|message| stderr.contains(message)),
                "unexpected error for {unsafe_path:?}: {stderr}"
            );
            assert_eq!(
                fs::read_to_string(project.join("sentinel.txt")).unwrap(),
                "must remain\n"
            );
        }
    }

    #[test]
    fn update_rejects_a_symlinked_workspace_mirror_before_mutation() {
        let fixture = Fixture::new("symlinked-workspace-mirror");
        let project = fixture.project();
        let external = fixture.base.join("external-rtl");
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\nsources:\n  - rtl/core.sv\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        write(project.join("rtl/core.sv"), "module core; endmodule\n");
        write(external.join("sentinel"), "must remain\n");
        symlink(&external, project.join("bendis_workspace/rtl")).unwrap();
        install_recording_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(
            stderr.contains("workspace-owned path is a symlink: bendis_workspace/rtl"),
            "unexpected error: {stderr}"
        );
        assert!(fs::symlink_metadata(project.join("bendis_workspace/rtl"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::read_to_string(external.join("sentinel")).unwrap(),
            "must remain\n"
        );
        assert!(!project.join("bender-invoked").exists());
    }

    #[test]
    fn update_reports_a_missing_workspace_without_a_duplicate_error_prefix() {
        let fixture = Fixture::new("missing-workspace");
        fs::create_dir_all(fixture.project()).unwrap();
        install_fake_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);

        assert!(!output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "Error: bendis_workspace directory not found\n\
             run `bendis init` first to initialize the project\n"
        );
    }

    #[test]
    fn init_creates_the_default_source_policy() {
        let fixture = Fixture::new("init-source-policy");
        let project = fixture.project();
        fs::create_dir_all(&project).unwrap();

        let output = fixture.run_bendis(&["init"]);

        assert!(
            output.status.success(),
            "init failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/source-policy.toml")).unwrap(),
            "version = 1\n\
             \n\
             [[rewrite]]\n\
             from = \"github.com/pulp-platform/\"\n\
             to = \"git@code.ihep.ac.cn:heris/heris-platform/\"\n"
        );
    }

    #[test]
    fn init_reports_a_concise_success_summary() {
        let fixture = Fixture::new("init-concise-output");
        fs::create_dir_all(fixture.project()).unwrap();

        let output = fixture.run_bendis(&["init"]);

        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            concat!(
                "Initialized bendis_workspace/\n",
                "Next: edit bendis_workspace/Bender.yml, then run `bendis update`.\n"
            )
        );
        assert!(output.stderr.is_empty());
    }

    #[test]
    fn noninteractive_init_refuses_to_reinitialize_an_existing_workspace() {
        let fixture = Fixture::new("init-existing-noninteractive");
        let project = fixture.project();
        write(project.join("bendis_workspace/Bender.yml"), "");
        write(
            project.join("bendis_workspace/user-file.txt"),
            "must remain\n",
        );
        write(
            project.join("bendis_workspace/.gitignore"),
            "custom-ignore/\n",
        );

        let output = fixture.run_bendis(&["init"]);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(
            stderr.contains(
                "bendis_workspace already exists; non-interactive reinitialization requires --force"
            ),
            "unexpected error: {stderr}"
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/user-file.txt")).unwrap(),
            "must remain\n"
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/.gitignore")).unwrap(),
            "custom-ignore/\n"
        );
        assert!(!project.join("bendis_workspace/.bender.yml").exists());
        assert!(!project.join("bendis_workspace/source-policy.toml").exists());
    }

    #[test]
    fn forced_init_fully_reinitializes_an_existing_workspace() {
        let fixture = Fixture::new("init-existing-force");
        let project = fixture.project();
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: old-root\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides:\n  old: { path: old }\n",
        );
        write(
            project.join("bendis_workspace/user-file.txt"),
            "remove me\n",
        );
        write(
            project.join("bendis_workspace/.bender/cache"),
            "remove cache\n",
        );

        let output = fixture.run_bendis(&["init", "--force"]);

        assert!(
            output.status.success(),
            "forced init failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/Bender.yml")).unwrap(),
            ""
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/.bender.yml")).unwrap(),
            ""
        );
        assert!(!project.join("bendis_workspace/user-file.txt").exists());
        assert!(!project.join("bendis_workspace/.bender").exists());
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/.gitignore")).unwrap(),
            concat!(
                "# BEGIN BENDIS MANAGED INPUTS\n",
                "/.bender/\n",
                "/.bendis/\n",
                "# END BENDIS MANAGED INPUTS\n"
            )
        );
        assert!(fs::read_dir(&project).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("bendis_workspace.bendis-backup-")
        }));
    }

    #[test]
    fn init_reports_a_crash_left_backup_without_deleting_it() {
        let fixture = Fixture::new("init-crash-backup");
        let project = fixture.project();
        let backup = project.join("bendis_workspace.bendis-backup-123-456");
        write(backup.join("recover.txt"), "recover me\n");

        let output = fixture.run_bendis(&["init", "--force"]);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(
            stderr.contains("unfinished Bendis init backup found"),
            "unexpected error: {stderr}"
        );
        assert_eq!(
            fs::read_to_string(backup.join("recover.txt")).unwrap(),
            "recover me\n"
        );
        assert!(!project.join("bendis_workspace").exists());
    }

    #[test]
    fn release_reports_version_0_6_4() {
        let output = Command::new(env!("CARGO_BIN_EXE_bendis"))
            .arg("--version")
            .output()
            .unwrap();

        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "bendis 0.6.4\n");
    }

    #[test]
    fn update_rejects_a_project_without_a_source_policy_before_starting_bender() {
        let fixture = Fixture::new("missing-source-policy");
        let project = fixture.project();
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        install_recording_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(
            stderr.contains(
                "source policy not found: bendis_workspace/source-policy.toml\n\
                 update the project repository or create the policy file"
            ),
            "unexpected error: {stderr}"
        );
        assert!(
            !project.join("bender-invoked").exists(),
            "Bender was started before source-policy validation"
        );
    }

    #[test]
    fn update_accepts_a_missing_optional_authoritative_bender_config() {
        let fixture = Fixture::new("missing-optional-bender-config");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\n",
        );
        install_fake_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);

        assert!(
            output.status.success(),
            "update failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!project.join("bendis_workspace/.bender.yml").exists());
        assert_eq!(fs::read_to_string(project.join(".bender.yml")).unwrap(), "");
    }

    #[test]
    fn update_accepts_an_empty_dependency_graph_without_a_bender_directory() {
        let fixture = Fixture::new("empty-dependency-graph");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        install_empty_graph_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);

        assert!(
            output.status.success(),
            "update failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(project.join("Bender.lock")).unwrap(),
            "packages: {}\n"
        );
        assert!(!project.join(".bender").exists());
    }

    #[test]
    fn update_recovers_an_active_checkout_with_uninitialized_submodules() {
        let fixture = Fixture::new("recover-active-submodules");
        let project = fixture.project();
        install_source_policy(&fixture);
        prepare_submodule_checkout_templates(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        install_incomplete_submodule_recovery_bender(&fixture);

        let checkouts = project.join(".bender/git/checkouts");
        fs::create_dir_all(&checkouts).unwrap();
        run_git(
            &checkouts,
            &[
                "clone",
                "-q",
                "--no-local",
                "--no-recurse-submodules",
                project.join("test-fixtures/incomplete").to_str().unwrap(),
                "hwpe-mac-engine-test",
            ],
        );
        write(
            checkouts.join("unrelated-complete/sentinel"),
            "preserve complete cache\n",
        );

        let output = fixture.run_bendis(&["update"]);

        assert!(
            output.status.success(),
            "update failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let dependency = checkouts.join("hwpe-mac-engine-test");
        let status = run_git(&dependency, &["submodule", "status", "--recursive"]);
        assert!(
            String::from_utf8_lossy(&status.stdout)
                .lines()
                .all(|line| line.starts_with(' ')),
            "submodule remained incomplete: {}",
            String::from_utf8_lossy(&status.stdout)
        );
        assert_eq!(
            fs::read_to_string(dependency.join("ips/hwpe-ctrl/core.txt")).unwrap(),
            "initialized\n"
        );
        assert_eq!(
            fs::read_to_string(checkouts.join("unrelated-complete/sentinel")).unwrap(),
            "preserve complete cache\n"
        );
    }

    #[test]
    fn update_rejects_unknown_source_policy_fields_before_starting_bender() {
        let fixture = Fixture::new("unknown-source-policy-field");
        let project = fixture.project();
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        write(
            project.join("bendis_workspace/source-policy.toml"),
            "version = 1\n\
             fallback = true\n\
             [[rewrite]]\n\
             from = \"github.com/pulp-platform/\"\n\
             to = \"git@code.ihep.ac.cn:heris/heris-platform/\"\n",
        );
        install_recording_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(
            stderr.contains("invalid source policy") && stderr.contains("unknown field `fallback`"),
            "unexpected error: {stderr}"
        );
        assert!(
            !project.join("bender-invoked").exists(),
            "Bender was started before source-policy validation"
        );
    }

    #[test]
    fn update_rejects_invalid_source_policy_declarations_before_starting_bender() {
        let invalid_policies = [
            (
                "unsupported-version",
                "version = 2\n",
                "unsupported source policy version 2; expected 1",
            ),
            (
                "missing-rewrite",
                "version = 1\n",
                "source policy must define one rewrite rule",
            ),
            (
                "non-pulp-rewrite",
                "version = 1\n\
                 [[rewrite]]\n\
                 from = \"github.com/other/\"\n\
                 to = \"git@code.ihep.ac.cn:heris/heris-platform/\"\n",
                "unsupported rewrite source: github.com/other/",
            ),
            (
                "non-ssh-rewrite",
                "version = 1\n\
                 [[rewrite]]\n\
                 from = \"github.com/pulp-platform/\"\n\
                 to = \"https://code.ihep.ac.cn/heris/heris-platform/\"\n",
                "IHEP rewrite destination must use SSH",
            ),
            (
                "duplicate-rewrite",
                "version = 1\n\
                 [[rewrite]]\n\
                 from = \"github.com/pulp-platform/\"\n\
                 to = \"git@code.ihep.ac.cn:heris/heris-platform/\"\n\
                 [[rewrite]]\n\
                 from = \"github.com/pulp-platform/\"\n\
                 to = \"git@code.ihep.ac.cn:heris/heris-platform/\"\n",
                "duplicate rewrite source: github.com/pulp-platform/",
            ),
            (
                "non-pulp-exception",
                "version = 1\n\
                 [[rewrite]]\n\
                 from = \"github.com/pulp-platform/\"\n\
                 to = \"git@code.ihep.ac.cn:heris/heris-platform/\"\n\
                 [[exception]]\n\
                 repository = \"github.com/other/core\"\n\
                 reason = \"No corresponding IHEP repository\"\n",
                "exception is outside the governed Pulp namespace",
            ),
            (
                "duplicate-exception",
                "version = 1\n\
                 [[rewrite]]\n\
                 from = \"github.com/pulp-platform/\"\n\
                 to = \"git@code.ihep.ac.cn:heris/heris-platform/\"\n\
                 [[exception]]\n\
                 repository = \"github.com/pulp-platform/core\"\n\
                 reason = \"No corresponding IHEP repository\"\n\
                 [[exception]]\n\
                 repository = \"github.com/pulp-platform/core\"\n\
                 reason = \"Still absent\"\n",
                "duplicate source exception: github.com/pulp-platform/core",
            ),
            (
                "empty-reason",
                "version = 1\n\
                 [[rewrite]]\n\
                 from = \"github.com/pulp-platform/\"\n\
                 to = \"git@code.ihep.ac.cn:heris/heris-platform/\"\n\
                 [[exception]]\n\
                 repository = \"github.com/pulp-platform/core\"\n\
                 reason = \"  \"\n",
                "source exception reason must not be empty",
            ),
        ];

        for (label, policy, expected_error) in invalid_policies {
            let fixture = Fixture::new(label);
            let project = fixture.project();
            write(
                project.join("bendis_workspace/Bender.yml"),
                "package:\n  name: root\n",
            );
            write(
                project.join("bendis_workspace/.bender.yml"),
                "overrides: {}\n",
            );
            write(project.join("bendis_workspace/source-policy.toml"), policy);
            install_recording_bender(&fixture);

            let output = fixture.run_bendis(&["update"]);
            let stderr = String::from_utf8_lossy(&output.stderr);

            assert!(!output.status.success(), "{label} was accepted");
            assert!(
                stderr.contains(expected_error),
                "unexpected error for {label}: {stderr}"
            );
            assert!(
                !project.join("bender-invoked").exists(),
                "Bender was started for invalid policy {label}"
            );
        }
    }

    #[test]
    fn update_requires_bender_0_32_1_or_newer() {
        let fixture = Fixture::new("old-bender");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        install_old_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(
            stderr.contains("Bender >=0.32.1 and <0.33.0 is required; found 0.32.0"),
            "unexpected error: {stderr}"
        );
        assert!(!project.join("bender-invoked").exists());
    }

    #[test]
    fn update_rejects_bender_0_33_before_workspace_mutation() {
        let fixture = Fixture::new("newer-schema-bender");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        let stale_candidate = project.join("bendis_workspace/.bendis/candidate-123-456");
        write(stale_candidate.join("preserve.txt"), "interrupted state\n");
        install_newer_schema_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(
            stderr.contains("Bender >=0.32.1 and <0.33.0 is required; found 0.33.0"),
            "unexpected error: {stderr}"
        );
        assert!(
            stale_candidate.join("preserve.txt").is_file(),
            "version preflight mutated interrupted workspace state"
        );
        assert!(!project.join("bender-invoked").exists());
    }

    #[test]
    fn update_rejects_conflicting_user_git_url_rewrite_before_starting_bender() {
        let fixture = Fixture::new("conflicting-git-rewrite");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        write(
            fixture.base.join("home/.gitconfig"),
            "[url \"https://github.com/\"]\n\
             \tinsteadOf = git@code.ihep.ac.cn:\n",
        );
        install_recording_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(
            stderr.contains("conflicting Git URL rewrite")
                && stderr.contains("url.https://github.com/.insteadof")
                && stderr.contains(".gitconfig"),
            "unexpected error: {stderr}"
        );
        assert!(
            !project.join("bender-invoked").exists(),
            "Bender was started before Git configuration validation"
        );
    }

    #[test]
    fn update_rejects_a_custom_bender_git_command_before_dependency_resolution() {
        let fixture = Fixture::new("custom-bender-git");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        install_custom_git_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(
            stderr.contains(
                "Bender Git command must be the interceptable basename `git`; \
                 found /opt/custom/git"
            ),
            "unexpected error: {stderr}"
        );
        assert!(
            !project.join("bender-invoked").exists(),
            "Bender dependency resolution started with a custom Git command"
        );
    }

    #[test]
    fn update_rejects_a_bender_db_dir_that_bypasses_policy_isolation() {
        let fixture = Fixture::new("custom-bender-db-dir");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        install_custom_db_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(
            stderr.contains(
                "Bender db_dir must use the isolated source-policy database; \
                 found /tmp/shared-bender-db"
            ),
            "unexpected error: {stderr}"
        );
        assert!(
            !project.join("bender-invoked").exists(),
            "Bender dependency resolution started with a shared database"
        );
    }

    #[test]
    fn git_gate_rewrites_supported_pulp_urls_to_ihep_ssh() {
        let fixture = Fixture::new("git-gate-rewrite");
        install_source_policy(&fixture);
        let gate = install_git_gate(&fixture);
        let real_git = install_recording_git(&fixture);
        let log = fixture.base.join("git-arguments");

        for source in [
            "https://github.com/pulp-platform/common_cells.git",
            "ssh://git@github.com/pulp-platform/common_cells.git",
            "git@github.com:pulp-platform/common_cells.git",
        ] {
            let output = Command::new(&gate)
                .args(["clone", source, "checkout"])
                .env("BENDIS_GIT_GATE", "1")
                .env(
                    "BENDIS_SOURCE_POLICY",
                    fixture
                        .project()
                        .join("bendis_workspace/source-policy.toml"),
                )
                .env("BENDIS_REAL_GIT", &real_git)
                .env("BENDIS_TEST_GIT_LOG", &log)
                .env("HOME", fixture.base.join("home"))
                .output()
                .unwrap();

            assert!(
                output.status.success(),
                "gate rejected {source}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                fs::read_to_string(&log).unwrap(),
                "clone\ngit@code.ihep.ac.cn:heris/heris-platform/common_cells.git\ncheckout\n"
            );
        }
    }

    #[test]
    fn git_gate_normalizes_direct_ihep_urls_to_ssh() {
        let fixture = Fixture::new("git-gate-direct-ihep");
        install_source_policy(&fixture);
        let gate = install_git_gate(&fixture);
        let real_git = install_recording_git(&fixture);
        let log = fixture.base.join("git-arguments");

        let output = Command::new(&gate)
            .args([
                "clone",
                "https://code.ihep.ac.cn/heris/heris-platform/common_cells.git",
                "checkout",
            ])
            .env("BENDIS_GIT_GATE", "1")
            .env(
                "BENDIS_SOURCE_POLICY",
                fixture
                    .project()
                    .join("bendis_workspace/source-policy.toml"),
            )
            .env("BENDIS_REAL_GIT", &real_git)
            .env("BENDIS_TEST_GIT_LOG", &log)
            .env("HOME", fixture.base.join("home"))
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "gate rejected IHEP URL: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "clone\ngit@code.ihep.ac.cn:heris/heris-platform/common_cells.git\ncheckout\n"
        );
    }

    #[test]
    fn git_gate_preserves_explicit_exceptions_and_out_of_scope_github_sources() {
        let fixture = Fixture::new("git-gate-pass-through");
        write(
            fixture
                .project()
                .join("bendis_workspace/source-policy.toml"),
            "version = 1\n\
             [[rewrite]]\n\
             from = \"github.com/pulp-platform/\"\n\
             to = \"git@code.ihep.ac.cn:heris/heris-platform/\"\n\
             [[exception]]\n\
             repository = \"github.com/pulp-platform/missing_core\"\n\
             reason = \"No corresponding IHEP repository\"\n",
        );
        let gate = install_git_gate(&fixture);
        let real_git = install_recording_git(&fixture);
        let log = fixture.base.join("git-arguments");

        for source in [
            "https://github.com/pulp-platform/missing_core.git",
            "https://github.com/lowRISC/opentitan.git",
        ] {
            let output = Command::new(&gate)
                .args(["clone", source, "checkout"])
                .env("BENDIS_GIT_GATE", "1")
                .env(
                    "BENDIS_SOURCE_POLICY",
                    fixture
                        .project()
                        .join("bendis_workspace/source-policy.toml"),
                )
                .env("BENDIS_REAL_GIT", &real_git)
                .env("BENDIS_TEST_GIT_LOG", &log)
                .env("HOME", fixture.base.join("home"))
                .output()
                .unwrap();

            assert!(
                output.status.success(),
                "gate rejected {source}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                fs::read_to_string(&log).unwrap(),
                format!("clone\n{source}\ncheckout\n")
            );
        }
    }

    #[test]
    fn git_gate_forces_pure_ssh_for_ihep_lfs_transfers() {
        let fixture = Fixture::new("git-gate-lfs");
        install_source_policy(&fixture);
        install_fake_git_lfs(&fixture, "3.7.1");
        let gate = install_git_gate(&fixture);
        let real_git = install_lfs_recording_git(&fixture);
        let log = fixture.base.join("git-arguments");

        let output = Command::new(&gate)
            .args(["lfs", "pull"])
            .current_dir(fixture.project())
            .env("PATH", fixture_path(&fixture))
            .env("BENDIS_GIT_GATE", "1")
            .env(
                "BENDIS_SOURCE_POLICY",
                fixture
                    .project()
                    .join("bendis_workspace/source-policy.toml"),
            )
            .env("BENDIS_REAL_GIT", &real_git)
            .env("BENDIS_TEST_GIT_LOG", &log)
            .env("HOME", fixture.base.join("home"))
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "gate rejected LFS: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "-c\nlfs.sshtransfer=always\nlfs\npull\n"
        );
    }

    #[test]
    fn git_gate_resolves_relative_submodules_against_the_logical_parent_source() {
        let fixture = Fixture::new("git-gate-relative-submodule");
        install_source_policy(&fixture);
        let checkout = fixture.project().join("checkout");
        let gitmodules = "[submodule \"common_cells\"]\n\
                          \tpath = common_cells\n\
                          \turl = ../common_cells.git\n";
        write(checkout.join(".gitmodules"), gitmodules);
        let parent_db = fixture.base.join("policy-db/fpnew.git");
        fs::create_dir_all(&parent_db).unwrap();
        let gate = install_git_gate(&fixture);
        let real_git = install_submodule_recording_git(&fixture);
        let log = fixture.base.join("git-arguments");

        let output = Command::new(&gate)
            .args(["submodule", "update", "--init", "--recursive"])
            .current_dir(&checkout)
            .env("BENDIS_GIT_GATE", "1")
            .env(
                "BENDIS_SOURCE_POLICY",
                fixture
                    .project()
                    .join("bendis_workspace/source-policy.toml"),
            )
            .env("BENDIS_REAL_GIT", &real_git)
            .env("BENDIS_TEST_PARENT_DB", &parent_db)
            .env("BENDIS_TEST_GIT_LOG", &log)
            .env("HOME", fixture.base.join("home"))
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "gate rejected submodule: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "-c\n\
             submodule.common_cells.url=git@code.ihep.ac.cn:heris/heris-platform/common_cells.git\n\
             submodule\nupdate\n--init\n--recursive\n"
        );
        assert_eq!(
            fs::read_to_string(checkout.join(".gitmodules")).unwrap(),
            gitmodules
        );
    }

    #[test]
    fn git_gate_applies_submodule_urls_while_checking_status() {
        let fixture = Fixture::new("git-gate-submodule-status");
        install_source_policy(&fixture);
        let checkout = fixture.project().join("checkout");
        let gitmodules = "[submodule \"common_cells\"]\n\
                          \tpath = common_cells\n\
                          \turl = ../common_cells.git\n";
        write(checkout.join(".gitmodules"), gitmodules);
        let parent_db = fixture.base.join("policy-db/fpnew.git");
        fs::create_dir_all(&parent_db).unwrap();
        let gate = install_git_gate(&fixture);
        let real_git = install_submodule_recording_git(&fixture);
        let log = fixture.base.join("git-arguments");

        let output = Command::new(&gate)
            .args(["submodule", "status", "--recursive"])
            .current_dir(&checkout)
            .env("BENDIS_GIT_GATE", "1")
            .env(
                "BENDIS_SOURCE_POLICY",
                fixture
                    .project()
                    .join("bendis_workspace/source-policy.toml"),
            )
            .env("BENDIS_REAL_GIT", &real_git)
            .env("BENDIS_TEST_PARENT_DB", &parent_db)
            .env("BENDIS_TEST_GIT_LOG", &log)
            .env("HOME", fixture.base.join("home"))
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "gate rejected submodule status: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "-c\n\
             submodule.common_cells.url=git@code.ihep.ac.cn:heris/heris-platform/common_cells.git\n\
             submodule\nstatus\n--recursive\n"
        );
    }

    #[test]
    fn git_gate_protects_existing_submodule_remotes_with_a_temporary_rewrite() {
        let fixture = Fixture::new("git-gate-existing-submodule-origin");
        install_source_policy(&fixture);
        let checkout = fixture.project().join("checkout");
        write(
            checkout.join(".gitmodules"),
            "[submodule \"common_cells\"]\n\
             \tpath = common_cells\n\
             \turl = https://github.com/pulp-platform/common_cells.git\n",
        );
        let gate = install_git_gate(&fixture);
        let real_git = install_absolute_submodule_recording_git(&fixture);
        let log = fixture.base.join("git-arguments");

        let output = Command::new(&gate)
            .args(["submodule", "update", "--init", "--recursive"])
            .current_dir(&checkout)
            .env("BENDIS_GIT_GATE", "1")
            .env(
                "BENDIS_SOURCE_POLICY",
                fixture
                    .project()
                    .join("bendis_workspace/source-policy.toml"),
            )
            .env("BENDIS_REAL_GIT", &real_git)
            .env("BENDIS_TEST_GIT_LOG", &log)
            .env("HOME", fixture.base.join("home"))
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "gate rejected submodule update: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "-c\n\
             submodule.common_cells.url=git@code.ihep.ac.cn:heris/heris-platform/common_cells.git\n\
             -c\n\
             url.git@code.ihep.ac.cn:heris/heris-platform/common_cells.git.insteadOf=https://github.com/pulp-platform/common_cells.git\n\
             submodule\nupdate\n--init\n--recursive\n"
        );
    }

    #[test]
    fn update_rejects_an_lfs_dependency_when_git_lfs_is_too_old() {
        let fixture = Fixture::new("old-git-lfs");
        let project = fixture.project();
        install_source_policy(&fixture);
        install_fake_git_lfs(&fixture, "3.4.0");
        install_lfs_dependency_bender(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );

        let output = fixture.run_bendis(&["update"]);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(
            stderr.contains(
                "Git LFS 3.5.1 or newer is required for selected dependencies; found 3.4.0"
            ) && stderr.contains("install or upgrade Git LFS")
                && stderr.contains("git lfs install"),
            "unexpected error: {stderr}"
        );
        assert!(
            !project.join("Bender.yml").exists(),
            "active dependency files were committed before Git LFS validation"
        );
    }

    #[test]
    fn successful_update_prints_a_concise_source_policy_summary() {
        let fixture = Fixture::new("source-policy-summary");
        let project = fixture.project();
        write(
            project.join("bendis_workspace/source-policy.toml"),
            "version = 1\n\
             [[rewrite]]\n\
             from = \"github.com/pulp-platform/\"\n\
             to = \"git@code.ihep.ac.cn:heris/heris-platform/\"\n\
             [[exception]]\n\
             repository = \"github.com/pulp-platform/missing_core\"\n\
             reason = \"No corresponding IHEP repository\"\n",
        );
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        install_summary_git(&fixture);
        install_summary_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);
        let stdout = String::from_utf8_lossy(&output.stdout);

        assert!(
            output.status.success(),
            "update failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.contains("Source policy: 2 IHEP, 1 GitHub exception, 2 outside scope"),
            "missing summary: {stdout}"
        );
        assert!(stdout.contains("GitHub exception: github.com/pulp-platform/missing_core"));
        assert!(stdout.contains("Outside scope: github.com/lowRISC/opentitan"));
        assert!(stdout.contains("Outside scope: github.com/altmany/export_fig"));
        assert!(!stdout.contains("IHEP: github.com/pulp-platform/common_cells"));
    }

    #[test]
    fn candidate_checkout_contains_project_local_source_directories() {
        let fixture = Fixture::new("candidate-local-sources");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            concat!(
                "package:\n",
                "  name: root\n",
                "sources:\n",
                "  - rtl/includes/core.sv\n",
                "  - wrap/top.sv\n"
            ),
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        write(
            project.join("rtl/includes/core.sv"),
            "module core; endmodule\n",
        );
        write(project.join("wrap/top.sv"), "module top; endmodule\n");
        install_local_source_checking_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);
        let stdout = String::from_utf8_lossy(&output.stdout);

        assert!(
            output.status.success(),
            "candidate checkout failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/rtl/includes/core.sv")).unwrap(),
            "module core; endmodule\n"
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/wrap/top.sv")).unwrap(),
            "module top; endmodule\n"
        );
        assert!(
            stdout.contains("Project-local inputs: rtl/, wrap/"),
            "missing deterministic input summary: {stdout}"
        );
        assert!(!project.join("bendis_workspace/hw").exists());
        assert!(!project.join("bendis_workspace/target").exists());
    }

    #[test]
    fn update_mirrors_ordinary_permissions_and_excludes_tool_metadata() {
        let fixture = Fixture::new("mirror-permissions");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\nsources:\n  - rtl/core.sv\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        write(project.join("rtl/core.sv"), "module core; endmodule\n");
        write(project.join("rtl/scripts/tool.sh"), "#!/bin/sh\n");
        write(project.join("rtl/.git/secret"), "git metadata\n");
        write(project.join("rtl/.bender/cache"), "bender metadata\n");
        write(project.join("rtl/.bendis/state"), "bendis metadata\n");
        fs::set_permissions(project.join("rtl"), fs::Permissions::from_mode(0o1750)).unwrap();
        fs::set_permissions(
            project.join("rtl/scripts"),
            fs::Permissions::from_mode(0o2751),
        )
        .unwrap();
        fs::set_permissions(
            project.join("rtl/scripts/tool.sh"),
            fs::Permissions::from_mode(0o4751),
        )
        .unwrap();
        install_fake_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);

        assert!(
            output.status.success(),
            "update failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mirror = project.join("bendis_workspace/rtl");
        assert_eq!(
            fs::metadata(&mirror).unwrap().permissions().mode() & 0o7777,
            0o750
        );
        assert_eq!(
            fs::metadata(mirror.join("scripts"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o751
        );
        assert_eq!(
            fs::metadata(mirror.join("scripts/tool.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o751
        );
        assert!(!mirror.join(".git").exists());
        assert!(!mirror.join(".bender").exists());
        assert!(!mirror.join(".bendis").exists());
    }

    #[test]
    fn update_manages_only_the_workspace_gitignore_block() {
        let fixture = Fixture::new("managed-workspace-ignore");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\nsources:\n  - rtl/core.sv\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        write(project.join("rtl/core.sv"), "module core; endmodule\n");
        write(project.join("bendis_workspace/.gitignore"), "user-cache/\n");
        let root_ignore = "rtl/\nkeep-root-rule\n";
        write(project.join(".gitignore"), root_ignore);
        install_fake_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);

        assert!(
            output.status.success(),
            "update failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(project.join(".gitignore")).unwrap(),
            root_ignore
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/.gitignore")).unwrap(),
            concat!(
                "user-cache/\n",
                "\n",
                "# BEGIN BENDIS MANAGED INPUTS\n",
                "/.bender/\n",
                "/.bendis/\n",
                "/rtl/\n",
                "# END BENDIS MANAGED INPUTS\n"
            )
        );
    }

    #[test]
    fn update_rejects_malformed_managed_ignore_blocks_before_mutation() {
        for (label, content) in [
            ("partial", "# BEGIN BENDIS MANAGED INPUTS\n/.bender/\n"),
            (
                "reversed",
                "# END BENDIS MANAGED INPUTS\n# BEGIN BENDIS MANAGED INPUTS\n",
            ),
            (
                "duplicate",
                concat!(
                    "# BEGIN BENDIS MANAGED INPUTS\n",
                    "# END BENDIS MANAGED INPUTS\n",
                    "# BEGIN BENDIS MANAGED INPUTS\n",
                    "# END BENDIS MANAGED INPUTS\n"
                ),
            ),
        ] {
            let fixture = Fixture::new(label);
            let project = fixture.project();
            install_source_policy(&fixture);
            write(
                project.join("bendis_workspace/Bender.yml"),
                "package:\n  name: root\n",
            );
            write(
                project.join("bendis_workspace/.bender.yml"),
                "overrides: {}\n",
            );
            write(project.join("bendis_workspace/.gitignore"), content);
            install_recording_bender(&fixture);

            let output = fixture.run_bendis(&["update"]);
            let stderr = String::from_utf8_lossy(&output.stderr);

            assert!(!output.status.success(), "{label} block was accepted");
            assert!(
                stderr.contains("malformed Bendis managed block"),
                "unexpected {label} error: {stderr}"
            );
            assert_eq!(
                fs::read_to_string(project.join("bendis_workspace/.gitignore")).unwrap(),
                content
            );
            assert!(!project.join("bender-invoked").exists());
            assert!(!project.join("bendis_workspace/.bendis").exists());
        }
    }

    #[test]
    fn empty_input_update_removes_legacy_defaults_and_keeps_the_managed_block() {
        let fixture = Fixture::new("empty-active-input-set");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        write(
            project.join("bendis_workspace/.gitignore"),
            concat!(
                "# BEGIN BENDIS MANAGED INPUTS\n",
                "/.bender/\n",
                "/.bendis/\n",
                "/hw/\n",
                "/target/\n",
                "# END BENDIS MANAGED INPUTS\n"
            ),
        );
        write(project.join("bendis_workspace/hw/stale"), "old\n");
        write(project.join("bendis_workspace/target/stale"), "old\n");
        write(
            fixture.base.join("config/bendis/config.toml"),
            concat!(
                "silent_mode = 1\n",
                "storage_saving_mode = 0\n",
                "gitignore_check = 0\n",
                "first_run = 0\n",
                "version = \"0.6.2\"\n"
            ),
        );
        install_fake_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);
        let stdout = String::from_utf8_lossy(&output.stdout);

        assert!(
            output.status.success(),
            "update failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(stdout.contains("Project-local inputs: (none)"));
        assert!(!project.join("bendis_workspace/hw").exists());
        assert!(!project.join("bendis_workspace/target").exists());
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/.gitignore")).unwrap(),
            concat!(
                "# BEGIN BENDIS MANAGED INPUTS\n",
                "/.bender/\n",
                "/.bendis/\n",
                "# END BENDIS MANAGED INPUTS\n"
            )
        );
    }

    #[test]
    fn update_removes_only_previously_owned_stale_mirrors() {
        let fixture = Fixture::new("stale-owned-mirror");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\nsources:\n  - rtl/core.sv\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        write(project.join("rtl/core.sv"), "module core; endmodule\n");
        write(
            project.join("bendis_workspace/.gitignore"),
            concat!(
                "keep-user-rule/\n",
                "\n",
                "# BEGIN BENDIS MANAGED INPUTS\n",
                "/.bender/\n",
                "/.bendis/\n",
                "/old/\n",
                "# END BENDIS MANAGED INPUTS\n"
            ),
        );
        write(
            project.join("bendis_workspace/old/stale.sv"),
            "owned stale mirror\n",
        );
        write(
            project.join("bendis_workspace/unknown/preserve.txt"),
            "user data\n",
        );
        install_fake_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(output.status.success(), "update failed: {stderr}");
        assert!(!project.join("bendis_workspace/old").exists());
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/unknown/preserve.txt")).unwrap(),
            "user data\n"
        );
        assert!(
            stderr.contains("Preserved unknown workspace entry: unknown/"),
            "missing unknown-entry report: {stderr}"
        );
        let ignore = fs::read_to_string(project.join("bendis_workspace/.gitignore")).unwrap();
        assert!(ignore.contains("keep-user-rule/"));
        assert!(ignore.contains("/rtl/"));
        assert!(!ignore.contains("/old/"));
        assert!(!ignore.contains("/unknown/"));
    }

    #[test]
    fn update_conservatively_migrates_the_legacy_workspace_ignore() {
        let fixture = Fixture::new("legacy-workspace-ignore");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\nsources:\n  - rtl/core.sv\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        write(project.join("rtl/core.sv"), "module core; endmodule\n");
        write(
            project.join("bendis_workspace/.gitignore"),
            concat!(
                "# Auto-managed by bendis\n",
                "# WARNING: Do not remove the entries below, they are required for proper git tracking\n",
                "# You can add your own entries after this section\n",
                "\n",
                ".bender/\n",
                ".bendis/\n",
                "hw/\n",
                "target/\n",
                "custom-user-rule/\n"
            ),
        );
        write(project.join("bendis_workspace/hw/stale.sv"), "old hw\n");
        write(
            project.join("bendis_workspace/target/stale.sv"),
            "old target\n",
        );
        write(
            project.join("bendis_workspace/custom-user-rule/preserve.txt"),
            "user data\n",
        );
        install_fake_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(output.status.success(), "update failed: {stderr}");
        assert!(!project.join("bendis_workspace/hw").exists());
        assert!(!project.join("bendis_workspace/target").exists());
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/custom-user-rule/preserve.txt"))
                .unwrap(),
            "user data\n"
        );
        assert!(
            stderr.contains("Preserved ambiguous legacy .gitignore rule: custom-user-rule/"),
            "missing migration warning: {stderr}"
        );
        let ignore = fs::read_to_string(project.join("bendis_workspace/.gitignore")).unwrap();
        assert!(
            ignore.starts_with("custom-user-rule/\n\n"),
            "ignore: {ignore}"
        );
        assert!(ignore.contains("/rtl/"));
        assert!(!ignore.contains("Auto-managed by bendis"));
        assert!(!ignore.contains("\nhw/"));
        assert!(!ignore.contains("\ntarget/"));
    }

    #[test]
    fn update_runs_bender_through_the_git_gate_and_an_isolated_database() {
        let fixture = Fixture::new("update-git-gate");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\n\
             dependencies:\n\
               common_cells: { git: \"https://github.com/pulp-platform/common_cells.git\", version: 1.0 }\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        install_path_recording_git(&fixture);
        install_policy_exercising_bender(&fixture);
        let git_log = fixture.base.join("git-arguments");

        let output = Command::new(env!("CARGO_BIN_EXE_bendis"))
            .arg("update")
            .current_dir(&project)
            .env("PATH", fixture_path(&fixture))
            .env("HOME", fixture.base.join("home"))
            .env("XDG_CONFIG_HOME", fixture.base.join("config"))
            .env("BENDIS_TEST_GIT_LOG", &git_log)
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "update failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(&git_log).unwrap(),
            "clone\ngit@code.ihep.ac.cn:heris/heris-platform/common_cells.git\ncheckout\n"
        );
        let database = fs::read_to_string(project.join("bender-db-dir")).unwrap();
        assert!(
            database.contains("bendis_workspace/.bender/policy-db/"),
            "unexpected database path: {database}"
        );
    }

    #[test]
    fn successful_update_canonicalizes_only_the_active_dependency_artifacts() {
        let fixture = Fixture::new("canonical-active-artifacts");
        let project = fixture.project();
        install_source_policy(&fixture);
        let workspace_manifest = "package:\n  name: root\n\
                                  dependencies:\n\
                                    common_cells: { git: \"https://github.com/pulp-platform/common_cells.git\", version: 1.0 }\n\
                                  remotes:\n\
                                    pulp: \"https://github.com/pulp-platform/{package}.git\"\n\
                                  vendor_package:\n\
                                    upstream: \"https://github.com/pulp-platform/common_cells.git\"\n";
        write(
            project.join("bendis_workspace/Bender.yml"),
            workspace_manifest,
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        install_path_recording_git(&fixture);
        install_policy_exercising_bender(&fixture);
        let git_log = fixture.base.join("git-arguments");

        let output = Command::new(env!("CARGO_BIN_EXE_bendis"))
            .arg("update")
            .current_dir(&project)
            .env("PATH", fixture_path(&fixture))
            .env("HOME", fixture.base.join("home"))
            .env("XDG_CONFIG_HOME", fixture.base.join("config"))
            .env("BENDIS_TEST_GIT_LOG", git_log)
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "update failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        for name in ["Bender.yml", ".bender.yml", "Bender.lock"] {
            let active = fs::read_to_string(project.join(name)).unwrap();
            assert!(
                !active.contains("github.com/pulp-platform"),
                "{name} retained a governed GitHub source:\n{active}"
            );
            assert!(
                active.contains("git@code.ihep.ac.cn:heris/heris-platform/"),
                "{name} did not persist an IHEP SSH source:\n{active}"
            );
        }
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/Bender.yml")).unwrap(),
            workspace_manifest
        );
        assert!(
            fs::read_to_string(project.join("bendis_workspace/Bender.lock"))
                .unwrap()
                .contains("https://github.com/pulp-platform/common_cells.git")
        );
    }

    #[test]
    fn update_does_not_use_an_exception_when_ihep_is_unavailable() {
        let fixture = Fixture::new("ihep-unavailable");
        let project = fixture.project();
        let policy = "version = 1\n\
                      [[rewrite]]\n\
                      from = \"github.com/pulp-platform/\"\n\
                      to = \"git@code.ihep.ac.cn:heris/heris-platform/\"\n\
                      [[exception]]\n\
                      repository = \"github.com/pulp-platform/missing_core\"\n\
                      reason = \"No corresponding IHEP repository\"\n";
        write(project.join("bendis_workspace/source-policy.toml"), policy);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        install_recording_bender(&fixture);
        install_unavailable_ihep_git(&fixture);

        let output = fixture.run_bendis(&["update"]);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(
            stderr.contains(
                "unable to verify IHEP mirror for \
                 github.com/pulp-platform/missing_core"
            ) && stderr.contains("Operation timed out"),
            "unexpected error: {stderr}"
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/source-policy.toml")).unwrap(),
            policy
        );
        assert!(!project.join("bender-invoked").exists());
    }

    #[test]
    fn update_uses_an_explicit_exception_only_when_the_ihep_repository_is_absent() {
        let fixture = Fixture::new("ihep-repository-absent");
        let project = fixture.project();
        let policy = "version = 1\n\
                      [[rewrite]]\n\
                      from = \"github.com/pulp-platform/\"\n\
                      to = \"git@code.ihep.ac.cn:heris/heris-platform/\"\n\
                      [[exception]]\n\
                      repository = \"github.com/pulp-platform/missing_core\"\n\
                      reason = \"No corresponding IHEP repository\"\n";
        write(project.join("bendis_workspace/source-policy.toml"), policy);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\n\
             dependencies:\n\
               missing_core: { git: \"https://github.com/pulp-platform/missing_core.git\", version: 1.0 }\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        install_absent_ihep_git(&fixture);
        install_exception_exercising_bender(&fixture);
        let git_log = fixture.base.join("git-arguments");

        let output = Command::new(env!("CARGO_BIN_EXE_bendis"))
            .arg("update")
            .current_dir(&project)
            .env("PATH", fixture_path(&fixture))
            .env("HOME", fixture.base.join("home"))
            .env("XDG_CONFIG_HOME", fixture.base.join("config"))
            .env("BENDIS_TEST_GIT_LOG", &git_log)
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "update failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(&git_log).unwrap(),
            "clone\nhttps://github.com/pulp-platform/missing_core.git\ncheckout\n"
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/source-policy.toml")).unwrap(),
            policy
        );
    }

    #[test]
    fn update_retires_an_exception_when_the_ihep_repository_appears() {
        let fixture = Fixture::new("ihep-repository-available");
        let project = fixture.project();
        write(
            project.join("bendis_workspace/source-policy.toml"),
            "version = 1\n\
             [[rewrite]]\n\
             from = \"github.com/pulp-platform/\"\n\
             to = \"git@code.ihep.ac.cn:heris/heris-platform/\"\n\
             [[exception]]\n\
             repository = \"github.com/pulp-platform/missing_core\"\n\
             reason = \"No corresponding IHEP repository\"\n",
        );
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\n\
             dependencies:\n\
               missing_core: { git: \"https://github.com/pulp-platform/missing_core.git\", version: 1.0 }\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        install_available_ihep_git(&fixture);
        install_exception_exercising_bender(&fixture);
        let git_log = fixture.base.join("git-arguments");

        let output = Command::new(env!("CARGO_BIN_EXE_bendis"))
            .arg("update")
            .current_dir(&project)
            .env("PATH", fixture_path(&fixture))
            .env("HOME", fixture.base.join("home"))
            .env("XDG_CONFIG_HOME", fixture.base.join("config"))
            .env("BENDIS_TEST_GIT_LOG", &git_log)
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "update failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(&git_log).unwrap(),
            "clone\ngit@code.ihep.ac.cn:heris/heris-platform/missing_core.git\ncheckout\n"
        );
        let updated_policy =
            fs::read_to_string(project.join("bendis_workspace/source-policy.toml")).unwrap();
        assert!(!updated_policy.contains("[[exception]]"));
        assert!(!updated_policy.contains("missing_core"));
    }

    #[test]
    fn successful_update_replaces_top_level_files_without_mutating_hard_links() {
        let fixture = Fixture::new("top-level-hard-links");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: authoritative-root\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        let external_bender = fixture.base.join("external-Bender.yml");
        let external_lock = fixture.base.join("external-Bender.lock");
        write(&external_bender, "package:\n  name: external-root\n");
        write(&external_lock, "packages:\n  external: {}\n");
        fs::hard_link(&external_bender, project.join("Bender.yml")).unwrap();
        fs::hard_link(&external_lock, project.join("bendis_workspace/Bender.lock")).unwrap();
        install_fake_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);

        assert!(
            output.status.success(),
            "update failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(&external_bender).unwrap(),
            "package:\n  name: external-root\n"
        );
        assert_eq!(
            fs::read_to_string(&external_lock).unwrap(),
            "packages:\n  external: {}\n"
        );
        assert_eq!(
            fs::read_to_string(project.join("Bender.yml")).unwrap(),
            "package:\n  name: authoritative-root\n"
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/Bender.lock")).unwrap(),
            "packages: {}\n"
        );
    }

    #[test]
    fn failed_update_restores_every_tracked_dependency_configuration_file() {
        let fixture = Fixture::new("candidate-rollback");
        let project = fixture.project();
        let root_bender = "package:\n  name: active-root\n";
        let root_overrides = "overrides:\n  active: { path: \"hw/active\" }\n";
        let root_lock = "packages:\n  active: {}\n";
        let workspace_bender = "package:\n  name: candidate-root\nsources:\n  - rtl/core.sv\n";
        let workspace_overrides = "overrides: {}\n";
        let workspace_lock = "packages:\n  previous: {}\n";
        install_source_policy(&fixture);
        let policy =
            fs::read_to_string(project.join("bendis_workspace/source-policy.toml")).unwrap();
        write(project.join("Bender.yml"), root_bender);
        write(project.join(".bender.yml"), root_overrides);
        write(project.join("Bender.lock"), root_lock);
        write(
            project.join("bendis_workspace/Bender.yml"),
            workspace_bender,
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            workspace_overrides,
        );
        write(project.join("bendis_workspace/Bender.lock"), workspace_lock);
        write(project.join("rtl/core.sv"), "new project input\n");
        write(
            project.join("bendis_workspace/rtl/old.sv"),
            "previous mirror\n",
        );
        install_failing_candidate_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);

        assert!(!output.status.success());
        assert_eq!(
            fs::read_to_string(project.join("Bender.yml")).unwrap(),
            root_bender
        );
        assert_eq!(
            fs::read_to_string(project.join(".bender.yml")).unwrap(),
            root_overrides
        );
        assert_eq!(
            fs::read_to_string(project.join("Bender.lock")).unwrap(),
            root_lock
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/Bender.lock")).unwrap(),
            workspace_lock
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/source-policy.toml")).unwrap(),
            policy
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/rtl/old.sv")).unwrap(),
            "previous mirror\n"
        );
        assert!(!project.join("bendis_workspace/rtl/core.sv").exists());
    }

    #[test]
    fn concurrent_update_is_rejected_by_the_project_update_lock() {
        let fixture = Fixture::new("concurrent-update");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        install_blocking_bender(&fixture);

        let first_stdout = File::create(fixture.base.join("first.stdout")).unwrap();
        let first_stderr = File::create(fixture.base.join("first.stderr")).unwrap();
        let mut first = Command::new(env!("CARGO_BIN_EXE_bendis"))
            .arg("update")
            .current_dir(&project)
            .env("PATH", fixture_path(&fixture))
            .env("HOME", fixture.base.join("home"))
            .env("XDG_CONFIG_HOME", fixture.base.join("config"))
            .stdout(Stdio::from(first_stdout))
            .stderr(Stdio::from(first_stderr))
            .spawn()
            .unwrap();

        let started = Instant::now();
        while !project.join("bender-started").exists() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "first update did not reach Bender"
            );
            thread::sleep(Duration::from_millis(20));
        }

        let second = fixture.run_bendis_with_timeout(&["update"], Duration::from_millis(750));
        write(project.join("release-bender"), "\n");
        let first_status = first.wait().unwrap();

        assert!(first_status.success());
        assert!(!second.timed_out, "second update waited instead of failing");
        assert!(!second.status.success());
        assert!(
            second
                .stderr
                .contains("another Bendis update is already running for this project"),
            "unexpected error: {}",
            second.stderr
        );
    }

    #[test]
    fn update_rejects_project_local_input_changes_before_mirror_activation() {
        let fixture = Fixture::new("concurrent-project-input");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\nsources:\n  - rtl/core.sv\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        write(project.join("rtl/core.sv"), "initial project input\n");
        write(
            project.join("bendis_workspace/rtl/old.sv"),
            "previous mirror\n",
        );
        install_input_mutating_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(
            stderr.contains("project-local input changed during update: rtl"),
            "unexpected error: {stderr}"
        );
        assert_eq!(
            fs::read_to_string(project.join("rtl/core.sv")).unwrap(),
            "changed during dependency resolution\n"
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/rtl/old.sv")).unwrap(),
            "previous mirror\n"
        );
        assert!(!project.join("bendis_workspace/rtl/core.sv").exists());
    }

    #[test]
    fn failed_mirror_activation_preserves_the_previous_workspace_input() {
        let fixture = Fixture::new("mirror-activation-failure");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\nsources:\n  - rtl/core.sv\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        write(project.join("rtl/core.sv"), "new project input\n");
        write(
            project.join("bendis_workspace/rtl/old.sv"),
            "previous mirror\n",
        );
        install_activation_blocking_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);
        let mut permissions = fs::metadata(project.join("bendis_workspace"))
            .unwrap()
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(project.join("bendis_workspace"), permissions).unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(
            stderr.contains("Failed to activate Workspace Input Mirror rtl"),
            "unexpected error: {stderr}"
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/rtl/old.sv")).unwrap(),
            "previous mirror\n"
        );
        assert!(!project.join("bendis_workspace/rtl/core.sv").exists());
    }

    #[test]
    fn next_update_recovers_tracked_configuration_and_removes_stale_candidate_after_sigint() {
        let fixture = Fixture::new("sigint-recovery");
        let project = fixture.project();
        let root_bender = "package:\n  name: active-root\n";
        let root_overrides = "overrides:\n  active: { path: \"hw/active\" }\n";
        let root_lock = "packages:\n  active: {}\n";
        let workspace_lock = "packages:\n  previous: {}\n";
        install_source_policy(&fixture);
        let policy =
            fs::read_to_string(project.join("bendis_workspace/source-policy.toml")).unwrap();
        write(project.join("Bender.yml"), root_bender);
        write(project.join(".bender.yml"), root_overrides);
        write(project.join("Bender.lock"), root_lock);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: candidate-root\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        write(project.join("bendis_workspace/Bender.lock"), workspace_lock);
        install_interruptible_bender(&fixture);

        let interrupted_stderr_path = fixture.base.join("interrupted.stderr");
        let interrupted_stderr = File::create(&interrupted_stderr_path).unwrap();
        let mut interrupted = Command::new(env!("CARGO_BIN_EXE_bendis"))
            .arg("update")
            .current_dir(&project)
            .env("PATH", fixture_path(&fixture))
            .env("HOME", fixture.base.join("home"))
            .env("XDG_CONFIG_HOME", fixture.base.join("config"))
            .stdout(Stdio::null())
            .stderr(Stdio::from(interrupted_stderr))
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !project.join("bender-started").exists() {
            if let Some(status) = interrupted.try_wait().unwrap() {
                panic!(
                    "update exited before reaching Bender ({status}): {}",
                    fs::read_to_string(&interrupted_stderr_path).unwrap()
                );
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "update did not reach the interruptible Bender"
            );
            thread::sleep(Duration::from_millis(20));
        }

        Command::new("/bin/kill")
            .args(["-INT", &interrupted.id().to_string()])
            .status()
            .unwrap();
        let interrupted_status = interrupted.wait().unwrap();
        let bender_pid = fs::read_to_string(project.join("bender-pid")).unwrap();
        let _ = Command::new("/bin/kill")
            .args(["-TERM", bender_pid.trim()])
            .status();
        assert!(!interrupted_status.success());
        let state_dir = project.join("bendis_workspace/.bendis");
        let candidates_after_interrupt: Vec<_> = fs::read_dir(&state_dir)
            .unwrap()
            .filter_map(|entry| {
                let entry = entry.ok()?;
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("candidate-")
                    .then_some(entry.path())
            })
            .collect();
        assert_eq!(
            candidates_after_interrupt.len(),
            1,
            "SIGINT did not leave the candidate needed by this recovery test"
        );

        install_failing_candidate_bender(&fixture);
        let recovery = fixture.run_bendis(&["update"]);
        let recovery_stdout = String::from_utf8_lossy(&recovery.stdout);

        assert!(!recovery.status.success());
        assert!(
            recovery_stdout.contains("Recovered files from an interrupted update\n"),
            "unexpected recovery output: {recovery_stdout}"
        );
        assert!(
            recovery_stdout.contains("Removed 1 incomplete update workspace\n"),
            "unexpected recovery output: {recovery_stdout}"
        );
        assert!(!recovery_stdout.contains("transaction"));
        assert!(!recovery_stdout.contains("candidate"));
        assert_eq!(
            fs::read_to_string(project.join("Bender.yml")).unwrap(),
            root_bender
        );
        assert_eq!(
            fs::read_to_string(project.join(".bender.yml")).unwrap(),
            root_overrides
        );
        assert_eq!(
            fs::read_to_string(project.join("Bender.lock")).unwrap(),
            root_lock
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/Bender.lock")).unwrap(),
            workspace_lock
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/source-policy.toml")).unwrap(),
            policy
        );
        assert!(!project
            .join("bendis_workspace/.bendis/transaction.json")
            .exists());
        assert!(
            fs::read_dir(&state_dir).unwrap().all(|entry| {
                let name = entry.unwrap().file_name();
                let name = name.to_string_lossy();
                !name.starts_with("candidate-")
                    && !name.starts_with("mirror-stage-")
                    && !name.starts_with("mirror-backup-")
            }),
            "the next update retained interrupted candidate or mirror state"
        );
    }

    #[test]
    fn next_update_finishes_a_committed_transaction_without_rolling_it_back() {
        let fixture = Fixture::new("committed-transaction-recovery");
        let project = fixture.project();
        let committed_bender = "package:\n  name: committed-root\n";
        let committed_mirror = "committed mirror\n";
        install_source_policy(&fixture);
        write(project.join("Bender.yml"), committed_bender);
        write(project.join(".bender.yml"), "overrides: {}\n");
        write(project.join("Bender.lock"), "packages: {}\n");
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: candidate-root\nsources:\n  - rtl/core.sv\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        write(
            project.join("bendis_workspace/Bender.lock"),
            "packages: {}\n",
        );
        write(project.join("rtl/core.sv"), "project input\n");
        write(
            project.join("bendis_workspace/rtl/core.sv"),
            committed_mirror,
        );

        let state = project.join("bendis_workspace/.bendis");
        write(
            state.join("transaction.json"),
            "{\"files\":[{\"path\":\"Bender.yml\",\"existed\":true,\"backup\":\"0.backup\"}]}\n",
        );
        write(
            state.join("transaction-backups/0.backup"),
            "package:\n  name: rolled-back-root\n",
        );
        write(
            state.join("mirror-transaction.json"),
            "{\n  \"staging\": \"mirror-stage-123-456\",\n  \"backup\": \"mirror-backup-123-456\",\n  \"entries\": [{\"path\": \"rtl\", \"had_previous\": true, \"activate_new\": true}]\n}\n",
        );
        write(
            state.join("mirror-backup-123-456/rtl/core.sv"),
            "rolled-back mirror\n",
        );
        fs::create_dir_all(state.join("mirror-stage-123-456")).unwrap();
        write(state.join("transaction-committed"), "\n");
        install_failing_candidate_bender(&fixture);

        let output = fixture.run_bendis(&["update"]);
        let stdout = String::from_utf8_lossy(&output.stdout);

        assert!(!output.status.success());
        assert!(
            stdout.contains("Completed cleanup from a previous update\n"),
            "unexpected recovery output: {stdout}"
        );
        assert!(!stdout.contains("transaction"));
        assert_eq!(
            fs::read_to_string(project.join("Bender.yml")).unwrap(),
            committed_bender
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/rtl/core.sv")).unwrap(),
            committed_mirror
        );
        assert!(!state.join("transaction-committed").exists());
        assert!(!state.join("transaction-backups").exists());
        assert!(!state.join("mirror-backup-123-456").exists());
        assert!(!state.join("mirror-stage-123-456").exists());
    }

    #[test]
    fn update_does_not_overwrite_a_tracked_input_changed_during_resolution() {
        let fixture = Fixture::new("tracked-input-change");
        let project = fixture.project();
        let root_bender = "package:\n  name: active-root\n";
        let user_edit = "package:\n  name: edited-by-user\n";
        let root_overrides = "overrides:\n  active: { path: \"hw/active\" }\n";
        let root_lock = "packages:\n  active: {}\n";
        let workspace_lock = "packages:\n  previous: {}\n";
        install_source_policy(&fixture);
        write(project.join("Bender.yml"), root_bender);
        write(project.join(".bender.yml"), root_overrides);
        write(project.join("Bender.lock"), root_lock);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: candidate-root\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        write(project.join("bendis_workspace/Bender.lock"), workspace_lock);
        install_blocking_bender(&fixture);

        let stdout = File::create(fixture.base.join("changed-input.stdout")).unwrap();
        let stderr_path = fixture.base.join("changed-input.stderr");
        let stderr = File::create(&stderr_path).unwrap();
        let mut update = Command::new(env!("CARGO_BIN_EXE_bendis"))
            .arg("update")
            .current_dir(&project)
            .env("PATH", fixture_path(&fixture))
            .env("HOME", fixture.base.join("home"))
            .env("XDG_CONFIG_HOME", fixture.base.join("config"))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !project.join("bender-started").exists() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "update did not reach blocking Bender"
            );
            thread::sleep(Duration::from_millis(20));
        }

        write(project.join("Bender.yml"), user_edit);
        write(project.join("release-bender"), "\n");
        let status = update.wait().unwrap();
        let stderr = fs::read_to_string(stderr_path).unwrap();

        assert!(!status.success());
        assert!(
            stderr.contains("tracked dependency input changed during update: Bender.yml"),
            "unexpected error: {stderr}"
        );
        assert_eq!(
            fs::read_to_string(project.join("Bender.yml")).unwrap(),
            user_edit
        );
        assert_eq!(
            fs::read_to_string(project.join(".bender.yml")).unwrap(),
            root_overrides
        );
        assert_eq!(
            fs::read_to_string(project.join("Bender.lock")).unwrap(),
            root_lock
        );
        assert_eq!(
            fs::read_to_string(project.join("bendis_workspace/Bender.lock")).unwrap(),
            workspace_lock
        );
    }

    #[test]
    fn hard_update_restores_normal_configuration_when_activation_fails() {
        let fixture = Fixture::new("hard-rollback");
        let project = fixture.project();
        install_source_policy(&fixture);
        let normal_bender = concat!(
            "package:\n",
            "  name: root\n",
            "sources:\n",
            "  - rtl/core.sv\n",
            "  - target/fpga/kcu105/tcl/run.tcl\n"
        );
        let normal_overrides = "overrides: {}\n";
        let normal_lock = "packages: {}\n";
        write(project.join("bendis_workspace/Bender.yml"), normal_bender);
        write(
            project.join("bendis_workspace/.bender.yml"),
            normal_overrides,
        );
        write(project.join("rtl/core.sv"), "module core; endmodule\n");
        write(
            project.join("target/fpga/kcu105/tcl/run.tcl"),
            "set FPGA_RTL rtl\nset FPGA_IPS ips\nset CONSTRS constraints\n",
        );
        fs::create_dir_all(fixture.base.join("aegisrtl")).unwrap();
        install_failing_hard_update_bender(&fixture);

        let output = fixture.run_bendis(&["update", "--hard"]);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(
            stderr.contains("Hardening failed; normal dependency configuration restored"),
            "unexpected error: {stderr}"
        );
        assert_eq!(
            fs::read_to_string(project.join("Bender.yml")).unwrap(),
            normal_bender
        );
        assert_eq!(
            fs::read_to_string(project.join(".bender.yml")).unwrap(),
            normal_overrides
        );
        assert_eq!(
            fs::read_to_string(project.join("Bender.lock")).unwrap(),
            normal_lock
        );
    }

    #[test]
    fn hard_update_is_rejected_outside_heris_soc_before_mutation() {
        let fixture = Fixture::new("hard-non-heris");
        let project = fixture.base.join("other-project");
        write(
            project.join("bendis_workspace/source-policy.toml"),
            "version = 1\n",
        );
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: other_project\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        install_recording_bender(&fixture);

        let output = Command::new(env!("CARGO_BIN_EXE_bendis"))
            .args(["update", "--hard"])
            .current_dir(&project)
            .env("PATH", fixture_path(&fixture))
            .env("HOME", fixture.base.join("home"))
            .env("XDG_CONFIG_HOME", fixture.base.join("config"))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(
            stderr.contains("bendis update --hard is supported only in heris-soc"),
            "unexpected error: {stderr}"
        );
        assert!(!project.join("bender-invoked").exists());
        assert!(!project.join("bendis_workspace/.bendis").exists());
        assert!(!project.join("Bender.yml").exists());
    }

    #[test]
    fn update_does_not_deadlock_when_bender_fills_stderr() {
        let fixture = Fixture::new("full-stderr");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        install_stderr_saturating_bender(&fixture);

        let output = fixture.run_bendis_with_timeout(&["update"], Duration::from_secs(12));

        assert!(!output.timed_out, "bendis update deadlocked");
        assert!(!output.status.success());
        assert!(output.stderr.contains("bender stdout line"));
        assert!(output.stderr.contains("bender diagnostic line"));
        assert!(output
            .stderr
            .contains("error: bender update in bendis_workspace/ failed"));
    }

    #[test]
    fn hard_update_rejects_changes_to_non_candidate_inputs() {
        let fixture = Fixture::new("non-candidate-change");
        let project = fixture.project();
        install_source_policy(&fixture);
        let normal_bender = concat!(
            "package:\n",
            "  name: root\n",
            "sources:\n",
            "  - rtl/core.sv\n",
            "  - target/fpga/kcu105/tcl/run.tcl\n"
        );
        write(project.join("bendis_workspace/Bender.yml"), normal_bender);
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        write(project.join("rtl/core.sv"), "module core; endmodule\n");
        write(
            project.join("target/fpga/kcu105/tcl/run.tcl"),
            "set FPGA_RTL rtl\nset FPGA_IPS ips\nset CONSTRS constraints\n",
        );
        fs::create_dir_all(fixture.base.join("aegisrtl")).unwrap();
        install_failing_hard_update_bender(&fixture);
        install_non_candidate_mutating_hardener(&fixture);

        let output = fixture.run_bendis(&["update", "--hard"]);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(
            stderr.contains(
                "AegisRTL hardening script changed non-candidate input: \
                 target/fpga/kcu105/tcl/run.tcl"
            ),
            "unexpected error: {stderr}"
        );
        assert_eq!(
            fs::read_to_string(project.join("Bender.yml")).unwrap(),
            normal_bender
        );
        assert_eq!(
            fs::read_to_string(fixture.base.join("aegisrtl/rtl/core.sv")).unwrap(),
            "module core; endmodule\n"
        );
        assert!(fixture
            .base
            .join("aegisrtl/.aegis/aegisrtl-report.json")
            .is_file());
    }

    #[test]
    fn hard_update_keeps_hardening_bender_children_behind_the_git_gate() {
        let fixture = Fixture::new("hardening-git-gate");
        let project = fixture.project();
        install_source_policy(&fixture);
        write(
            project.join("bendis_workspace/Bender.yml"),
            "package:\n  name: root\nsources:\n  - hw/core.sv\n",
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            "overrides: {}\n",
        );
        write(project.join("hw/core.sv"), "module core; endmodule\n");
        write(
            project.join("target/fpga/kcu105/tcl/run.tcl"),
            "set FPGA_RTL rtl\nset FPGA_IPS ips\nset CONSTRS constraints\n",
        );
        fs::create_dir_all(fixture.base.join("aegisrtl")).unwrap();
        install_path_recording_git(&fixture);
        install_gate_exercising_hard_update_bender(&fixture);
        install_non_candidate_mutating_hardener(&fixture);
        let git_log = fixture.base.join("git-arguments");

        let output = Command::new(env!("CARGO_BIN_EXE_bendis"))
            .args(["update", "--hard"])
            .current_dir(&project)
            .env("PATH", fixture_path(&fixture))
            .env("HOME", fixture.base.join("home"))
            .env("XDG_CONFIG_HOME", fixture.base.join("config"))
            .env("BENDIS_TEST_GIT_LOG", &git_log)
            .output()
            .unwrap();

        assert!(!output.status.success());
        assert_eq!(
            fs::read_to_string(git_log).unwrap(),
            "clone\n\
             git@code.ihep.ac.cn:heris/heris-platform/common_cells.git\n\
             .bender/git/checkouts/core\n"
        );
    }
}
