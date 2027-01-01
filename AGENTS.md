# Strata — Agent Development Guidelines

## 1. Project Overview

Strata is a declarative infrastructure orchestration engine written in Rust.

It provides a modular infrastructure management system built around:

- **Starlark:** Declarative configuration language.
- **WebAssembly Components:** Provider execution and distribution format.
- **Wasmtime:** WebAssembly component runtime.
- **WIT:** Language-neutral provider interface.
- **Tokio:** Asynchronous execution.
- **Serde:** Serialization and deserialization.
- **Tracing:** Structured logging and diagnostics.

Strata aims to provide predictable infrastructure execution while allowing independently developed providers to integrate through a stable interface.

These guidelines describe the intended architecture and development conventions. They are not a complete implementation specification.

**Existing implementation takes precedence when determining current behavior.** Identify discrepancies between implementation and intended architecture rather than silently assuming either is correct.

---

## 2. Development Philosophy

Strata prioritizes the following principles:

| Principle | Expectation |
|---|---|
| Modularity | Keep responsibilities separated across crates. |
| Extensibility | Support independently developed providers. |
| Language independence | Do not couple providers to Rust. |
| Security | Treat providers as untrusted code. |
| Predictability | Make execution behavior explicit and deterministic. |
| Maintainability | Prefer straightforward implementations. |
| Compatibility | Preserve established interfaces and serialized formats. |

### General rules

- Prefer existing implementations over introducing replacements.
- Avoid unnecessary abstractions and indirection.
- Do not introduce architectural complexity without a concrete requirement.
- Avoid speculative features and premature generalization.
- Prefer small, focused changes.
- Do not duplicate functionality already provided by existing dependencies.
- Preserve established project conventions unless there is a clear reason to change them.

**Do not refactor unrelated code while implementing a requested feature or fixing a bug.**

---

## 3. Workspace Architecture

The workspace currently contains the following crates:

| Crate | Responsibility |
|---|---|
| `cli` | Command-line interface and user interaction. |
| `engine` | Infrastructure orchestration and execution. |
| `provider` | Provider abstractions and definitions. |
| `provider-sdk` | Provider development interface. |
| `provider-runtime` | WebAssembly provider loading and execution. |
| `config` | Starlark configuration processing. |
| `core` | Shared foundational types and functionality. |

The `examples/file-provider` directory is excluded from the workspace.

### Crate boundaries

- Keep business logic inside its appropriate library crate.
- Keep CLI handlers thin.
- Avoid circular dependencies.
- Shared types should live in an appropriate lower-level crate.
- Do not introduce dependencies between crates without understanding their existing dependency graph.
- Avoid duplicating types or functionality across crates.

Before moving functionality between crates, understand which existing components depend on it.

---

## 4. Configuration Language

Strata uses **Starlark** as its configuration language.

Do not introduce HCL, YAML, or another configuration language as an alternative.

Configuration processing belongs in `strata-config`.

### Configuration pipeline

Keep the following responsibilities conceptually separate:

1. **Parsing:** Convert source files into Starlark syntax representations.
2. **Evaluation:** Execute Starlark configuration and collect declarations.
3. **Validation:** Validate configuration against provider schemas.
4. **Resolution:** Resolve references between declared resources and data sources.
5. **Execution:** Pass validated declarations to the infrastructure engine.

The implementation may combine some internal operations where appropriate, but their responsibilities must remain clear.

### Configuration requirements

- Preserve source locations for diagnostics.
- Provide useful errors for invalid configuration.
- Avoid embedding provider-specific execution logic in the parser.
- Keep evaluation independent of infrastructure execution.
- Preserve declarative configuration semantics.
- Avoid introducing implicit behavior that makes execution difficult to understand.

### Starlark integration

When modifying the Starlark integration:

- Understand the existing value representations and namespace implementations.
- Preserve correct Starlark value semantics.
- Handle references between resources and data sources consistently.
- Avoid unnecessary conversions between Starlark values and JSON.
- Keep heap lifetimes and value ownership explicit.
- Ensure evaluation errors retain useful source information.

