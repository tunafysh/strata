# Strata — Development Skills \& Agent Guidelines

## 1\. Project Overview

Strata is a declarative infrastructure management tool written in Rust.

It aims to provide a modular, extensible infrastructure management system through:

- Starlark as its configuration language.
- WebAssembly Components as its provider execution environment.
- Wasmtime as its provider runtime.
- A language-neutral provider interface defined using WIT.
- A CLI for managing infrastructure lifecycle operations.

Strata is designed around extensibility without sacrificing control over execution, provider compatibility, and infrastructure state.

## 2\. Core Principles

When developing Strata, follow these principles:

- **Modularity:** Keep responsibilities separated across crates.
- **Extensibility:** Providers should be independently developed and distributed.
- **Language independence:** Providers should not be restricted to Rust.
- **Security:** Treat providers as untrusted code and restrict their execution environment.
- **Predictability:** Infrastructure operations should be deterministic and understandable.
- **Explicitness:** Avoid unnecessary implicit behavior and magic.
- **Maintainability:** Prefer straightforward implementations over unnecessary abstractions.

Do not introduce architectural complexity without a concrete requirement.

## 3\. Technology Stack

| Component | Technology |
| --- | --- |
| Primary language | Rust |
| Configuration | Starlark |
| Provider format | WebAssembly Components |
| Component runtime | Wasmtime |
| Component interface | WIT |
| Async runtime | Tokio |
| Logging and diagnostics | tracing |
| CLI | clap |
| Serialization | serde |

Prefer existing workspace dependencies instead of introducing duplicate versions or unnecessary dependencies.

## 4\. Workspace Architecture

The workspace currently contains the following crates:

| Crate | Responsibility |
| --- | --- |
| `cli` | Command-line interface |
| `engine` | Infrastructure execution orchestration |
| `provider` | Provider abstractions and definitions |
| `provider-sdk` | Provider development interface |
| `provider-runtime` | Loading and executing provider components |
| `config` | Starlark configuration processing |
| `core` | Shared foundational types and functionality |

Keep crate responsibilities isolated.

Avoid circular dependencies. Shared functionality should live in an appropriate lower-level crate rather than being duplicated.

The `examples/file-provider` directory is excluded from the workspace.

## 5\. Configuration Language

Strata uses **Starlark**, not HCL, YAML, or Terraform's configuration syntax.

The configuration language should remain declarative.

An example of the intended direction:

``` python
resource("aws", {
    "name": "example",
})
```

Configuration processing belongs in `strata-config`.

Important considerations:

- Keep parsing separate from evaluation.
- Keep evaluation separate from infrastructure execution.
- Avoid embedding provider-specific execution logic in the configuration parser.
- Preserve useful diagnostics for configuration errors.
- Do not introduce an alternative configuration language without an explicit architectural decision.

Provider schemas are intended to help validate resource configurations and support editor tooling.

## 6\. Provider Architecture

Providers are independently developed WebAssembly Components.

The provider contract is defined using WIT, allowing implementations in different programming languages.

### Provider requirements

- Providers must implement the Strata provider interface.
- Providers must communicate through their defined WIT contract.
- Providers must not require direct access to Strata's internal Rust types.
- Provider compatibility should be validated before execution.
- Provider execution must go through the provider runtime.

### Provider SDK

`strata-provider-sdk` is responsible for exposing the provider development interface.

Use generated WIT bindings rather than manually maintaining duplicate interface definitions.

`cargo-component` is an external development tool, not a Rust runtime dependency.

### Provider Runtime

`strata-provider-runtime` uses Wasmtime to load and execute provider components.

Important responsibilities include:

- Component loading.
- Interface compatibility validation.
- Component instantiation.
- Host interface implementation.
- Resource management.
- Execution limits and resource consumption controls.
- Error propagation.

Do not bypass the runtime by directly invoking provider implementation details.

### Provider schemas

Providers expose a `get_schema` operation.

The schema is represented as a JSON object. It is not necessarily JSON Schema.

This interface should remain independent of the Starlark parser.

Potential consumers include:

- Configuration validation.
- Editor integrations.
- Language Server Protocol implementations.
- Development tooling.

Do not assume the schema is only intended for validation.

## 7\. Provider Distribution

Strata is intended to support decentralized provider registries.

The registry design should avoid requiring Strata to operate a single centralized provider hosting service.

The intended direction includes:

- A `provider.json` manifest describing providers.
- Registry discovery.
- Additional registry configuration through `config.toml`.
- Provider installation and version management.

