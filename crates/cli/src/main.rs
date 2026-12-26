#![recursion_limit = "256"]

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, CommandFactory, Parser, Subcommand};
use clap_verbosity_flag::{Verbosity, WarnLevel};
use indicatif::{HumanBytes, ProgressBar, ProgressStyle};
use owo_colors::OwoColorize;
use std::{
    error::Error,
    fmt, fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use strata_core::{
    DownloadProgress, config::StrataConfiguration, resource::SENSITIVE_VALUE_MARKER,
};
use strata_engine::{ApplyProgress, Engine};
use strata_mcp::server;
use strata_registry::{
    ProviderRuntimeKind, RemoteProviderAddress, strata::StrataRegistryClient,
    terraform::TerraformRegistryClient,
};

use crate::util::install_completion;

mod logs;
mod util;

#[derive(Subcommand)]
enum ProviderCommands {
    /// Install a Strata WASM or Terraform provider from configured registries.
    Install {
        /// Provider address (`namespace/name` or `registry/namespace/name`).
        name: String,
        /// Optional provider version (defaults to the latest semantic version).
        version: Option<String>,
    },
    /// Delete an installed provider from this project.
    Delete {
        /// Provider name or address (`name`, `namespace/name`, or `registry/namespace/name`).
        name: String,
    },
}

#[derive(Subcommand)]
enum StateCommands {
    /// List all managed resources in the current state.
    List,
    /// Display detailed information for a resource in state.
    Show {
        /// Resource address (`<resource_type>.<name>`).
        address: String,
    },
    /// Remove a resource from state without destroying the remote object.
    Rm {
        /// Resource address (`<resource_type>.<name>`).
        address: String,
    },
    /// Print the current state file as JSON.
    Pull,
}

#[derive(Args)]
struct ApplyArgs {
    #[arg(long)]
    auto_approve: bool,
}

#[derive(Args)]
struct DestroyArgs {
    #[arg(long)]
    auto_approve: bool,
}

#[derive(Subcommand)]
enum Commands {
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    Init,
    Plan,
    Apply(ApplyArgs),
    Destroy(DestroyArgs),
    Validate,
    /// List installed providers or manage provider installations.
    #[command(visible_alias = "provider")]
    Providers {
        #[command(subcommand)]
        command: Option<ProviderCommands>,
    },
    /// Inspect and manage Strata state.
    State {
        #[command(subcommand)]
        command: Option<StateCommands>,
    },
}

#[derive(Parser)]
#[clap(about = "A rust based infrastructure orchestration engine.")]
#[clap(version)]
struct StrataCli {
    #[command(subcommand)]
    command: Option<Commands>,
    #[arg(long, conflicts_with = "lsp")]
    mcp: bool,

    #[arg(long, global = true, default_value = ".")]
    project: PathBuf,

    #[arg(long, conflicts_with = "mcp")]
    lsp: bool,

    #[arg(long, requires = "lsp")]
    stdio: bool,

    #[command(flatten)]
    verbosity: Verbosity<WarnLevel>,
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        let report = miette::Report::new(CliDiagnostic(err));
        eprintln!("{report:?}");
        std::process::exit(1);
    }
}

#[derive(Debug)]
struct CliDiagnostic(anyhow::Error);

impl fmt::Display for CliDiagnostic {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl Error for CliDiagnostic {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.0.chain().nth(1)
    }
}