Do not replace the existing evaluation architecture without first identifying a concrete limitation or defect.

### Resource schemas

Providers expose schemas through `get_schema`.

Schemas are represented as JSON objects and are not necessarily JSON Schema documents.

They may be consumed by:

- Configuration validation.
- Resource attribute inspection.
- Editor integrations.
- Language Server Protocol implementations.
- Development tooling.

Keep schema processing independent of the Starlark parser.

Do not assume schema functionality exists exclusively for validation.

### Starlark syntax reference

Strata uses Starlark for declarative infrastructure configuration.

Agents must preserve the established configuration API and must not invent new syntax without an explicit requirement.

#### Resource declarations

Resources are declared using `resource()`.

```python
resource("local_file", "example", {
    "filename": "example.txt",
    "content": "Hello, Strata!",
})
```

Arguments:

1. Resource type.
2. Resource name.
3. Resource configuration dictionary.

#### Data source declarations

Data sources are declared using `data_source()`.

```python
data_source("local_file", "existing", {
    "filename": "example.txt",
})
```

Data sources represent externally managed or provider-retrieved information.

They are distinct from managed resource declarations.

#### Resource references

Declared resources can be referenced using their resource type and name.

```python
resource("incus_profile", "web", {
    "name": "web",
})

resource("incus_instance", "example", {
    "profiles": [incus_profile.web.name],
})
```

Resource references should resolve against the appropriate declared resource namespace.

Do not confuse resource namespaces with data-source namespaces.

#### Data source references

Data source results are accessed through the `data` namespace.

```python
data_source("local_file", "existing", {
    "filename": "example.txt",
})

content = data["local_file"]["existing"]["content"]
```

Data source references must resolve against evaluated data-source results.

#### Environment variables and secrets

Strata provides configuration helpers for environment access and secret handling.

```python
region = env("AWS_REGION")

credentials = secret(env("AWS_SECRET_ACCESS_KEY"))
```

Secret values must retain their sensitive-value semantics throughout configuration processing and must not be exposed through ordinary logging or diagnostics.

#### Configuration expressions

Starlark supports ordinary language constructs, including:

- Variables.
- Lists and dictionaries.
- Functions.
- Conditional expressions.
- Loops.
- String formatting.
- Attribute access.
- Dictionary indexing.

Prefer native Starlark functionality over introducing custom configuration syntax.

#### Syntax guidelines

- Keep configuration declarative.
- Prefer readable resource declarations.
- Use dictionaries for provider configuration.
- Use references instead of duplicating resource attributes.
- Avoid embedding execution logic in configuration.
- Do not introduce HCL-specific constructs.
- Do not assume Terraform syntax is automatically valid Starlark syntax.

The examples describe the intended configuration API. When implementation details differ, inspect the actual registered Starlark functions and tests before modifying them.

---

## 5. Provider Architecture

Providers are independently developed WebAssembly Components.

Their interface is defined using WIT, allowing implementations in different programming languages.

### Provider contract

- Providers must implement the Strata provider interface.
- Communication must use the established WIT contract.
- Providers must not depend on internal Strata Rust types.
- Compatibility must be validated before execution.
- Provider execution must go through `strata-provider-runtime`.

Do not bypass the provider runtime or invoke provider implementation details directly.

### Provider SDK

`strata-provider-sdk` exposes the provider development interface.

Requirements:

- Use generated WIT bindings.
- Avoid manually maintaining duplicate interface definitions.
- Keep the SDK independent of internal engine implementation details.
- Keep provider development language-independent.

`cargo-component` is an external development tool, not a Rust runtime dependency.

### Provider runtime

`strata-provider-runtime` is responsible for loading and executing provider components using Wasmtime.

Its responsibilities include:

- Component loading.
- Interface compatibility validation.
- Component instantiation.
- Host interface implementation.
- Resource management.
- Execution limits.
- Error propagation.

