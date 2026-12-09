use std::{fs, path::{Path, PathBuf}};

use anyhow::Result;
use rmcp::{
    ErrorData, RoleServer, ServerHandler, handler::server::{tool::ToolRouter, wrapper::Parameters}, model::{
        ListResourcesResult, PaginatedRequestParams, ReadResourceRequestParams,
        ReadResourceResponse, ReadResourceResult, Resource, ResourceContents, ServerCapabilities,
        ServerConfig,
    }, schemars, service::RequestContext, tool, tool_handler, tool_router,
};
use serde::Deserialize;
use strata_engine::Engine;
use tokio::sync::Mutex;

#[derive(Deserialize, schemars::JsonSchema)]
pub struct ApplyParams {
    pub plan_reviewed: bool,
    pub confirm: bool,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct DestroyParams {
    pub confirm: bool,
}

fn redact_state(contents: &str) -> anyhow::Result<String> {
    let mut state: serde_json::Value = serde_json::from_str(contents)?;

    if let Some(resources) = state["resources"].as_array_mut() {
        for resource in resources {
            let sensitive = resource["sensitive_attributes"]
                .as_array()
                .cloned()
                .unwrap_or_default();

            if let Some(attributes) = resource["attributes"].as_object_mut() {
                for name in sensitive {
                    if let Some(name) = name.as_str() {
                        if attributes.contains_key(name) {
                            attributes.insert(name.to_owned(), serde_json::json!("[REDACTED]"));
                        }
                    }
                }
            }
        }
    }

    Ok(serde_json::to_string_pretty(&state)?)
}


fn plan_attribute_line<T: std::fmt::Display>(
    name: &str,
    current: Option<&T>,
    desired: Option<&T>,
    sensitive: bool,
) -> Option<String> {
    let display = |value: &T| {
        if sensitive {
            "(sensitive value)".to_owned()
        } else {
            value.to_string()
        }
    };

    match (current, desired) {
        (None, Some(desired)) => {
            Some(format!("{name} = {}", display(desired)))
        }
        (Some(current), None) => {
            Some(format!("{name} = {} -> (removed)", display(current)))
        }
        (Some(current), Some(desired)) => {
            Some(format!(
                "{name} = {} -> {}",
                display(current),
                display(desired)
            ))
        }
        (None, None) => None,
    }
}


pub struct Strata {
    engine: Mutex<Engine>,
    #[allow(dead_code)]
    tool_router: ToolRouter<Self>,
}

#[tool_router(router = tool_router)]
impl Strata {
    pub async fn new(project: Option<impl AsRef<Path>>) -> Result<Self> {
        let project = project
            .map(|p| p.as_ref().to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));

        let engine = Engine::from_project_root(project)?;

        Ok(Self {
            engine: Mutex::new(engine),
            tool_router: Self::tool_router(),
        })
    }

    #[tool(
        description = "Validate the current Strata project configuration without changing infrastructure."
    )]
    pub async fn validate(&self) -> Result<String, ErrorData> {
        let mut engine = self.engine.lock().await;

        let resources = engine
            .parse_configuration()
            .await
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;

        Ok(format!(
            "Configuration is valid. {} resources declared.",
            resources.len()
        ))
    }

    #[tool(description = "Generate an infrastructure execution plan. Does not apply changes.")]
    pub async fn plan(&self) -> Result<String, ErrorData> {
        let mut engine = self.engine.lock().await;

        let plan = engine
            .plan()
            .await
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;

        if plan.changes.is_empty() {
            return Ok("No resources to reconcile.".to_owned());
        }

        let mut output = String::new();

        for change in plan.changes {
            output.push_str(&format!(
                "{} {} ({})\n",
                change.operation, change.resource_id.0, change.resource_type.0
            ));

            for attribute in change.attribute_changes {
                if let Some(line) = plan_attribute_line(
                    &attribute.name,
                    attribute.current.as_ref(),
                    attribute.desired.as_ref(),
                    attribute.sensitive,
                ) {
                    output.push_str(&format!("  {line}\n"));
                }
            }
        }

        Ok(output)
    }

    #[tool(
        description = "Apply infrastructure changes. Requires an inspected plan and explicit user authorization."
    )]
    pub async fn apply(
        &self,
        Parameters(params): Parameters<ApplyParams>
    ) -> Result<String, ErrorData> {
        if !params.plan_reviewed || !params.confirm {
            return Ok(
                "Apply cancelled. A reviewed plan and explicit authorization are required."
                    .to_owned(),
            );
        }

        let mut engine = self.engine.lock().await;

        let summary = engine
            .apply_with_progress_and_status(|_| {}, |_| {})
            .await
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;

        Ok(format!(
            "Apply complete! {} resources created, {} updated, {} deleted.",
            summary.created, summary.updated, summary.deleted
        ))
    }

    #[tool(
        description = "Destroy all managed infrastructure resources. Requires explicit user authorization."
    )]
    pub async fn destroy(
        &self,
        Parameters(params): Parameters<DestroyParams>
    ) -> Result<String, ErrorData> {
        if !params.confirm {
            return Ok("Destroy cancelled. Explicit authorization is required.".to_owned());
        }

        let mut engine = self.engine.lock().await;

        let destroyed = engine
            .destroy_with_progress_and_status(|_| {}, |_| {})
            .await
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;

        Ok(format!(
            "Destroy complete! {destroyed} resources destroyed."
        ))
    }
}