impl miette::Diagnostic for CliDiagnostic {}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;
    use std::{
        collections::BTreeMap,
        fs,
        path::PathBuf,
        process::Command,
        sync::atomic::{AtomicUsize, Ordering},
    };

    const DOTENV_TEST_MODE: &str = "STRATA_INTERNAL_DOTENV_TEST_MODE";
    const DOTENV_TEST_VALUE: &str = "STRATA_INTERNAL_DOTENV_TEST_VALUE";
    const DOTENV_PROCESS_VALUE: &str = "STRATA_INTERNAL_DOTENV_PROCESS_VALUE";
    const DOTENV_SECRET_MODE: &str = "STRATA_INTERNAL_DOTENV_SECRET_MODE";
    const DOTENV_SECRET_VALUE: &str = "STRATA_INTERNAL_DOTENV_SECRET_VALUE";
    const DOTENV_SECRET_CONTENT: &str = "test-dotenv-secret-do-not-print";
    static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

    struct TestProject(PathBuf);

    impl TestProject {
        fn new() -> Self {
            let id = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "strata-cli-dotenv-test-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestProject {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn miette_diagnostic_preserves_operation_and_provider_error_context() {
        let error = anyhow::anyhow!("provider trap")
            .context("failed to execute Create for resource `local_file.test`");
        let diagnostic = CliDiagnostic(error);

        assert_eq!(
            diagnostic.to_string(),
            "failed to execute Create for resource `local_file.test`"
        );
        assert_eq!(diagnostic.source().unwrap().to_string(), "provider trap");

        let rendered = format!("{:?}", miette::Report::new(diagnostic));
        assert!(rendered.contains("failed to execute Create"));
        assert!(rendered.contains("provider trap"));
    }

    #[test]
    fn plan_attribute_output_redacts_sensitive_values() {
        let secret = "plan-output-secret";
        let line = plan_attribute_line("password", None, Some(&secret), true).unwrap();

        assert_eq!(line, "password = (sensitive value)");
        assert!(!line.contains(secret));
    }

    #[test]
    fn state_show_redacts_sensitive_attributes_for_in_memory_and_persisted_state() {
        use std::collections::{BTreeMap, BTreeSet};
        use strata_core::resource::{ResourceId, ResourceState, ResourceType};

        let in_memory = ResourceState {
            address: ResourceId("local_file.secret".to_owned()),
            resource_type: ResourceType("local_file".to_owned()),
            attributes: serde_json::from_value(serde_json::json!({
                "filename": "keep.txt",
                "content": "top-secret-value"
            }))
            .unwrap(),
            create_before_destroy: false,
            provider: Some("registry.terraform.io/hashicorp/local".to_owned()),
            depends_on: Vec::new(),
            sensitive_attributes: BTreeSet::from(["content".to_owned()]),
            provider_metadata: BTreeMap::new(),
        };
        let rendered_in_memory = format_state_show(&in_memory).unwrap();
        assert!(rendered_in_memory.contains("\"content\": \"(sensitive value)\""));
        assert!(!rendered_in_memory.contains("top-secret-value"));

        let persisted = ResourceState {
            attributes: serde_json::from_value(serde_json::json!({
                "filename": "keep.txt"
            }))
            .unwrap(),
            ..in_memory
        };
        let rendered_persisted = format_state_show(&persisted).unwrap();
        assert!(rendered_persisted.contains("\"filename\": \"keep.txt\""));
        assert!(rendered_persisted.contains("\"content\": \"(sensitive value)\""));
    }

    #[test]
    fn apply_and_destroy_accept_auto_approve_flag() {
        let apply = StrataCli::try_parse_from(["strata", "apply", "--auto-approve"]).unwrap();
        assert!(matches!(
            apply.command,
            Some(Commands::Apply(ApplyArgs { auto_approve: true }))
        ));
        let destroy = StrataCli::try_parse_from(["strata", "destroy", "--auto-approve"]).unwrap();
        assert!(matches!(
            destroy.command,
            Some(Commands::Destroy(DestroyArgs { auto_approve: true }))
        ));
        assert!(confirm_action("Apply changes", true).unwrap());
    }

    #[test]
    fn state_commands_parse_and_bare_state_is_help() {
        for (args, expected) in [
            (vec!["strata", "state", "list"], "list"),
            (vec!["strata", "state", "show", "thing.example"], "show"),
            (vec!["strata", "state", "rm", "thing.example"], "rm"),
            (vec!["strata", "state", "pull"], "pull"),
        ] {
            let parsed = StrataCli::try_parse_from(args).unwrap();
            let Some(Commands::State {
                command: Some(command),
            }) = parsed.command
            else {
                panic!("state subcommand was not parsed");
            };
            assert_eq!(
                match command {
                    StateCommands::List => "list",
                    StateCommands::Show { .. } => "show",
                    StateCommands::Rm { .. } => "rm",
                    StateCommands::Pull => "pull",
                },
                expected
            );
        }
        assert!(matches!(
            StrataCli::try_parse_from(["strata", "state"])
                .unwrap()
                .command,
            Some(Commands::State { command: None })
        ));
    }

    #[test]
    fn providers_commands_parse_both_plural_and_singular_without_terraform_flag() {
        assert!(matches!(
            StrataCli::try_parse_from(["strata", "providers"])
                .unwrap()
                .command,
            Some(Commands::Providers { command: None })
        ));
        for prefix in ["providers", "provider"] {
            assert!(matches!(
                StrataCli::try_parse_from(["strata", prefix, "install", "hashicorp/local"])
                    .unwrap()
                    .command,
                Some(Commands::Providers {
                    command: Some(ProviderCommands::Install { .. })
                })
            ));
            assert!(matches!(
                StrataCli::try_parse_from(["strata", prefix, "delete", "hashicorp/local"])
                    .unwrap()
                    .command,
                Some(Commands::Providers {
                    command: Some(ProviderCommands::Delete { .. })
                })
            ));
        }
        assert!(
            StrataCli::try_parse_from([
                "strata",
                "providers",
                "install",
                "--terraform",
                "hashicorp/local",
            ])
            .is_err()
        );
    }

    #[test]
    fn dotenv_bootstrap_loads_once_with_process_precedence_and_sanitized_errors() {
        let Some(mode) = std::env::var_os(DOTENV_TEST_MODE) else {
            let present = TestProject::new();
            fs::write(
                present.0.join(".env"),
                format!("{DOTENV_TEST_VALUE}=from-dotenv\n{DOTENV_PROCESS_VALUE}=from-dotenv\n"),
            )
            .unwrap();
            run_dotenv_test_child(&present.0, "present");

            let missing = TestProject::new();
            run_dotenv_test_child(&missing.0, "missing");

            let malformed = TestProject::new();
            fs::write(
                malformed.0.join(".env"),
                format!("{DOTENV_TEST_VALUE}=SECRET_ENV_VALUE\nINVALID=\"SECRET_ENV_VALUE\n"),
            )
            .unwrap();
            run_dotenv_test_child(&malformed.0, "malformed");
            return;
        };

        match mode.to_str() {
            Some("present") => {
                load_project_dotenv(&std::env::current_dir().unwrap()).unwrap();
                assert!(
                    std::env::var(DOTENV_TEST_VALUE).is_ok_and(|value| value == "from-dotenv"),
                    "dotenv variable was not loaded"
                );
                assert!(
                    std::env::var(DOTENV_PROCESS_VALUE).is_ok_and(|value| value == "from-process"),
                    "process environment did not take precedence"
                );
            }
            Some("missing") => {
                load_project_dotenv(&std::env::current_dir().unwrap()).unwrap();
                assert!(std::env::var_os(DOTENV_TEST_VALUE).is_none());
            }
            Some("malformed") => {
                let error = load_project_dotenv(&std::env::current_dir().unwrap()).unwrap_err();
                let message = format!("{error:#}");
                assert!(message.contains("Invalid syntax in `.env`"));
                assert!(!message.contains("SECRET_ENV_VALUE"));
            }
            _ => panic!("invalid dotenv test mode"),
        }
    }

    #[test]
    fn dotenv_secret_is_loaded_before_starlark_evaluation() {
        let Some(mode) = std::env::var_os(DOTENV_SECRET_MODE) else {
            let project = TestProject::new();
            fs::write(
                project.0.join(".env"),
                format!("{DOTENV_SECRET_VALUE}={DOTENV_SECRET_CONTENT}\n"),
            )
            .unwrap();
            fs::write(
                project.0.join("main.strata"),
                format!(
                    "resource(\"thing\", \"secret\", {{\"value\": secret(\"{DOTENV_SECRET_VALUE}\")}})"
                ),
            )
            .unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::dotenv_secret_is_loaded_before_starlark_evaluation",
                    "--nocapture",
                ])
                .current_dir(&project.0)
                .env(DOTENV_SECRET_MODE, "child")
                .env_remove(DOTENV_SECRET_VALUE)
                .output()
                .unwrap();
            let output_text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(output.status.success(), "dotenv secret child test failed");
            assert!(
                !output_text.contains(DOTENV_SECRET_CONTENT),
                "secret value appeared in test output"
            );
            return;
        };

        assert_eq!(mode, "child");
        load_project_dotenv(&std::env::current_dir().unwrap()).unwrap();
        let schema = serde_json::from_value(serde_json::json!({
            "resource_schemas": {
                "thing": {
                    "attributes": {
                        "value": {"type": "string", "required": true}
                    }
                }
            }
        }))
        .unwrap();
        let mut engine = Engine::with_providers(BTreeMap::from([("test".to_owned(), schema)]));
        let definitions = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(engine.parse_configuration())
            .unwrap();
        assert!(
            definitions.len() == 1
                && definitions[0].attributes["value"] == DOTENV_SECRET_CONTENT
                && definitions[0].sensitive_attributes.contains("value"),
            "dotenv secret was not evaluated as a sensitive value"
        );
        assert!(
            !format!("{:?}", definitions[0]).contains(DOTENV_SECRET_CONTENT),
            "debug output exposed the secret value"
        );
    }

    fn run_dotenv_test_child(project_root: &Path, mode: &str) {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::dotenv_bootstrap_loads_once_with_process_precedence_and_sanitized_errors",
                "--nocapture",
            ])
            .current_dir(project_root)
            .env(DOTENV_TEST_MODE, mode)
            .env_remove(DOTENV_TEST_VALUE)
            .env_remove(DOTENV_PROCESS_VALUE)
            .env(
                DOTENV_PROCESS_VALUE,
                if mode == "present" {
                    "from-process"
                } else {
                    ""
                },
            )
            .output()
            .unwrap();
        let output_text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "dotenv child test failed");
        assert!(
            !output_text.contains("SECRET_ENV_VALUE")
                && !output_text.contains("from-dotenv")
                && !output_text.contains("from-process"),
            "dotenv values appeared in diagnostics or logs"
        );
    }
}

