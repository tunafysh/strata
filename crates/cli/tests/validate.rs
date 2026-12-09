use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

static NEXT_PROJECT: AtomicUsize = AtomicUsize::new(0);

struct TestProject(PathBuf);

impl TestProject {
    fn new() -> Self {
        let id = NEXT_PROJECT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("strata-cli-validation-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn validate(&self) -> Output {
        Command::new(env!("CARGO_BIN_EXE_strata"))
            .args(["--project", self.0.to_str().unwrap(), "validate"])
            .output()
            .unwrap()
    }
}

impl Drop for TestProject {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn validate_succeeds_without_changing_state() {
    let project = TestProject::new();
    fs::write(project.0.join("main.strata"), "").unwrap();
    fs::create_dir_all(project.0.join(".strata")).unwrap();
    fs::write(
        project.0.join(".strata/state.json"),
        "state must remain untouched",
    )
    .unwrap();

    let output = project.validate();

    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("no errors found"));
    assert_eq!(
        fs::read_to_string(project.0.join(".strata/state.json")).unwrap(),
        "state must remain untouched"
    );
}

#[test]
fn validate_returns_failure_for_invalid_configuration() {
    let project = TestProject::new();
    fs::write(project.0.join("main.strata"), "value = (\n").unwrap();

    let output = project.validate();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let output_text = format!("{stdout}{stderr}");

    assert_eq!(output.status.code(), Some(1));
    assert!(output_text.contains("main.strata:1:"));
    assert!(output_text.contains("error:"));
    assert!(output_text.contains("Validation failed"));
}
