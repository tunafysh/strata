<p align="center">
  <img src="https://strata.tunafysh.dev/logo-dark.svg" alt="Strata logo" width="180">
</p>

# Strata

**Infrastructure orchestration, built in Rust.**

Strata started with a small frustration: Terraform didn't have native `.env` support.

I wanted a simpler way to manage environment variables alongside my infrastructure configuration. What started as an experiment to solve that problem eventually turned into something considerably bigger.

Strata is an infrastructure orchestration engine written in Rust, using [Starlark](https://github.com/bazelbuild/starlark) as its configuration language. It supports both native WebAssembly providers and existing Terraform providers.

It's not trying to reinvent infrastructure. It's an attempt to make working with it a little less frustrating.

## Features

- **Starlark configuration** — Write infrastructure definitions in a familiar, programmable configuration language.
- **Environment variables** — Load `.env` files and access environment variables directly from your configuration.
- **WASM providers** — Build native Strata providers using WebAssembly components.
- **Terraform compatibility** — Reuse existing Terraform providers through the Terraform Plugin Protocol.
- **State management** — Track infrastructure resources and data sources through project state.
- **Provider registry** — Discover, install, and manage providers through registries.
- **Async execution** — Provider operations run asynchronously, without blocking the engine's runtime.

## Installation

There are several ways to install Strata.

### Linux / macOS

```bash
curl -fsSL https://strata.tunafysh.dev/install | bash
```

### Windows

```powershell
irm https://strata.tunafysh.dev/install | iex
```

>[!NOTE]
>The installation URL is an endpoint that automatically detects your shell and serves the appropriate installation script.
>
>If you're privacy-conscious, you're welcome to inspect the scripts before running them. They're publicly available in here.
>
>No funny business. I've got better things to do anyway. :D
>
>[bash](install.sh) [pwsh](install.ps1)

### Cargo

If you have the Rust toolchain installed:

```bash
cargo install --git https://github.com/tunafysh/strata strata-cli
```

### Prebuilt binaries

You can also grab prebuilt binaries from the [GitHub Releases](https://github.com/tunafysh/strata/releases) page.

## Getting started

Create a project directory:

```bash
mkdir my-infrastructure
cd my-infrastructure
```

Create a `main.strata` file:

```python
resource("local_file", "hello", {
    "filename": "hello.txt",
    "content": "Hello from Strata!"
})
```

If you're using environment variables, you can create a `.env` file:

```dotenv
ENVIRONMENT=development
APP_NAME=my-app
```

Access them from your configuration:

```python
resource("local_file", "config", {
    "filename": "config.txt",
    "content": env("APP_NAME")
})
```
or as a secret

```python
resource("local_file", "config", {
    "filename": "config.txt",
    "content": secret("APP_NAME") # it will be censored even in logs.
})
```

Resources default to destroy-before-create when a provider requires replacement. Set `create_before_destroy = True` to create the replacement first:

```python
resource("azurerm_linux_virtual_machine", "web", {
    "name": "web-server",
    "size": "Standard_B1s"
}, create_before_destroy = True)
```

This option affects replacement ordering only; existing resource declarations continue to default to `False`.

### Data Sources

Strata supports data sources for reading existing infrastructure or external data without managing it as a resource.

Validate your configuration and preview the changes:

```bash
strata validate
strata plan
```

When everything looks good:

```bash
strata apply
```

## How it works

Strata evaluates your Starlark configuration, resolves the requested providers, and coordinates their operations.

Providers are responsible for interacting with the infrastructure they manage. Strata handles configuration evaluation, execution coordination, and state management.

There are two provider implementations.

### Native WASM providers

Strata supports providers built as WebAssembly components.

They communicate with the engine through the Strata provider interface and run within a WebAssembly environment.

This makes it possible to build and distribute providers independently of the engine.

### Terraform providers

You don't have to abandon the Terraform ecosystem to use Strata.

Strata supports existing Terraform providers through the Terraform Plugin Protocol, allowing you to reuse providers without rewriting them for Strata.

Both provider types are integrated into the same orchestration workflow.

## Configuration

Strata projects use `main.strata` as their configuration entry point.

A configuration is written in Starlark, allowing you to use variables, functions, and other language features instead of relying exclusively on declarative HCL blocks.

A basic resource declaration looks like this:

```python
resource("local_file", "example", {
    "filename": "example.txt",
    "content": "Managed by Strata"
})
```

Data sources are supported as well:

```python
data_source("local_file", "existing", {
    "filename": "example.txt"
})
```

Their values and created resources can be accessed through the `data` namespace.
```python
content = data["local_file"]["existing"]["content"]

```

## Providers

Providers extend Strata's capabilities by implementing resource and data source operations.

Provider installation and management are handled through the CLI.

```bash
strata providers
```

Provider registries are configurable, and installed providers are maintained within the project environment.

Install Strata and Terraform providers with the same command. Strata resolves the provider runtime from the configured registry metadata:

```bash
strata providers install hashicorp/local
strata providers install hashicorp/azurerm
strata providers delete hashicorp/local
```

State commands inspect or edit Strata's local state. `state rm` only forgets the address and does not destroy the remote resource. Data sources are evaluated during planning and are not stored as managed state resources.

```bash
strata state list
strata state show local_file.example
strata state pull
strata state rm local_file.example
```

For more information about developing providers, see the [documentation](https://strata.tunafysh.dev).

## CLI reference

| Command | Description |
|---|---|
| `strata validate` | Validate project configuration |
| `strata plan` | Preview infrastructure changes |
| `strata apply` | Apply infrastructure changes |
| `strata destroy` | Destroy managed infrastructure |
| `strata providers` | List installed providers (`install` / `delete` manage installations) |
| `strata state` | Display state subcommands and usage |
| `strata state list` | List managed resources |
| `strata state show <address>` | Inspect one state record |
| `strata state rm <address>` | Remove a state record without destroying infrastructure |
| `strata state pull` | Print serialized state JSON |

For the complete list of commands and options:

```bash
strata --help
```

## Project structure

A typical Strata project looks something like this:

```text
my-infrastructure/
├── main.strata
├── .env
└── .strata/
    ├── config.toml
    ├── providers/
    ├── state.json
    └── terraform-providers/
```

The `.strata` directory contains project-specific configuration and installed providers. The state file tracks managed infrastructure.

**Don't commit secrets or sensitive environment files to version control.**

## Documentation

Want to learn more?

- [Documentation](https://strata.tunafysh.dev/docs)
- [GitHub Repository](https://github.com/tunafysh/strata)
- [Issue Tracker](https://github.com/tunafysh/strata/issues)
- [Releases](https://github.com/tunafysh/strata/releases)

## Contributing

Strata is an independent open-source project, and contributions are welcome.

Found a bug? Have an idea? Something not working as expected?

Feel free to open an issue or submit a pull request.

## License

See [LICENSE](LICENSE) for licensing information.