async fn run() -> Result<()> {
    let args = StrataCli::parse();
    let mut command = StrataCli::command();

    logs::init_logging(&args.verbosity.to_string())?;
    load_project_dotenv(&args.project)?;

    if args.mcp {
        server(Some(args.project)).await?;
        return Ok(());
    }

    if args.lsp {
        strata_lsp::run(args.project)?;
        return Ok(());
    }

    match args.command {
        Some(Commands::Completions { shell }) => install_completion(&mut command, shell)?,
        Some(Commands::Init) => Engine::from_project_root(&args.project)?.init()?,
        Some(Commands::Plan) => handle_plan(&args.project).await?,
        Some(Commands::Apply(apply_args)) => handle_apply(&args.project, apply_args).await?,
        Some(Commands::Destroy(destroy_args)) => {
            handle_destroy(&args.project, destroy_args).await?
        }
        Some(Commands::Providers { command: None }) => handle_providers_list(&args.project)?,
        Some(Commands::Validate) => handle_validate(&args.project).await?,
        Some(Commands::Providers {
            command: Some(command),
        }) => match command {
            ProviderCommands::Install { name, version } => {
                handle_provider_install(&args.project, &name, version).await?
            }
            ProviderCommands::Delete { name } => {
                let engine = Engine::from_project_root(&args.project)?;
                let removed = engine.remove_provider(&name)?;
                println!("{}", format!("Deleted provider {}", removed.address).red());
            }
        },
        Some(Commands::State { command }) => handle_state(&args.project, command)?,
        None => {
            use clap::CommandFactory;

            StrataCli::command().print_help()?;
            println!();
        }
    }

    Ok(())
}

