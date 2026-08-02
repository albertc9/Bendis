use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

struct Fixture {
    base: PathBuf,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after the Unix epoch")
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "bendis-local-inputs-{label}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(base.join("project/bendis_workspace"))
            .expect("fixture workspace should be created");
        fs::create_dir_all(base.join("bin")).expect("fixture bin directory should be created");
        Self { base }
    }

    fn project(&self) -> PathBuf {
        self.base.join("project")
    }

    fn write(&self, path: impl AsRef<Path>, content: &str) {
        let path = self.project().join(path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("fixture parent should be created");
        }
        fs::write(path, content).expect("fixture file should be written");
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.command(arguments).output().expect("bendis should run")
    }

    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bendis"));
        command
            .args(arguments)
            .current_dir(self.project())
            .env("PATH", self.base.join("bin"))
            .env("HOME", self.base.join("home"))
            .env("USERPROFILE", self.base.join("home"))
            .env("XDG_CONFIG_HOME", self.base.join("config"));
        command
    }

    fn run_with_env(&self, arguments: &[&str], variables: &[(&str, &str)]) -> Output {
        let mut command = self.command(arguments);
        for (name, value) in variables {
            command.env(name, value);
        }
        command.output().expect("bendis should run")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.base).expect("fixture should be removed");
    }
}

fn input_paths(json: &serde_json::Value) -> Vec<&str> {
    json["inputs"]
        .as_array()
        .expect("inputs should be an array")
        .iter()
        .map(|input| input["path"].as_str().expect("path should be a string"))
        .collect()
}

#[test]
fn json_reports_an_empty_inactive_preview_without_writing_state() {
    let fixture = Fixture::new("empty-json");
    let manifest = "package:\n  name: empty_project\n";
    fixture.write("bendis_workspace/Bender.yml", manifest);

    let output = fixture.run(&["local-inputs", "--json"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).expect("stdout should be UTF-8"),
        "{\n  \"schema_version\": 1,\n  \"active_for_update\": false,\n  \"inputs\": []\n}\n"
    );
    assert!(output.stderr.is_empty());
    assert_eq!(
        fs::read_to_string(fixture.project().join("bendis_workspace/Bender.yml"))
            .expect("manifest should remain readable"),
        manifest
    );
    assert!(!fixture
        .project()
        .join("bendis_workspace/.bender.yml")
        .exists());
    assert!(!fixture.base.join("home").exists());
    assert!(!fixture.base.join("config").exists());
}

#[test]
fn human_output_reports_an_empty_preview_without_writing_state() {
    let fixture = Fixture::new("empty-human");
    fixture.write(
        "bendis_workspace/Bender.yml",
        "package:\n  name: empty_human_project\n",
    );

    let output = fixture.run(&["local-inputs"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).expect("stdout should be UTF-8"),
        concat!(
            "Project-local inputs (preview only; inactive for update):\n",
            "  (none)\n"
        )
    );
    assert!(output.stderr.is_empty());
    assert!(!fixture.base.join("home").exists());
    assert!(!fixture.base.join("config").exists());
}

#[test]
fn human_output_lists_files_directories_and_origins_as_plain_text() {
    let fixture = Fixture::new("human-inputs");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: human_input_project\n",
            "sources:\n",
            "  - files:\n",
            "      - rtl/core.sv\n",
            "      - top.sv\n"
        ),
    );
    fixture.write("rtl/core.sv", "module core; endmodule\n");
    fixture.write("top.sv", "module top; endmodule\n");

    let output = fixture.run(&["local-inputs"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).expect("stdout should be UTF-8"),
        concat!(
            "Project-local inputs (preview only; inactive for update):\n",
            "directory  rtl/\n",
            "  config  bendis_workspace/Bender.yml:sources[0].files[0] = rtl/core.sv\n",
            "file       top.sv\n",
            "  config  bendis_workspace/Bender.yml:sources[0].files[1] = top.sv\n"
        )
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn json_reports_a_missing_authoritative_manifest_as_unconfigured() {
    let fixture = Fixture::new("missing-manifest");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("not configured"), "stderr: {stderr}");
    assert!(
        stderr.contains("bendis_workspace/Bender.yml"),
        "stderr: {stderr}"
    );
    assert!(stderr.contains("project root"), "stderr: {stderr}");
}