Do not introduce a mandatory centralized registry dependency.

Keep provider discovery separate from provider execution.

## 8\. Security

Security is a fundamental architectural requirement.

### WASM isolation

- Treat providers as untrusted components.
- Avoid granting unnecessary host functionality.
- Keep host imports explicit.
- Restrict filesystem and process access.
- Apply execution resource limits.
- Validate components before instantiation.

### Secrets

Strata must not expose secrets through logs, diagnostics, or ordinary output.

When implementing secret handling:

- Avoid logging raw secret values.
- Be careful when formatting errors.
- Avoid unnecessary secret copies.
- Consider zeroization where appropriate.
- Keep secret handling separate from ordinary configuration serialization.

Dotenv support is part of the intended configuration experience.

Do not silently expose environment variables to providers.

## 9\. CLI

The CLI binary is `strata-cli`.

The intended command structure includes:

| Command | Purpose |
| --- | --- |
| `init` | Initialize a Strata project |
| `validate` | Validate configuration |
| `plan` | Preview infrastructure changes |
| `apply` | Apply infrastructure changes |
| `destroy` | Destroy managed infrastructure |
| `providers` | Inspect available providers |
| `provider install` | Install a provider |
| `state list` | List managed resources |
| `state show` | Inspect resource state |
| `completions` | Generate shell completions |

Keep command implementations thin.

Business logic belongs in the appropriate library crate, not directly in CLI handlers.

## 10\. State Management

Strata maintains infrastructure state separately from configuration.

The intended local state location is:

``` text
.strata/
├── providers/
└── state.json
```

State management should prioritize:

- Consistency.
- Predictable updates.
- Resource tracking.
- Error recovery.
- Avoiding accidental state corruption.

Do not assume that configuration and state are interchangeable.

## 11\. Development Conventions

### Rust

- Prefer idiomatic Rust.
- Use the existing workspace dependency definitions.
- Avoid unnecessary cloning.
- Prefer explicit error handling.
- Use `thiserror` where appropriate for library errors.
- Use `anyhow` where appropriate for application-level errors.
- Use `tracing` for diagnostics.
- Avoid logging sensitive values.
- Keep public APIs intentional and minimal.

### Async

Use Tokio where asynchronous execution is required.

Avoid introducing unnecessary asynchronous abstractions into synchronous code.

### Serialization

Use serde for serialization and deserialization.

Keep serialized formats stable where they represent persisted state or public interfaces.

### Dependencies

Before adding a dependency:

1. Check whether an existing dependency already provides the functionality.
2. Consider whether the functionality belongs in the current crate.
3. Avoid introducing dependencies solely for convenience when a small implementation is sufficient.

## 12\. Testing

Testing should cover both individual crates and cross-crate behavior.

Prioritize:

- Unit tests for core functionality.
- Integration tests for provider loading.
- Provider interface compatibility.
- Configuration parsing and evaluation.
- Serialization and state handling.
- Error propagation.
- Security boundaries.

Provider runtime changes should be tested with actual WebAssembly Components rather than only mocked interfaces.

Keep test providers isolated from production workspace members where appropriate.

## 13\. AI Agent Instructions

When working on Strata:

1. Read the relevant crate before proposing changes.
2. Understand existing abstractions before introducing new ones.
3. Preserve established architectural decisions.
4. Do not rewrite working implementations unnecessarily.
5. Do not introduce new dependencies without justification.
6. Do not assume planned features are already implemented.
7. Do not silently change public interfaces or WIT contracts.
8. Keep changes scoped to the requested task.
9. Explain architectural trade-offs when proposing significant changes.
10. Report assumptions and incomplete work honestly.

When requirements are ambiguous, clarify them instead of inventing architectural decisions.

Prefer incremental changes over large, unrelated refactors.

## 14\. Architectural Boundaries

The following decisions should not be casually changed:

- Starlark is the configuration language.
- Providers are WebAssembly Components.
- WIT defines the provider interface.
- Wasmtime executes providers.
- Provider development should remain language-independent.
- Provider schemas are JSON objects, not necessarily JSON Schema.
- Provider distribution should support decentralized registries.
- Secrets must not leak into logs.
- Provider execution must remain isolated from unrestricted host access.

Any changes to these decisions should be treated as architectural changes and discussed explicitly.

---

*This document describes Strata's development conventions and architectural direction. It is not a complete implementation specification. Existing code takes precedence when describing actual implementation status, but discrepancies between implementation and intended architecture should be identified rather than silently ignored.*