#[cfg(unix)]
mod unix {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Fixture {
        base: PathBuf,
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let base = std::env::temp_dir().join(format!(
                "bendis-cli-{label}-{}-{nonce}",
                std::process::id()
            ));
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

    fn install_fake_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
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

    fn install_failing_hard_update_bender(fixture: &Fixture) {
        let executable = fixture.base.join("bin/bender");
        write(
            &executable,
            r#"#!/bin/sh
set -eu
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
                stderr.contains("path dependency must stay within the project"),
                "unexpected error for {unsafe_path:?}: {stderr}"
            );
            assert_eq!(
                fs::read_to_string(project.join("sentinel.txt")).unwrap(),
                "must remain\n"
            );
        }
    }

    #[test]
    fn hard_update_restores_normal_configuration_when_activation_fails() {
        let fixture = Fixture::new("hard-rollback");
        let project = fixture.project();
        let normal_bender =
            "package:\n  name: root\nsources:\n  - hw/core.sv\n";
        let normal_overrides = "overrides: {}\n";
        let normal_lock = "packages: {}\n";
        write(
            project.join("bendis_workspace/Bender.yml"),
            normal_bender,
        );
        write(
            project.join("bendis_workspace/.bender.yml"),
            normal_overrides,
        );
        write(project.join("hw/core.sv"), "module core; endmodule\n");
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
}