#[test]
fn json_rejects_blank_and_package_less_authoritative_manifests() {
    let blank = Fixture::new("blank-manifest");
    blank.write("bendis_workspace/Bender.yml", "  \n\t\n");

    let output = blank.run(&["local-inputs", "--json"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("not configured"), "stderr: {stderr}");
    assert!(stderr.contains("blank"), "stderr: {stderr}");

    let package_less = Fixture::new("package-less-manifest");
    package_less.write("bendis_workspace/Bender.yml", "sources: []\n");

    let output = package_less.run(&["local-inputs", "--json"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(
        stderr.contains("Invalid authoritative bendis_workspace/Bender.yml"),
        "stderr: {stderr}"
    );
    assert!(stderr.contains("Missing package"), "stderr: {stderr}");
}

#[test]
fn json_accepts_empty_optional_config_but_rejects_malformed_config() {
    let empty = Fixture::new("empty-optional-config");
    empty.write(
        "bendis_workspace/Bender.yml",
        "package:\n  name: empty_optional_config_project\n",
    );
    empty.write("bendis_workspace/.bender.yml", "\n  \n");

    let output = empty.run(&["local-inputs", "--json"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());

    let malformed = Fixture::new("malformed-optional-config");
    malformed.write(
        "bendis_workspace/Bender.yml",
        "package:\n  name: malformed_optional_config_project\n",
    );
    malformed.write("bendis_workspace/.bender.yml", "overrides: [\n");

    let output = malformed.run(&["local-inputs", "--json"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(
        stderr.contains("Invalid authoritative bendis_workspace/.bender.yml"),
        "stderr: {stderr}"
    );
}

#[test]
fn local_inputs_does_not_search_ancestor_directories() {
    let fixture = Fixture::new("no-ancestor-search");
    fixture.write(
        "bendis_workspace/Bender.yml",
        "package:\n  name: ancestor_project\n",
    );
    fixture.write("subdir/.keep", "keep\n");
    let mut command = fixture.command(&["local-inputs", "--json"]);
    command.current_dir(fixture.project().join("subdir"));

    let output = command.output().expect("bendis should run");

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("project root"), "stderr: {stderr}");
    assert!(!fixture.base.join("home").exists());
    assert!(!fixture.base.join("config").exists());
}

#[test]
fn local_inputs_ignores_machine_local_bender_configuration_without_warning() {
    let fixture = Fixture::new("machine-local-config");
    fixture.write(
        "bendis_workspace/Bender.yml",
        "package:\n  name: machine_local_config_project\n",
    );
    let machine_local = "overrides: [this is intentionally malformed\n";
    fixture.write("Bender.local", machine_local);

    let output = fixture.run(&["local-inputs", "--json"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    assert_eq!(
        fs::read_to_string(fixture.project().join("Bender.local"))
            .expect("machine-local config should remain readable"),
        machine_local
    );
}

#[test]
fn json_preserves_bender_warnings_on_stderr_and_still_succeeds() {
    let fixture = Fixture::new("warning-only");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: warning_only_project\n",
            "sources:\n",
            "  - files:\n",
            "      - missing/**/*.sv\n"
        ),
    );

    let output = fixture.run(&["local-inputs", "--json"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be valid JSON");
    assert_eq!(json["inputs"], serde_json::json!([]));
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("missing/**/*.sv"), "stderr: {stderr}");
    assert!(
        stderr.to_ascii_lowercase().contains("warning"),
        "stderr: {stderr}"
    );
}

#[test]
fn local_inputs_usage_errors_exit_with_status_two() {
    let fixture = Fixture::new("usage-errors");
    fixture.write(
        "bendis_workspace/Bender.yml",
        "package:\n  name: usage_error_project\n",
    );

    for arguments in [
        &["local-inputs", "--suppress", "ignored-path"][..],
        &["local-inputs", "unexpected-positional"][..],
    ] {
        let output = fixture.run(arguments);
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
        assert!(stderr.contains("unexpected argument"), "stderr: {stderr}");
    }
}

#[test]
fn local_inputs_help_explains_the_preview_boundary() {
    let fixture = Fixture::new("local-inputs-help");

    let output = fixture.run(&["local-inputs", "--help"]);

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    assert!(stdout.contains("Bender.local"), "stdout: {stdout}");
    assert!(
        stdout.to_ascii_lowercase().contains("machine-local"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("inactive for update"), "stdout: {stdout}");
    assert!(stdout.contains("0.6.3"), "stdout: {stdout}");
}

#[test]
fn json_groups_source_files_into_ordered_top_level_inputs_with_origins() {
    let fixture = Fixture::new("source-origins");
    fixture.write(
        "bendis_workspace/Bender.yml",
        "package:\n  name: source_project\nsources:\n  - files:\n      - rtl/core.sv\n      - top.sv\n",
    );
    fixture.write("rtl/core.sv", "module core; endmodule\n");
    fixture.write("top.sv", "module top; endmodule\n");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).expect("stdout should be UTF-8"),
        concat!(
            "{\n",
            "  \"schema_version\": 1,\n",
            "  \"active_for_update\": false,\n",
            "  \"inputs\": [\n",
            "    {\n",
            "      \"path\": \"rtl\",\n",
            "      \"kind\": \"directory\",\n",
            "      \"origins\": [\n",
            "        {\n",
            "          \"kind\": \"config\",\n",
            "          \"config_file\": \"bendis_workspace/Bender.yml\",\n",
            "          \"field\": \"sources[0].files[0]\",\n",
            "          \"expression\": \"rtl/core.sv\"\n",
            "        }\n",
            "      ]\n",
            "    },\n",
            "    {\n",
            "      \"path\": \"top.sv\",\n",
            "      \"kind\": \"file\",\n",
            "      \"origins\": [\n",
            "        {\n",
            "          \"kind\": \"config\",\n",
            "          \"config_file\": \"bendis_workspace/Bender.yml\",\n",
            "          \"field\": \"sources[0].files[1]\",\n",
            "          \"expression\": \"top.sv\"\n",
            "        }\n",
            "      ]\n",
            "    }\n",
            "  ]\n",
            "}\n"
        )
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn json_unions_source_and_export_include_origins_across_targets() {
    let fixture = Fixture::new("include-origins");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: include_project\n",
            "export_include_dirs:\n",
            "  - rtl/include\n",
            "sources:\n",
            "  - target: simulation\n",
            "    include_dirs:\n",
            "      - rtl/include\n",
            "    files:\n",
            "      - rtl/core.sv\n"
        ),
    );
    fixture.write("rtl/include/core.svh", "`define CORE 1\n");
    fixture.write("rtl/core.sv", "module core; endmodule\n");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be valid JSON");
    assert_eq!(
        json["inputs"],
        serde_json::json!([
            {
                "path": "rtl",
                "kind": "directory",
                "origins": [
                    {
                        "kind": "config",
                        "config_file": "bendis_workspace/Bender.yml",
                        "field": "export_include_dirs[0]",
                        "expression": "rtl/include"
                    },
                    {
                        "kind": "config",
                        "config_file": "bendis_workspace/Bender.yml",
                        "field": "sources[0].files[0]",
                        "expression": "rtl/core.sv"
                    },
                    {
                        "kind": "config",
                        "config_file": "bendis_workspace/Bender.yml",
                        "field": "sources[0].include_dirs[0]",
                        "expression": "rtl/include"
                    }
                ]
            }
        ])
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn json_recognizes_manifest_path_dependencies_and_plugins() {
    let fixture = Fixture::new("manifest-paths");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: path_project\n",
            "dependencies:\n",
            "  local_core:\n",
            "    path: hw/local_core\n",
            "plugins:\n",
            "  generate: tools/generate.sh\n"
        ),
    );
    fixture.write("hw/local_core/Bender.yml", "package:\n  name: local_core\n");
    fixture.write("tools/generate.sh", "#!/bin/sh\n");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be valid JSON");
    assert_eq!(
        json["inputs"],
        serde_json::json!([
            {
                "path": "hw",
                "kind": "directory",
                "origins": [{
                    "kind": "config",
                    "config_file": "bendis_workspace/Bender.yml",
                    "field": "dependencies.local_core.path",
                    "expression": "hw/local_core"
                }]
            },
            {
                "path": "tools",
                "kind": "directory",
                "origins": [{
                    "kind": "config",
                    "config_file": "bendis_workspace/Bender.yml",
                    "field": "plugins.generate",
                    "expression": "tools/generate.sh"
                }]
            }
        ])
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn json_derives_project_layouts_without_legacy_defaults() {
    let heris = Fixture::new("heris-shaped");
    heris.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: heris_shaped_project\n",
            "dependencies:\n",
            "  local_hw:\n",
            "    path: hw/local_hw\n",
            "sources:\n",
            "  - files:\n",
            "      - target/sim/vip.sv\n"
        ),
    );
    heris.write("hw/local_hw/Bender.yml", "package:\n  name: local_hw\n");
    heris.write("target/sim/vip.sv", "module vip; endmodule\n");

    let output = heris.run(&["local-inputs", "--json"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be valid JSON");
    assert_eq!(input_paths(&json), vec!["hw", "target"]);

    let hwpe = Fixture::new("hwpe-shaped");
    hwpe.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: hwpe_shaped_project\n",
            "sources:\n",
            "  - files:\n",
            "      - rtl/mac.sv\n",
            "      - wrap/mac_wrap.sv\n"
        ),
    );
    hwpe.write("rtl/mac.sv", "module mac; endmodule\n");
    hwpe.write("wrap/mac_wrap.sv", "module mac_wrap; endmodule\n");

    let output = hwpe.run(&["local-inputs", "--json"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be valid JSON");
    assert_eq!(input_paths(&json), vec!["rtl", "wrap"]);
}

#[test]
fn json_recognizes_optional_override_and_plugin_configuration() {
    let fixture = Fixture::new("override-paths");
    fixture.write(
        "bendis_workspace/Bender.yml",
        "package:\n  name: override_project\n",
    );
    fixture.write(
        "bendis_workspace/.bender.yml",
        concat!(
            "overrides:\n",
            "  local_core:\n",
            "    path: hw/override_core\n",
            "plugins:\n",
            "  auxiliary:\n",
            "    path: tools/auxiliary\n"
        ),
    );
    fixture.write(
        "hw/override_core/Bender.yml",
        "package:\n  name: override_core\n",
    );
    fixture.write(
        "tools/auxiliary/Bender.yml",
        "package:\n  name: auxiliary\n",
    );

    let output = fixture.run(&["local-inputs", "--json"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be valid JSON");
    assert_eq!(
        json["inputs"],
        serde_json::json!([
            {
                "path": "hw",
                "kind": "directory",
                "origins": [{
                    "kind": "config",
                    "config_file": "bendis_workspace/.bender.yml",
                    "field": "overrides.local_core.path",
                    "expression": "hw/override_core"
                }]
            },
            {
                "path": "tools",
                "kind": "directory",
                "origins": [{
                    "kind": "config",
                    "config_file": "bendis_workspace/.bender.yml",
                    "field": "plugins.auxiliary.path",
                    "expression": "tools/auxiliary"
                }]
            }
        ])
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn json_includes_vendor_inputs_but_excludes_bender_output_destinations() {
    let fixture = Fixture::new("vendor-inputs");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: vendor_project\n",
            "workspace:\n",
            "  package_links:\n",
            "    generated/package_link: local_vendor\n",
            "vendor_package:\n",
            "  - name: local_vendor\n",
            "    target_dir: generated/vendor_target\n",
            "    upstream:\n",
            "      path: vendor/upstream\n",
            "    patch_dir: patches/vendor\n",
            "    mapping: []\n"
        ),
    );
    fixture.write("vendor/upstream/Bender.yml", "package:\n  name: upstream\n");
    fixture.write("patches/vendor/fix.patch", "patch\n");
    fixture.write("generated/vendor_target/output.sv", "generated\n");
    fixture.write("generated/package_link/output.sv", "generated\n");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be valid JSON");
    assert_eq!(
        json["inputs"],
        serde_json::json!([
            {
                "path": "patches",
                "kind": "directory",
                "origins": [{
                    "kind": "config",
                    "config_file": "bendis_workspace/Bender.yml",
                    "field": "vendor_package[0].patch_dir",
                    "expression": "patches/vendor"
                }]
            },
            {
                "path": "vendor",
                "kind": "directory",
                "origins": [{
                    "kind": "config",
                    "config_file": "bendis_workspace/Bender.yml",
                    "field": "vendor_package[0].upstream.path",
                    "expression": "vendor/upstream"
                }]
            }
        ])
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn json_keeps_the_original_glob_as_the_deduplicated_input_origin() {
    let fixture = Fixture::new("source-glob");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: glob_project\n",
            "sources:\n",
            "  - files:\n",
            "      - rtl/**/*.sv\n"
        ),
    );
    fixture.write("rtl/core.sv", "module core; endmodule\n");
    fixture.write("rtl/sub/alu.sv", "module alu; endmodule\n");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be valid JSON");
    assert_eq!(
        json["inputs"],
        serde_json::json!([{
            "path": "rtl",
            "kind": "directory",
            "origins": [{
                "kind": "config",
                "config_file": "bendis_workspace/Bender.yml",
                "field": "sources[0].files[0]",
                "expression": "rtl/**/*.sv"
            }]
        }])
    );
    assert!(output.stderr.is_empty());
}

#[cfg(unix)]
#[test]
fn json_resolves_environment_paths_but_preserves_the_original_expression() {
    let fixture = Fixture::new("source-environment");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: environment_project\n",
            "sources:\n",
            "  - files:\n",
            "      - ${BENDIS_TEST_RTL}/core.sv\n"
        ),
    );
    fixture.write("rtl/core.sv", "module core; endmodule\n");

    let output = fixture.run_with_env(&["local-inputs", "--json"], &[("BENDIS_TEST_RTL", "rtl")]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be valid JSON");
    assert_eq!(
        json["inputs"],
        serde_json::json!([{
            "path": "rtl",
            "kind": "directory",
            "origins": [{
                "kind": "config",
                "config_file": "bendis_workspace/Bender.yml",
                "field": "sources[0].files[0]",
                "expression": "${BENDIS_TEST_RTL}/core.sv"
            }]
        }])
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn json_recognizes_external_flist_and_its_read_side_paths() {
    let fixture = Fixture::new("external-flist");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: flist_project\n",
            "sources:\n",
            "  - external_flists:\n",
            "      - sources.f\n",
            "    files: []\n"
        ),
    );
    fixture.write(
        "sources.f",
        concat!(
            "# project file list\n",
            "+incdir+rtl/include\n",
            "+define+PROJECT_FEATURE\n",
            "rtl/core.sv\n"
        ),
    );
    fixture.write("rtl/include/core.svh", "`define CORE 1\n");
    fixture.write("rtl/core.sv", "module core; endmodule\n");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be valid JSON");
    let origin = serde_json::json!({
        "kind": "config",
        "config_file": "bendis_workspace/Bender.yml",
        "field": "sources[0].external_flists[0]",
        "expression": "sources.f"
    });
    assert_eq!(
        json["inputs"],
        serde_json::json!([
            {
                "path": "rtl",
                "kind": "directory",
                "origins": [origin.clone()]
            },
            {
                "path": "sources.f",
                "kind": "file",
                "origins": [origin]
            }
        ])
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn json_rejects_absolute_paths_inside_external_flists() {
    let fixture = Fixture::new("absolute-flist-entry");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: absolute_flist_entry_project\n",
            "sources:\n",
            "  - external_flists:\n",
            "      - lists/sources.f\n",
            "    files: []\n"
        ),
    );
    let source = fixture.project().join("rtl/core.sv");
    fixture.write("lists/sources.f", &format!("{}\n", source.display()));
    fixture.write("rtl/core.sv", "module core; endmodule\n");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(
        stderr.contains("sources[0].external_flists[0]"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(source.to_str().unwrap()),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains("Absolute project input"),
        "stderr: {stderr}"
    );
}

#[test]
fn json_rejects_absolute_input_expressions_even_inside_the_project() {
    let fixture = Fixture::new("absolute-input");
    let source = fixture.project().join("rtl/core.sv");
    fixture.write(
        "bendis_workspace/Bender.yml",
        &format!(
            "package:\n  name: absolute_project\nsources:\n  - files:\n      - {}\n",
            source.display()
        ),
    );
    fixture.write("rtl/core.sv", "module core; endmodule\n");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("sources[0].files[0]"), "stderr: {stderr}");
    assert!(
        stderr.contains(source.to_str().unwrap()),
        "stderr: {stderr}"
    );
    assert!(stderr.contains("absolute"), "stderr: {stderr}");
}

#[test]
fn json_rejects_parent_escape_with_its_configuration_origin() {
    let fixture = Fixture::new("parent-escape");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: parent_escape_project\n",
            "sources:\n",
            "  - files:\n",
            "      - ../outside/core.sv\n"
        ),
    );
    fs::create_dir_all(fixture.base.join("outside")).expect("outside directory should be created");
    fs::write(
        fixture.base.join("outside/core.sv"),
        "module outside; endmodule\n",
    )
    .expect("outside source should be written");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("sources[0].files[0]"), "stderr: {stderr}");
    assert!(stderr.contains("../outside/core.sv"), "stderr: {stderr}");
    assert!(
        stderr.contains("outside the project root"),
        "stderr: {stderr}"
    );
}

#[test]
fn json_accepts_flist_relative_parent_paths_that_stay_in_the_project() {
    let fixture = Fixture::new("contained-parent");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: contained_parent_project\n",
            "sources:\n",
            "  - external_flists:\n",
            "      - lists/sources.f\n",
            "    files: []\n"
        ),
    );
    fixture.write("lists/sources.f", "../rtl/core.sv\n");
    fixture.write("rtl/core.sv", "module core; endmodule\n");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be valid JSON");
    assert_eq!(
        json["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|input| input["path"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["lists", "rtl"]
    );
    assert!(output.stderr.is_empty());
}

#[cfg(unix)]
#[test]
fn json_rejects_a_nested_symlink_that_escapes_the_project() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new("nested-symlink-escape");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: nested_symlink_escape_project\n",
            "sources:\n",
            "  - files:\n",
            "      - rtl/core.sv\n"
        ),
    );
    fixture.write("rtl/core.sv", "module core; endmodule\n");
    fs::create_dir_all(fixture.base.join("outside")).expect("outside directory should be created");
    fixture.write("rtl/nested/.keep", "keep\n");
    symlink(
        fixture.base.join("outside"),
        fixture.project().join("rtl/nested/escape"),
    )
    .expect("escaping symlink should be created");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("rtl/nested/escape"), "stderr: {stderr}");
    assert!(stderr.contains("sources[0].files[0]"), "stderr: {stderr}");
    assert!(
        stderr.contains("outside the project root"),
        "stderr: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn json_preserves_a_project_contained_symlinks_lexical_entry_name() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new("contained-symlink");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: contained_symlink_project\n",
            "sources:\n",
            "  - files:\n",
            "      - rtl_link/core.sv\n"
        ),
    );
    fixture.write("rtl_real/core.sv", "module core; endmodule\n");
    symlink("rtl_real", fixture.project().join("rtl_link"))
        .expect("contained symlink should be created");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be valid JSON");
    assert_eq!(
        json["inputs"],
        serde_json::json!([{
            "path": "rtl_link",
            "kind": "directory",
            "origins": [{
                "kind": "config",
                "config_file": "bendis_workspace/Bender.yml",
                "field": "sources[0].files[0]",
                "expression": "rtl_link/core.sv"
            }]
        }])
    );
    assert!(output.stderr.is_empty());
}

