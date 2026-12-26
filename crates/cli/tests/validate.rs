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

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_strata"))
            .args(["--project", self.0.to_str().unwrap()])
            .args(args)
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

#[test]
fn state_subcommands_handle_list_show_rm_pull_help_and_errors() {
    let project = TestProject::new();
    fs::create_dir_all(project.0.join(".strata")).unwrap();
    let initial_state = serde_json::json!({
        "version": 1,
        "resources": [
            {
                "address": "local_file.keep",
                "resource_type": "local_file",
                "provider": "registry.terraform.io/hashicorp/local",
                "create_before_destroy": true,
                "attributes": {
                    "filename": "keep.txt",
                    "content": "secret-value"
                },
                "sensitive_attributes": ["content"]
            },
            {
                "address": "local_file.drop",
                "resource_type": "local_file",
                "attributes": {
                    "filename": "drop.txt",
                    "content": "bye"
                }
            }
        ]
    });
    fs::write(
        project.0.join(".strata/state.json"),
        serde_json::to_string_pretty(&initial_state).unwrap(),
    )
    .unwrap();

    // Bare `strata state` prints usage and available subcommands
    let help = project.run(&["state"]);
    assert!(help.status.success());
    let help_stdout = String::from_utf8_lossy(&help.stdout);
    for sub in ["list", "show", "rm", "pull"] {
        assert!(help_stdout.contains(sub), "missing `{sub}` in state help");
    }

    // `strata state list` shows address, type, and non-sensitive identifying info
    let list = project.run(&["state", "list"]);
    assert!(list.status.success());
    let list_stdout = String::from_utf8_lossy(&list.stdout);
    assert!(list_stdout.contains("local_file.keep"));
    assert!(list_stdout.contains("local_file"));
    assert!(list_stdout.contains("keep.txt"));
    assert!(list_stdout.contains("local_file.drop"));
    assert!(!list_stdout.contains("secret-value"));

    // `strata state show` includes address, provider, type, attributes (redacted), and lifecycle
    let show = project.run(&["state", "show", "local_file.keep"]);
    assert!(show.status.success());
    let show_stdout = String::from_utf8_lossy(&show.stdout);
    assert!(show_stdout.contains("local_file.keep"));
    assert!(show_stdout.contains("local_file"));
    assert!(show_stdout.contains("registry.terraform.io/hashicorp/local"));
    assert!(show_stdout.contains("create_before_destroy = true"));
    assert!(show_stdout.contains("keep.txt"));
    assert!(show_stdout.contains("(sensitive value)"));
    assert!(!show_stdout.contains("secret-value"));

    // Missing/invalid address and data source address fail cleanly
    let show_missing = project.run(&["state", "show", "data.missing"]);
    assert!(!show_missing.status.success());
    let show_invalid = project.run(&["state", "show", ""]);
    assert!(!show_invalid.status.success());

    // `strata state pull` emits pure valid JSON on stdout
    let pull = project.run(&["state", "pull"]);
    assert!(pull.status.success());
    let pulled: serde_json::Value =
        serde_json::from_slice(&pull.stdout).expect("state pull must emit valid JSON");
    assert_eq!(pulled["version"], 1);
    assert_eq!(pulled["resources"].as_array().unwrap().len(), 2);

    // `strata state rm` removes only the requested resource and preserves unrelated ones
    let rm = project.run(&["state", "rm", "local_file.drop"]);
    assert!(rm.status.success());
    let pull_after = project.run(&["state", "pull"]);
    let pulled_after: serde_json::Value = serde_json::from_slice(&pull_after.stdout).unwrap();
    let remaining = pulled_after["resources"].as_array().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["address"], "local_file.keep");
    assert_eq!(remaining[0]["create_before_destroy"], true);

    assert!(
        !project
            .run(&["state", "rm", "local_file.drop"])
            .status
            .success()
    );
    assert!(
        !project
            .run(&["state", "rm", "invalid address"])
            .status
            .success()
    );
}