async fn handle_plan(project: &Path) -> Result<()> {
    let mut engine = Engine::from_project_root(project)?;
    let spinner = progress_spinner("Planning...")?;
    let result = engine.plan().await;
    let plan = finish_engine(&mut engine, result, &spinner).await?;
    if plan.changes.is_empty() {
        println!("No resources to reconcile.");
    }
    for change in plan.changes {
        println!(
            "{} {} ({})",
            change.operation, change.resource_id.0, change.resource_type.0
        );
        if change.operation.to_string() == "-/+" && !change.replacement_attributes.is_empty() {
            println!(
                "  replacement required by: {}",
                change.replacement_attributes.join(", ")
            );
        }
        if change.operation.to_string() == "-/+" && change.create_before_destroy {
            println!("  lifecycle: create_before_destroy = true");
        }
        for attribute in change.attribute_changes {
            if let Some(line) = plan_attribute_line(
                &attribute.name,
                attribute.current.as_ref(),
                attribute.desired.as_ref(),
                attribute.sensitive,
            ) {
                println!("  {line}");
            }
        }
    }
    Ok(())
}

async fn handle_apply(project: &Path, apply_args: ApplyArgs) -> Result<()> {
    if confirm_action("Apply changes", apply_args.auto_approve)? {
        let mut engine = Engine::from_project_root(project)?;
        let spinner = progress_spinner("Planning...")?;
        let result = engine
            .apply_with_progress_and_status(
                |progress| print_progress(&spinner, progress),
                |status| spinner.set_message(status),
            )
            .await;
        let summary = finish_engine(&mut engine, result, &spinner).await?;
        println!(
            "\n{} Resources: {} created, {} updated, {} deleted.",
            "Apply complete!".green(),
            summary.created.green(),
            summary.updated.yellow(),
            summary.deleted.red()
        );
    } else {
        println!("Apply cancelled.");
    }
    Ok(())
}