#[cfg(unix)]
#[test]
fn json_supports_a_project_root_reached_through_a_symlink() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new("symlinked-project-root");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: symlinked_project_root\n",
            "sources:\n",
            "  - files:\n",
            "      - rtl/core.sv\n"
        ),
    );
    fixture.write("rtl/core.sv", "module core; endmodule\n");
    let linked_root = fixture.base.join("project-link");
    symlink(fixture.project(), &linked_root).expect("project-root symlink should be created");
    let mut command = fixture.command(&["local-inputs", "--json"]);
    command.current_dir(linked_root);

    let output = command.output().expect("bendis should run");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be valid JSON");
    assert_eq!(json["inputs"][0]["path"], "rtl");
    assert!(!String::from_utf8_lossy(&output.stdout).contains(&fixture.base.to_string_lossy()[..]));
    assert!(output.stderr.is_empty());
}

#[cfg(unix)]
#[test]
fn json_rejects_a_symlinked_authoritative_workspace() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new("workspace-symlink");
    fs::remove_dir_all(fixture.project().join("bendis_workspace"))
        .expect("fixture workspace should be removable");
    let target = fixture.base.join("authoritative");
    fs::create_dir_all(&target).expect("workspace target should be created");
    fs::write(
        target.join("Bender.yml"),
        "package:\n  name: workspace_symlink_project\n",
    )
    .expect("manifest should be written");
    symlink(&target, fixture.project().join("bendis_workspace"))
        .expect("workspace symlink should be created");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("bendis_workspace"), "stderr: {stderr}");
    assert!(stderr.contains("symlink"), "stderr: {stderr}");
}