#[test]
fn state_show_redacts_sensitive_values_from_raw_and_persisted_state() {
    let project = TestProject::new();
    fs::create_dir_all(project.0.join(".strata")).unwrap();

    // Case 1: state file still has a raw sensitive value; `state show` redacts it and
    // strips the raw value from disk while keeping `sensitive_attributes` metadata.
    let unstripped_state = serde_json::json!({
        "version": 1,
        "resources": [
            {
                "address": "local_file.raw_secret",
                "resource_type": "local_file",
                "attributes": {
                    "filename": "raw.txt",
                    "content": "unstripped-secret-value"
                },
                "sensitive_attributes": ["content"]
            }
        ]
    });
    fs::write(
        project.0.join(".strata/state.json"),
        serde_json::to_string_pretty(&unstripped_state).unwrap(),
    )
    .unwrap();

    let show_raw = project.run(&["state", "show", "local_file.raw_secret"]);
    assert!(show_raw.status.success());
    let show_raw_stdout = String::from_utf8_lossy(&show_raw.stdout);
    let show_raw_stderr = String::from_utf8_lossy(&show_raw.stderr);
    assert!(show_raw_stdout.contains("\"filename\": \"raw.txt\""));
    assert!(show_raw_stdout.contains("\"content\": \"(sensitive value)\""));
    assert!(!show_raw_stdout.contains("unstripped-secret-value"));
    assert!(!show_raw_stderr.contains("unstripped-secret-value"));

    let persisted_contents = fs::read_to_string(project.0.join(".strata/state.json")).unwrap();
    assert!(!persisted_contents.contains("unstripped-secret-value"));
    let persisted_json: serde_json::Value = serde_json::from_str(&persisted_contents).unwrap();
    assert_eq!(
        persisted_json["resources"][0]["sensitive_attributes"],
        serde_json::json!(["content"])
    );

    // Case 2: state loaded from persisted state where the sensitive value was already stripped.
    let show_persisted = project.run(&["state", "show", "local_file.raw_secret"]);
    assert!(show_persisted.status.success());
    let show_persisted_stdout = String::from_utf8_lossy(&show_persisted.stdout);
    assert!(show_persisted_stdout.contains("\"filename\": \"raw.txt\""));
    assert!(show_persisted_stdout.contains("\"content\": \"(sensitive value)\""));
    assert!(!show_persisted_stdout.contains("unstripped-secret-value"));
}

#[cfg(unix)]
#[test]
fn providers_delete_command_removes_terraform_and_wasm_providers() {
    use std::os::unix::fs::PermissionsExt;

    let project = TestProject::new();
    let strata_dir = project.0.join(".strata");
    fs::create_dir_all(&strata_dir).unwrap();
    fs::write(strata_dir.join("config.toml"), "unchanged = true\n").unwrap();

    let tf_dir = strata_dir.join("terraform-providers/hashicorp/local");
    fs::create_dir_all(&tf_dir).unwrap();
    let tf_bin = tf_dir.join("provider");
    fs::write(&tf_bin, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&tf_bin, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        tf_dir.join("manifest.toml"),
        "version = \"2.9.1\"\nplatform = \"linux_amd64\"\nexecutable = \"provider\"\n\n[address]\nname = \"local\"\nauthor = \"hashicorp\"\nregistry = \"registry.terraform.io\"\n",
    )
    .unwrap();

    let wasm_dir = strata_dir.join("providers/example/file");
    fs::create_dir_all(&wasm_dir).unwrap();
    fs::write(wasm_dir.join("provider.wasm"), "component").unwrap();
    fs::write(
        wasm_dir.join("manifest.toml"),
        "version = \"0.1.0\"\napi_version = \"0.1.0\"\n\n[address]\nname = \"file\"\nauthor = \"example\"\nregistry = \"strata\"\n\n[capabilities]\nfilesystem = false\nnetwork = false\nenvironment = false\nprocess = false\n",
    )
    .unwrap();

    let delete_tf = project.run(&["providers", "delete", "hashicorp/local"]);
    assert!(
        delete_tf.status.success(),
        "{}",
        String::from_utf8_lossy(&delete_tf.stderr)
    );
    assert!(!tf_dir.exists());
    assert!(wasm_dir.exists());

    let delete_wasm = project.run(&["providers", "delete", "example/file"]);
    assert!(delete_wasm.status.success());
    assert!(!wasm_dir.exists());
    assert_eq!(
        fs::read_to_string(strata_dir.join("config.toml")).unwrap(),
        "unchanged = true\n"
    );

    assert!(
        !project
            .run(&["providers", "delete", "missing/provider"])
            .status
            .success()
    );
}