async fn handle_destroy(project: &Path, destroy_args: DestroyArgs) -> Result<()> {
    if confirm_action("Destroy all managed resources", destroy_args.auto_approve)? {
        let mut engine = Engine::from_project_root(project)?;
        let spinner = progress_spinner("Planning...")?;
        let result = engine
            .destroy_with_progress_and_status(
                |progress| print_progress(&spinner, progress),
                |status| spinner.set_message(status),
            )
            .await;
        let destroyed = finish_engine(&mut engine, result, &spinner).await?;
        println!(
            "\n{} Resources: {destroyed} destroyed.",
            "Destroy complete!".red()
        );
    } else {
        println!("Destroy cancelled.");
    }
    Ok(())
}

fn handle_providers_list(project: &Path) -> Result<()> {
    let engine = Engine::from_project_root(project)?;
    let providers = engine.providers()?;

    println!("{}", "Installed providers".bold());

    if providers.is_empty() {
        println!("{}", "No providers installed.".dimmed());
        return Ok(());
    }

    let name_width = providers
        .iter()
        .map(|p| p.address.name.len())
        .max()
        .unwrap_or(4)
        .max(4);

    let version_width = providers
        .iter()
        .map(|p| p.version.len())
        .max()
        .unwrap_or(7)
        .max(7);

    println!(
        "\n{:<name_width$}  {:<version_width$}  {}",
        "NAME".bold(),
        "VERSION".bold(),
        "SOURCE".bold(),
    );

    for provider in &providers {
        println!(
            "{:<name_width$}  {:<version_width$}  {}",
            provider.address.name.cyan(),
            provider.version,
            provider.address.to_string().dimmed(),
        );
    }

    println!(
        "\n{}",
        format!("{} providers installed", providers.len()).dimmed()
    );
    Ok(())
}

async fn handle_validate(project: &Path) -> Result<()> {
    let mut engine = Engine::from_project_root(project)?;
    println!("Validating configuration...\n");
    let diagnostics = engine.analyze_configuration(&[]).await;
    let mut errors = 0;
    let mut warnings = 0;
    for diagnostic in diagnostics {
        match diagnostic.severity {
            strata_config::DiagnosticSeverity::Error => errors += 1,
            strata_config::DiagnosticSeverity::Warning => warnings += 1,
            strata_config::DiagnosticSeverity::Information => {}
        }
        println!(
            "{}:{}:{}: {}: {}",
            diagnostic.file.display(),
            diagnostic.range.start.line + 1,
            diagnostic.range.start.column + 1,
            match diagnostic.severity {
                strata_config::DiagnosticSeverity::Error => "error",
                strata_config::DiagnosticSeverity::Warning => "warning",
                strata_config::DiagnosticSeverity::Information => "info",
            },
            diagnostic.message
        );
    }
    if errors > 0 {
        bail!(
            "Validation failed: {errors} {}, {warnings} {}",
            if errors == 1 { "error" } else { "errors" },
            if warnings == 1 { "warning" } else { "warnings" }
        );
    }
    println!("Validation succeeded: no errors found ({warnings} warnings).");
    Ok(())
}

async fn handle_provider_install(
    project: &Path,
    name: &str,
    version: Option<String>,
) -> Result<()> {
    let config_path = project.join(".strata").join("config.toml");

    let config: StrataConfiguration = toml::from_str(
        &fs::read_to_string(&config_path)
            .with_context(|| format!("failed to read {}", config_path.display()))?,
    )?;

    let remote: RemoteProviderAddress = name
        .parse()
        .context("expected provider address: [registry/]namespace/name")?;
    let (address, runtime) = remote.resolve_runtime(&config).await?;
    if runtime == ProviderRuntimeKind::Terraform {
        install_terraform_provider(project, address, version).await
    } else {
        install_strata_provider(project, name, address, version).await
    }
}

