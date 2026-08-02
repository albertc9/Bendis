use std::fs;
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
        Command::new(env!("CARGO_BIN_EXE_bendis"))
            .args(arguments)
            .current_dir(self.project())
            .env("PATH", self.base.join("bin"))
            .env("HOME", self.base.join("home"))
            .env("USERPROFILE", self.base.join("home"))
            .env("XDG_CONFIG_HOME", self.base.join("config"))
            .output()
            .expect("bendis should run")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.base).expect("fixture should be removed");
    }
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