#[cfg(unix)]
#[test]
fn json_rejects_symlinked_authoritative_files_without_following_them() {
    use std::os::unix::fs::symlink;

    let manifest_fixture = Fixture::new("manifest-symlink");
    let target = manifest_fixture.base.join("manifest-target.yml");
    let target_contents = "package:\n  name: manifest_symlink_project\n";
    fs::write(&target, target_contents).expect("manifest target should be written");
    symlink(
        &target,
        manifest_fixture
            .project()
            .join("bendis_workspace/Bender.yml"),
    )
    .expect("manifest symlink should be created");

    let output = manifest_fixture.run(&["local-inputs", "--json"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("Bender.yml"), "stderr: {stderr}");
    assert!(stderr.contains("symlink"), "stderr: {stderr}");
    assert_eq!(
        fs::read_to_string(&target).expect("manifest target should remain readable"),
        target_contents
    );

    let ignore_fixture = Fixture::new("ignore-symlink");
    ignore_fixture.write(
        "bendis_workspace/Bender.yml",
        "package:\n  name: ignore_symlink_project\n",
    );
    let target = ignore_fixture.base.join("ignore-target");
    fs::write(&target, "target contents\n").expect("ignore target should be written");
    symlink(
        &target,
        ignore_fixture.project().join("bendis_workspace/.gitignore"),
    )
    .expect("ignore symlink should be created");

    let output = ignore_fixture.run(&["local-inputs", "--json"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains(".gitignore"), "stderr: {stderr}");
    assert!(stderr.contains("symlink"), "stderr: {stderr}");
    assert_eq!(
        fs::read_to_string(&target).expect("ignore target should remain readable"),
        "target contents\n"
    );
}

#[cfg(unix)]
#[test]
fn json_rejects_a_broken_symlink_in_a_selected_tree() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new("broken-symlink");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: broken_symlink_project\n",
            "sources:\n",
            "  - files:\n",
            "      - rtl/core.sv\n"
        ),
    );
    fixture.write("rtl/core.sv", "module core; endmodule\n");
    symlink("missing.sv", fixture.project().join("rtl/broken.sv"))
        .expect("broken symlink should be created");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("rtl/broken.sv"), "stderr: {stderr}");
    assert!(stderr.contains("broken or cyclic"), "stderr: {stderr}");
    assert!(stderr.contains("sources[0].files[0]"), "stderr: {stderr}");
}