async fn install_terraform_provider(
    project: &Path,
    address: strata_core::manifest::ProviderAddress,
    version: Option<String>,
) -> Result<()> {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        arch => arch,
    };

    let platform = format!("{}_{}", std::env::consts::OS, arch);

    let (tx, rx) = tokio::sync::mpsc::channel(32);

    let address_for_install = address.clone();
    let project_root = project.to_path_buf();
    let platform_for_install = platform.clone();

    let handle = tokio::spawn(async move {
        TerraformRegistryClient::new()
            .install(
                &address_for_install,
                version.as_deref(),
                &platform_for_install,
                &project_root,
                tx,
            )
            .await
    });

    let address_label = address.to_string();
    render_download_progress(
        &format!("Installing {address_label}..."),
        &address_label,
        rx,
    )
    .await?;

    let installation = handle.await??;

    println!(
        "{}",
        format!(
            "Installed Terraform provider {} v{} ({})",
            installation.address, installation.version, installation.platform
        )
        .bold()
        .green()
    );
    Ok(())
}

async fn install_strata_provider(
    project: &Path,
    name: &str,
    address: strata_core::manifest::ProviderAddress,
    version: Option<String>,
) -> Result<()> {
    let registry_url = &address.registry;

    let (tx, rx) = tokio::sync::mpsc::channel(32);

    let client = StrataRegistryClient::new(registry_url)?;
    let registry = client.fetch_registry().await?;
    let provider_key = format!("{}/{}", address.author, address.name);
    let metadata = client.fetch_provider(&registry, &provider_key).await?;
    let entry = registry
        .providers
        .get(&provider_key)
        .context("Provider entry disappeared from registry")?;

    let provider_path = entry.path.clone();

    let client_for_download = client;
    let version_for_download = version.clone();

    let handle = tokio::spawn(async move {
        client_for_download
            .download_provider(
                &metadata,
                &provider_path,
                version_for_download.as_deref(),
                tx,
            )
            .await
    });

    render_download_progress(&format!("Downloading {name}..."), name, rx).await?;

    let downloaded = handle.await??;

    let installation_dir = project
        .join(".strata")
        .join("providers")
        .join(&address.author)
        .join(&address.name);
    stage_and_activate_provider_dir(
        &installation_dir,
        &address,
        &downloaded.binary,
        &downloaded.manifest,
    )
    .await?;

    println!(
        "{}",
        format!(
            "Installed Strata provider {} v{}",
            address, downloaded.version
        )
        .bold()
        .green()
    );
    Ok(())
}

async fn render_download_progress(
    initial_message: &str,
    label: &str,
    mut rx: tokio::sync::mpsc::Receiver<DownloadProgress>,
) -> Result<()> {
    let progress = ProgressBar::new_spinner();
    progress.set_style(ProgressStyle::with_template("{spinner:.cyan} {msg}")?);
    progress.enable_steady_tick(Duration::from_millis(100));
    progress.set_message(initial_message.to_owned());

    let mut has_content_length = false;

    while let Some(event) = rx.recv().await {
        match event {
            DownloadProgress::Started { total } => match total {
                Some(total) => {
                    has_content_length = true;

                    progress.set_style(
                        ProgressStyle::with_template(
                            "{msg} [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({eta})",
                        )?
                        .progress_chars("━━╸─"),
                    );

                    progress.set_length(total);
                    progress.set_message(format!("Downloading {label}..."));
                }

                None => {
                    progress.set_style(ProgressStyle::with_template("{spinner:.cyan} {msg}")?);
                    progress.enable_steady_tick(Duration::from_millis(100));
                    progress.set_message(format!("Downloading {label}..."));
                }
            },

            DownloadProgress::Progress { downloaded } => {
                if has_content_length {
                    progress.set_position(downloaded);
                } else {
                    progress
                        .set_message(format!("Downloading {label}... {}", HumanBytes(downloaded)));
                }
            }

            DownloadProgress::Finished => {
                progress.set_style(ProgressStyle::with_template("{spinner:.cyan} {msg}")?);
                progress.enable_steady_tick(Duration::from_millis(100));
                progress.set_message("Verifying and extracting provider...");
            }
        }
    }

    progress.finish_and_clear();
    Ok(())
}