Provider runtime changes should preserve the isolation boundary between providers and the host application.

---

## 6. Provider Distribution

Strata supports a decentralized provider distribution model.

The architecture should not require a single centralized provider hosting service.

The intended distribution model includes:

- `provider.json` manifests.
- Registry discovery.
- Additional registry configuration through `config.toml`.
- Provider installation.
- Provider version management.

Keep provider discovery separate from provider execution.

Do not introduce a mandatory centralized registry dependency.

Registry implementations should remain replaceable without changing provider execution semantics.

---

## 7. Security

Security is a fundamental architectural requirement.

### WebAssembly isolation

Treat providers as untrusted code.

- Grant only explicitly required host capabilities.
- Avoid unnecessary filesystem access.
- Avoid unrestricted process access.
- Keep host imports explicit.
- Validate components before instantiation.
- Apply execution resource limits.
- Avoid exposing internal application state to providers.

Do not silently expand provider permissions.

Any change to the provider security model must be explicitly justified.

### Secrets

Secrets must not appear in:

- Logs.
- Diagnostics.
- Ordinary CLI output.
- Debug representations.
- Persisted state unless explicitly required and protected.

When implementing secret handling:

- Avoid logging raw secret values.
- Avoid unnecessary secret copies.
- Consider zeroization where appropriate.
- Handle errors without exposing sensitive information.
- Keep secret values distinguishable from ordinary configuration values.

Dotenv support is part of the intended configuration experience.

Environment variables must not automatically become available to providers.

Provider access to environment variables must be explicit and controlled.

---

## 8. Infrastructure State

Strata maintains infrastructure state separately from configuration.

The intended local project structure is:

```text
.strata/
├── providers/
└── state.json
```

State management must prioritize:

- Consistency.
- Predictable updates.
- Resource tracking.
- Error recovery.
- Serialization compatibility.
- Protection against accidental corruption.

Configuration describes the desired infrastructure.

State describes infrastructure information maintained by Strata.

Do not treat configuration and state as interchangeable.

When modifying state structures:

- Consider backward compatibility.
- Preserve existing resource information.
- Handle missing or malformed state explicitly.
- Avoid partially writing corrupted state.
- Add tests for serialization and deserialization.

Do not change the persisted state format casually.

---

## 9. CLI

The CLI binary is `strata-cli`.

The intended command structure includes:

| Command | Purpose |
|---|---|
| `init` | Initialize a Strata project. |
| `validate` | Validate configuration. |
| `plan` | Preview infrastructure changes. |
| `apply` | Apply infrastructure changes. |
| `destroy` | Destroy managed resources. |
| `providers` | Inspect available providers. |
| `provider install` | Install a provider. |
| `provider delete` | Delete an installed provider. |
| `state list` | List managed resources. |
| `state show` | Inspect resource state. |
| `completions` | Generate shell completions. |

Keep command implementations thin.

The CLI should handle:

- Argument parsing.
- User interaction.
- Output formatting.
- Invocation of library functionality.

Business logic belongs in the appropriate library crate.

Preserve consistent error reporting and user-facing diagnostics.

### Provider management

Provider management is handled through the `provider` command group.

Provider management must remain separate from provider execution.

- Provider installation and deletion should use existing provider management abstractions.
- Do not introduce provider lifecycle logic directly into CLI handlers.
- Provider deletion must account for installed provider files and metadata.
- Avoid accidentally modifying unrelated providers or project state.
- Preserve appropriate error handling when providers cannot be installed or deleted.

---

## 10. Rust Development Conventions and Coding Style

Strata should use straightforward, idiomatic Rust.

The preferred style emphasizes readability, explicit behavior, composability, and maintainability over abstraction-heavy designs.

### General conventions