#[cfg(unix)]
#[test]
fn json_rejects_a_symlink_cycle_in_a_selected_tree() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new("symlink-cycle");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: symlink_cycle_project\n",
            "sources:\n",
            "  - files:\n",
            "      - rtl/core.sv\n"
        ),
    );
    fixture.write("rtl/core.sv", "module core; endmodule\n");
    symlink(".", fixture.project().join("rtl/loop")).expect("cyclic symlink should be created");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("rtl/loop"), "stderr: {stderr}");
    assert!(stderr.contains("symlink cycle"), "stderr: {stderr}");
    assert!(stderr.contains("sources[0].files[0]"), "stderr: {stderr}");
}

#[cfg(unix)]
#[test]
fn json_rejects_special_files_before_publishing_a_result() {
    let fixture = Fixture::new("special-file");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: special_file_project\n",
            "sources:\n",
            "  - files:\n",
            "      - rtl/core.sv\n"
        ),
    );
    fixture.write("rtl/core.sv", "module core; endmodule\n");
    let status = Command::new("mkfifo")
        .arg(fixture.project().join("rtl/control.fifo"))
        .status()
        .expect("mkfifo should run");
    assert!(status.success(), "fixture fifo should be created");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("rtl/control.fifo"), "stderr: {stderr}");
    assert!(stderr.contains("fifo"), "stderr: {stderr}");
    assert!(stderr.contains("sources[0].files[0]"), "stderr: {stderr}");
}