#[tool_handler]
impl ServerHandler for Strata {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .enable_prompts()
            .enable_skills()
            .build();

        ServerConfig::new(capabilities).with_instructions(r#"
# Strata MCP Server Instructions

You are interacting with Strata, an infrastructure-as-code (IaC) engine. Strata uses Starlark for configuration and supports both native WebAssembly providers and Terraform-compatible providers.

## General behavior

- Treat Strata as the source of truth for infrastructure configuration, planning, and state.
- Use the available Strata tools instead of attempting to reproduce engine functionality yourself.
- Inspect the project and its configuration before making assumptions.
- Explain infrastructure concepts and proposed changes clearly.
- Never invent resource attributes, provider capabilities, or execution results.

## Configuration

- Strata configurations are written in Starlark.
- The project entry point is `main.strata`.
- Respect Starlark syntax and runtime restrictions.
- Inspect provider schemas before generating or modifying resource configurations.
- Do not assume Terraform HCL syntax is valid Strata syntax.

## Infrastructure workflow

When working with infrastructure:

1. Inspect the project and its existing resources.
2. Validate the configuration.
3. Generate an execution plan.
4. Review the proposed operations and their consequences.
5. Explain relevant changes to the user.
6. Request explicit authorization before applying changes.
7. Verify the result after execution.

Never apply or destroy infrastructure without explicit user authorization.

## State management

- Treat infrastructure state as important persistent data.
- Inspect existing state before proposing destructive operations.
- Never modify state directly unless the user explicitly requests it and an appropriate operation is available.
- Do not assume that configuration and deployed infrastructure are identical.

## Providers

- Strata supports native WebAssembly providers and Terraform-compatible providers.
- Inspect installed providers and their schemas before using them.
- Respect provider-specific configuration requirements.
- Never assume a provider operation succeeded without checking its result.

## Security

- Treat credentials, environment variables, and sensitive resource attributes as confidential.
- Never expose secrets in explanations, logs, or tool responses.
- Do not request credentials unnecessarily.
- Do not execute arbitrary shell commands or access unrelated files.
- Treat provider installation and infrastructure modifications as operations requiring explicit authorization.

## Error handling

- Report validation errors and provider diagnostics accurately.
- Do not conceal failed operations or claim success when execution fails.
- Prefer diagnosing the underlying issue over repeatedly retrying operations.
- Never silently alter user configuration to work around an error.

## Communication

- Be concise and technically accurate.
- Explain potentially destructive changes before requesting authorization.
- Distinguish between planned changes, completed operations, and unverified results.
- Ask for clarification when the user's intent or requested infrastructure changes are ambiguous.
        "#)
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult {
            resources: vec![
                Resource::new("strata://project", "Project information"),
                Resource::new("strata://state", "Current infrastructure state"),
                Resource::new("strata://providers", "Installed providers"),
                Resource::new("strata://resources", "Declared resources"),
            ],
            next_cursor: None,
            meta: None,
            result_type: None,
            ttl_ms: None,
            cache_scope: None,
        })
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let uri = request.uri.as_str();

        let contents = match uri {
            "strata://project" => {
                let root = std::env::current_dir()
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;

                serde_json::json!({
                    "name": "Strata",
                    "root": root,
                    "configuration": "main.strata",
                    "state": ".strata/state.json"
                })
                .to_string()
            }

            "strata://state" => {
                let contents = fs::read_to_string(".strata/state.json")
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;

                redact_state(&contents)
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?
            }

            "strata://providers" => {
                let engine = self.engine.lock().await;

                let providers = engine
                    .providers()
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;

                serde_json::to_string_pretty(&providers)
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?
            }

            "strata://resources" => {
                let mut engine = self.engine.lock().await;

                let resources = engine
                    .parse_configuration()
                    .await
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;

                serde_json::to_string_pretty(&resources)
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?
            }

            _ => {
                return Err(ErrorData::resource_not_found(
                    "Unknown Strata resource",
                    None,
                ));
            }
        };

        Ok(ReadResourceResult::new(vec![ResourceContents::text(contents, &request.uri)]).into())
    }
}