- Prefer small, focused functions.
- Use descriptive names.
- Keep related functionality together.
- Prefer structs and enums for modeling domain concepts.
- Use traits when they provide a meaningful interface or abstraction.
- Prefer composition over unnecessary inheritance-like designs.
- Avoid excessive generic parameters and trait bounds.
- Avoid unnecessary wrapper types.
- Do not introduce abstractions for hypothetical future requirements.

### Control flow

Prefer explicit control flow over clever expressions.

- Use intermediate variables when they make operations easier to understand.
- Avoid excessively dense chains of combinators.
- Prefer straightforward `match` expressions when multiple branches require meaningful logic.
- Avoid deeply nested conditional expressions.
- Keep error paths visible and understandable.

Do not sacrifice readability for fewer lines of code.

### Error handling

Error handling should be explicit and consistent.

- Use `thiserror` for structured library errors where appropriate.
- Use `anyhow` for application-level error propagation where appropriate.
- Use `.context()` and `.with_context()` when additional diagnostic information is useful.
- Prefer `?` over repetitive error matching when no special handling is required.
- Avoid `unwrap()` and `expect()` in production execution paths.
- Do not discard errors merely to simplify control flow.

Errors should retain enough context to identify the failing operation.

### Logging and diagnostics

Use `tracing` for structured logging.

Prefer structured fields over manually formatted log messages.

Use appropriate log levels:

- `error`: Operations that failed.
- `warn`: Recoverable problems or unexpected conditions.
- `info`: Significant lifecycle events.
- `debug`: Execution details useful during investigation.
- `trace`: Fine-grained diagnostic information.

Use `miette` where appropriate for user-facing diagnostics, particularly configuration errors with source locations.

Logging and diagnostics serve different purposes. Do not replace structured errors with log messages.

### Ownership and memory management

- Prefer borrowing when ownership is unnecessary.
- Avoid unnecessary `.clone()` calls.
- Use `Arc` when shared ownership is actually required.
- Use interior mutability only when justified.
- Keep ownership boundaries understandable.
- Avoid introducing synchronization primitives without a concrete concurrency requirement.

### Asynchronous Rust

Use Tokio for asynchronous execution where required.

- Keep synchronous operations synchronous.
- Avoid unnecessary async traits and wrapper layers.
- Do not block asynchronous execution paths.
- Keep runtime ownership explicit.
- Avoid unnecessary task spawning.

### Code organization

Prefer implementations that are easy to navigate.

- Keep modules focused on related responsibilities.
- Avoid excessively large functions.
- Avoid splitting simple functionality across unnecessary modules.
- Keep public APIs minimal.
- Prefer existing workspace conventions over introducing new organizational patterns.

### Formatting

Use standard Rust formatting through `cargo fmt`.

Prefer conventional Rust formatting and naming conventions.

Do not introduce custom formatting conventions without a concrete reason.

### Overall style

The preferred implementation style is:

**Explicit, composable, straightforward Rust with minimal unnecessary abstraction.**

Code should be easy to understand without requiring extensive documentation to explain its control flow.

---

## 11. Dependencies

Before introducing a dependency:

1. Check whether an existing workspace dependency provides the functionality.
2. Determine whether the functionality belongs in the current crate.
3. Consider implementation complexity and maintenance cost.
4. Check compatibility with the existing workspace.
5. Justify the dependency when proposing the change.

Prefer workspace-managed dependency versions.

Do not introduce duplicate dependency versions unnecessarily.

Avoid dependencies added solely for minor convenience when a small, maintainable implementation is sufficient.

---

## 12. Testing

Tests should cover individual crates and cross-crate behavior.

Prioritize:

- Core functionality.
- Configuration parsing and evaluation.
- Resource and data-source resolution.
- Provider schema validation.
- Provider loading and execution.
- WIT interface compatibility.
- Serialization and state handling.
- Error propagation.
- Security boundaries.

### Testing requirements

- Add regression tests for bug fixes.
- Test failure cases as well as successful execution.
- Preserve existing tests.
- Do not weaken assertions to make failing tests pass.
- Do not replace meaningful integration tests with mocks unnecessarily.
- Use actual WebAssembly Components when testing provider runtime behavior.