#[cfg(unix)]
#[test]
fn json_accepts_read_only_inputs_and_executable_plugins() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new("ordinary-permissions");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: ordinary_permissions_project\n",
            "sources:\n",
            "  - files:\n",
            "      - rtl/core.sv\n",
            "plugins:\n",
            "  generate: tools/generate.sh\n"
        ),
    );
    fixture.write("rtl/core.sv", "module core; endmodule\n");
    fixture.write("tools/generate.sh", "#!/bin/sh\n");
    fs::set_permissions(
        fixture.project().join("rtl/core.sv"),
        fs::Permissions::from_mode(0o444),
    )
    .expect("source should become read-only");
    fs::set_permissions(
        fixture.project().join("rtl"),
        fs::Permissions::from_mode(0o555),
    )
    .expect("source directory should become read-only");
    fs::set_permissions(
        fixture.project().join("tools/generate.sh"),
        fs::Permissions::from_mode(0o555),
    )
    .expect("plugin should remain executable");

    let output = fixture.run(&["local-inputs", "--json"]);

    fs::set_permissions(
        fixture.project().join("rtl"),
        fs::Permissions::from_mode(0o755),
    )
    .expect("fixture directory permissions should be restored");
    fs::set_permissions(
        fixture.project().join("rtl/core.sv"),
        fs::Permissions::from_mode(0o644),
    )
    .expect("fixture file permissions should be restored");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be valid JSON");
    assert_eq!(input_paths(&json), vec!["rtl", "tools"]);
    assert!(output.stderr.is_empty());
}