async fn stage_and_activate_provider_dir(
    installation_dir: &Path,
    address: &strata_core::manifest::ProviderAddress,
    binary: &[u8],
    manifest: &str,
) -> Result<()> {
    let parent = installation_dir
        .parent()
        .context("provider installation path has no parent")?;
    tokio::fs::create_dir_all(parent).await?;
    let staging = parent.join(format!(
        ".provider-stage-{}-{}",
        std::process::id(),
        address.name
    ));
    if staging.exists() {
        bail!(
            "provider staging path already exists: `{}`",
            staging.display()
        );
    }
    tokio::fs::create_dir(&staging).await?;
    let stage_result = async {
        tokio::fs::write(staging.join("provider.wasm"), binary).await?;
        tokio::fs::write(staging.join("manifest.toml"), manifest).await?;
        Ok::<_, std::io::Error>(())
    }
    .await;
    if let Err(error) = stage_result {
        let _ = tokio::fs::remove_dir_all(&staging).await;
        return Err(error).context("failed to stage Strata provider installation");
    }
    let backup = parent.join(format!(
        ".provider-backup-{}-{}",
        std::process::id(),
        address.name
    ));
    let had_existing = installation_dir.exists();
    if had_existing {
        tokio::fs::rename(installation_dir, &backup)
            .await
            .with_context(|| format!("failed to stage existing provider `{address}` for update"))?;
    }
    if let Err(error) = tokio::fs::rename(&staging, installation_dir).await {
        if had_existing {
            let _ = tokio::fs::rename(&backup, installation_dir).await;
        }
        let _ = tokio::fs::remove_dir_all(&staging).await;
        return Err(error)
            .with_context(|| format!("failed to activate Strata provider `{address}`"));
    }
    if had_existing {
        tokio::fs::remove_dir_all(&backup).await.with_context(|| {
            format!(
                "provider `{address}` installed, but old installation cleanup failed at `{}`",
                backup.display()
            )
        })?;
    }
    Ok(())
}

fn handle_state(project: &Path, command: Option<StateCommands>) -> Result<()> {
    match command {
        Some(StateCommands::List) => {
            let engine = Engine::from_project_root(project)?;
            let resources = engine.state_resources()?;
            if resources.is_empty() {
                println!("No resources in state.");
            } else {
                println!("{}", "Managed resources".bold());
                let address_width = resources
                    .iter()
                    .map(|resource| resource.address.0.len())
                    .max()
                    .unwrap_or(7)
                    .max(7);
                let type_width = resources
                    .iter()
                    .map(|resource| resource.resource_type.0.len())
                    .max()
                    .unwrap_or(4)
                    .max(4);
                println!(
                    "\n{:<address_width$}  {:<type_width$}  {}",
                    "ADDRESS".bold(),
                    "TYPE".bold(),
                    "IDENTIFIER".bold(),
                );
                for resource in &resources {
                    println!(
                        "{:<address_width$}  {:<type_width$}  {}",
                        resource.address.0,
                        resource.resource_type.0,
                        state_list_identifier(resource),
                    );
                }
            }
        }
        Some(StateCommands::Show { address }) => {
            let engine = Engine::from_project_root(project)?;
            let resource = engine.state_resource(&address)?;
            println!("{}", format_state_show(&resource)?);
        }
        Some(StateCommands::Rm { address }) => {
            let engine = Engine::from_project_root(project)?;
            engine.state_remove(&address)?;
            println!("Removed `{address}` from state. Infrastructure was not destroyed.");
        }
        Some(StateCommands::Pull) => {
            let engine = Engine::from_project_root(project)?;
            println!("{}", engine.state_pull()?);
        }
        None => {
            let mut command = StrataCli::command();
            let state = command
                .find_subcommand_mut("state")
                .expect("state command exists");
            state.print_help()?;
            println!();
        }
    }
    Ok(())
}

fn progress_spinner(message: &'static str) -> Result<ProgressBar> {
    let spinner = ProgressBar::new_spinner();
    spinner.set_style(ProgressStyle::with_template("{spinner:.cyan} {msg}")?);
    spinner.set_message(message);
    spinner.enable_steady_tick(Duration::from_millis(100));
    Ok(spinner)
}

async fn finish_engine<T>(
    engine: &mut Engine,
    result: Result<T>,
    spinner: &ProgressBar,
) -> Result<T> {
    spinner.set_message("Shutting down providers...");
    let shutdown = engine.shutdown_providers().await;
    spinner.finish_and_clear();
    match (result, shutdown) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Err(operation_error), Err(shutdown_error)) => {
            Err(operation_error
                .context(format!("provider shutdown also failed: {shutdown_error:#}")))
        }
    }
}