Provider runtime changes should be tested against actual components rather than relying exclusively on mocked interfaces.

Keep test providers isolated from production workspace members where appropriate.

When a complete integration test is not possible, document the limitation explicitly.

---

## 13. Agent Workflow

Agents working on Strata must follow an incremental development workflow.

### Before implementation

1. Read the relevant crate and its existing implementation.
2. Identify the affected types, functions, and call sites.
3. Understand the existing execution flow.
4. Check related tests.
5. Identify architectural boundaries that could be affected.
6. Determine the smallest reasonable change.

Do not propose or implement changes based solely on function names, isolated snippets, or assumptions about the architecture.

### During implementation

- Keep changes scoped to the requested task.
- Preserve existing public APIs unless a change is required.
- Prefer extending existing implementations over replacing them.
- Avoid unrelated cleanup and refactoring.
- Do not introduce speculative abstractions.
- Do not silently modify WIT contracts.
- Do not introduce new dependencies without justification.
- Preserve existing diagnostics and error behavior where possible.

### Refactoring

Refactoring must have a clear purpose.

Before replacing an existing implementation:

- Explain what is wrong with the current implementation.
- Identify the limitations being addressed.
- Consider whether a smaller change would solve the problem.
- Preserve existing behavior unless intentionally changing it.
- Ensure regression tests cover affected behavior.

**A rewrite is not inherently better than an incremental correction.**

### After implementation

1. Run formatting checks.
2. Run relevant tests.
3. Run affected crate tests.
4. Run workspace checks when practical.
5. Review the final diff.
6. Report incomplete work and known limitations.

Never claim tests passed unless they were actually executed successfully.

---

## 14. AI Agent Boundaries

Agents are expected to assist with implementation, investigation, and maintenance without introducing unnecessary architectural changes.

### Expected behavior

Agents should:

- Explain unfamiliar code paths before modifying them.
- Identify the actual source of a reported defect.
- Distinguish confirmed findings from hypotheses.
- Propose minimal, targeted changes.
- Explain non-obvious implementation decisions.
- Identify missing test coverage.
- Report assumptions and limitations.
- Preserve the developer's established architectural decisions.

### Prohibited behavior

Agents must not:

- Rewrite entire modules when a localized fix is sufficient.
- Replace working implementations without justification.
- Introduce abstractions merely to make code appear cleaner.
- Invent requirements or silently make architectural decisions.
- Change public interfaces without explaining the consequences.
- Remove tests to accommodate an implementation.
- Hide warnings, errors, or incomplete work.
- Claim an implementation is correct without sufficient verification.

### Ambiguous requirements

When requirements are unclear or multiple architectural approaches are possible, explain the alternatives and request clarification before making significant changes.

Do not invent architectural requirements to fill gaps.

---

## 15. Architectural Decisions

The following decisions are established architectural boundaries:

| Decision | Established direction |
|---|---|
| Configuration language | Starlark |
| Provider format | WebAssembly Components |
| Provider interface | WIT |
| Component runtime | Wasmtime |
| Provider development | Language-independent |
| Provider schemas | JSON objects, not necessarily JSON Schema |
| Provider distribution | Decentralized registries |
| Local state | `.strata/state.json` |
| Provider security | Explicit capabilities and isolation |
| Secret handling | Secrets must not leak into logs or diagnostics |

Changes to these decisions must be treated as architectural changes.

They require explicit discussion and justification rather than being introduced as incidental implementation details.

---

## 16. Final Development Principle

Strata should remain understandable, maintainable, and predictable as it grows.

Prefer a small implementation that is understood and tested over a sophisticated implementation that introduces unnecessary complexity.

**Understand first. Change deliberately. Test thoroughly. Keep it simple. Document implementations with detailed, meaningful comments and doctests that explain behavior, invariants, edge cases, and usage—not comments that merely restate what the code already says.**