#[test]
fn json_preserves_composed_and_decomposed_unicode_paths() {
    let fixture = Fixture::new("unicode-paths");
    let composed = "caf\u{e9}.sv";
    let decomposed = "cafe\u{301}.sv";
    fixture.write(
        "bendis_workspace/Bender.yml",
        &format!(
            "package:\n  name: unicode_path_project\nsources:\n  - files:\n      - {composed}\n      - {decomposed}\n"
        ),
    );
    fixture.write(composed, "module composed; endmodule\n");
    fixture.write(decomposed, "module decomposed; endmodule\n");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be valid JSON");
    assert_eq!(input_paths(&json), vec![decomposed, composed]);
    assert!(output.stderr.is_empty());
}

#[test]
fn json_rejects_portable_collisions_with_workspace_owned_names() {
    let fixture = Fixture::new("reserved-name");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: reserved_name_project\n",
            "sources:\n",
            "  - files:\n",
            "      - BENDER.YML\n"
        ),
    );
    fixture.write(
        "BENDER.YML",
        "project input, not the authoritative manifest\n",
    );

    let output = fixture.run(&["local-inputs", "--json"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("BENDER.YML"), "stderr: {stderr}");
    assert!(stderr.contains("Bender.yml"), "stderr: {stderr}");
    assert!(stderr.contains("sources[0].files[0]"), "stderr: {stderr}");
    assert!(stderr.contains("collision"), "stderr: {stderr}");
}