fn confirm_action(action: &str, auto_approve: bool) -> Result<bool> {
    if auto_approve {
        return Ok(true);
    }
    if !io::stdin().is_terminal() {
        bail!("confirmation required; pass `--auto-approve` to proceed without a prompt");
    }

    print!("{action}? [y/N] ");
    io::stdout()
        .flush()
        .context("failed to write confirmation prompt")?;
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .context("failed to read confirmation")?;

    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn print_progress(spinner: &ProgressBar, progress: &ApplyProgress) {
    let marker = match progress.marker {
        "+" => progress.marker.green().to_string(),
        "~" => progress.marker.yellow().to_string(),
        "-" => progress.marker.red().to_string(),
        _ => progress.marker.to_owned(),
    };
    spinner.println(format!(
        "{} {} ({})\n  Resource {} successfully.",
        marker,
        progress.resource_id.0,
        progress.resource_type.0,
        progress.action.green()
    ));
}

fn plan_attribute_line<T: fmt::Display>(
    name: &str,
    current: Option<&T>,
    desired: Option<&T>,
    sensitive: bool,
) -> Option<String> {
    let display = |value: &T| {
        if sensitive {
            SENSITIVE_VALUE_MARKER.to_owned()
        } else {
            value.to_string()
        }
    };

    match (current, desired) {
        (None, Some(desired)) => Some(format!("{name} = {}", display(desired))),
        (Some(current), None) => Some(format!("{name} = {} -> (removed)", display(current))),
        (Some(current), Some(desired)) => Some(format!(
            "{name} = {} -> {}",
            display(current),
            display(desired)
        )),
        (None, None) => None,
    }
}

fn format_state_show(resource: &strata_core::resource::ResourceState) -> Result<String> {
    use std::fmt::Write;

    let provider_display = resource.provider.clone().unwrap_or_else(|| {
        if resource.provider_metadata.contains_key("terraform") {
            "terraform (unknown)".to_owned()
        } else {
            "unknown".to_owned()
        }
    });
    let attributes = resource.redacted_attributes();
    let mut output = String::new();
    writeln!(output, "Address:       {}", resource.address.0)?;
    writeln!(output, "Resource type: {}", resource.resource_type.0)?;
    writeln!(output, "Provider:      {provider_display}")?;
    writeln!(
        output,
        "Lifecycle:     create_before_destroy = {}",
        resource.create_before_destroy
    )?;
    if !resource.depends_on.is_empty() {
        let depends_on = resource
            .depends_on
            .iter()
            .map(|dependency| dependency.0.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(output, "Depends on:    {depends_on}")?;
    }
    write!(
        output,
        "Attributes:\n{}",
        serde_json::to_string_pretty(&attributes)?
    )?;
    Ok(output)
}

fn state_list_identifier(resource: &strata_core::resource::ResourceState) -> String {
    let mut details = Vec::new();
    for key in ["id", "name", "filename", "arn", "path"] {
        if resource.sensitive_attributes.contains(key) {
            continue;
        }
        if let Some(value) = resource.attributes.get(key)
            && !value.is_null()
            && !value.is_object()
            && !value.is_array()
        {
            details.push(format!("{key}={value}"));
            if details.len() == 2 {
                break;
            }
        }
    }
    if details.is_empty() {
        if let Some(provider) = &resource.provider {
            format!("provider={provider}")
        } else {
            "-".to_owned()
        }
    } else {
        details.join(", ")
    }
}

fn load_project_dotenv(project_root: &Path) -> Result<()> {
    let path = project_root.join(".env");
    match std::fs::metadata(&path) {
        Ok(metadata) if !metadata.is_file() => {
            bail!("`.env` in the project root must be a regular file.")
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| "failed to inspect `.env` in the project root");
        }
    }

    match dotenvy::from_path(&path) {
        Ok(()) => {
            tracing::debug!("Loaded project .env file");
            Ok(())
        }
        Err(error) if error.not_found() => Ok(()),
        Err(dotenvy::Error::Io(error)) => Err(error).context("failed to read `.env`"),
        Err(dotenvy::Error::LineParse(_, _)) => bail!("Invalid syntax in `.env` file."),
        Err(dotenvy::Error::EnvVar(_)) => {
            bail!("Invalid environment-variable expansion in `.env` file.")
        }
        Err(_) => Err(anyhow!("Failed to load `.env` file.")),
    }
}