#[test]
fn json_rejects_an_explicit_source_inside_reserved_metadata() {
    let fixture = Fixture::new("explicit-metadata-source");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: explicit_metadata_source_project\n",
            "sources:\n",
            "  - files:\n",
            "      - rtl/.GIT/config\n"
        ),
    );
    fixture.write("rtl/.GIT/config", "metadata\n");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("rtl/.GIT/config"), "stderr: {stderr}");
    assert!(stderr.contains("sources[0].files[0]"), "stderr: {stderr}");
    assert!(stderr.contains("reserved metadata"), "stderr: {stderr}");
}

#[cfg(unix)]
#[test]
fn json_excludes_incidental_metadata_from_selected_tree_validation() {
    let fixture = Fixture::new("incidental-metadata");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: incidental_metadata_project\n",
            "sources:\n",
            "  - files:\n",
            "      - rtl/core.sv\n"
        ),
    );
    fixture.write("rtl/core.sv", "module core; endmodule\n");
    fs::create_dir_all(fixture.project().join("rtl/.git"))
        .expect("metadata directory should be created");
    let status = Command::new("mkfifo")
        .arg(fixture.project().join("rtl/.git/control.fifo"))
        .status()
        .expect("mkfifo should run");
    assert!(status.success(), "metadata fifo should be created");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be valid JSON");
    assert_eq!(input_paths(&json), vec!["rtl"]);
    assert!(output.stderr.is_empty());
}

#[test]
fn json_rejects_selected_inputs_that_differ_only_by_ascii_case() {
    let fixture = Fixture::new("input-case-collision");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: input_case_collision_project\n",
            "sources:\n",
            "  - files:\n",
            "      - RTL/top.sv\n",
            "      - rtl/core.sv\n"
        ),
    );
    fixture.write("RTL/top.sv", "module top; endmodule\n");
    fixture.write("rtl/core.sv", "module core; endmodule\n");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("RTL"), "stderr: {stderr}");
    assert!(stderr.contains("rtl"), "stderr: {stderr}");
    assert!(stderr.contains("ASCII case"), "stderr: {stderr}");
}

#[cfg(unix)]
#[test]
fn json_rejects_an_authoritative_manifest_replaced_during_recognition() {
    let fixture = Fixture::new("concurrent-manifest-replacement");
    let manifest = concat!(
        "package:\n",
        "  name: concurrent_manifest_project\n",
        "sources:\n",
        "  - files:\n",
        "      - rtl/core.sv\n"
    );
    fixture.write("bendis_workspace/Bender.yml", manifest);
    fixture.write("rtl/core.sv", "module core; endmodule\n");
    for index in 0..2_000 {
        fixture.write(
            format!("rtl/generated/{index:04}.sv"),
            "module generated; endmodule\n",
        );
    }

    let mut child = fixture.command(&["local-inputs", "--json"]);
    child.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = child.spawn().expect("bendis should start");

    let stop = Arc::new(AtomicBool::new(false));
    let mutator_stop = Arc::clone(&stop);
    let manifest_path = fixture.project().join("bendis_workspace/Bender.yml");
    let replacement_path = fixture.project().join("bendis_workspace/Bender.next");
    let mutator = thread::spawn(move || {
        let mut replacements = 0;
        while !mutator_stop.load(Ordering::Relaxed) {
            fs::write(&replacement_path, manifest).expect("replacement manifest should be written");
            fs::rename(&replacement_path, &manifest_path)
                .expect("manifest replacement should be atomic");
            replacements += 1;
            thread::yield_now();
        }
        replacements
    });

    let output = child.wait_with_output().expect("bendis should finish");
    stop.store(true, Ordering::Relaxed);
    let replacements = mutator.join().expect("mutator should finish");
    assert!(replacements > 0, "manifest should have been replaced");

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(
        stderr.contains("changed during recognition"),
        "stderr: {stderr}"
    );
    assert!(stderr.contains("retry"), "stderr: {stderr}");
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn json_rejects_non_utf8_input_paths_without_lossy_output() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let fixture = Fixture::new("non-utf8-path");
    fixture.write(
        "bendis_workspace/Bender.yml",
        concat!(
            "package:\n",
            "  name: non_utf8_project\n",
            "sources:\n",
            "  - files:\n",
            "      - rtl/*\n"
        ),
    );
    let invalid_name = OsString::from_vec(vec![b'n', b'o', b'n', b'u', b't', b'f', b'8', 0xff]);
    fs::create_dir_all(fixture.project().join("rtl")).expect("rtl directory should be created");
    fs::write(
        fixture.project().join("rtl").join(invalid_name),
        "invalid path\n",
    )
    .expect("non-UTF-8 fixture should be written");

    let output = fixture.run(&["local-inputs", "--json"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr should remain valid UTF-8");
    assert!(stderr.contains("not valid UTF-8"), "stderr: {stderr}");
    assert!(stderr.contains("sources[0].files[0]"), "stderr: {stderr}");
}
