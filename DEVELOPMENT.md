# The basics

This is a multiplatform project supporting both Windows and Linux. Development of the Linux
functionality takes place in a Windows Subsystem for Linux (WSL) virtual machine.

See `rust-toolchain.toml` for the required stable Rust toolchain version. The `nightly` toolchain
is also required for some development tooling.

Just requires a working directory whose path can be represented as UTF-8. Choose such a path
for the checkout shared by Windows and WSL. If your checkout path does not meet this requirement,
move or re-clone the repository before running the setup commands.

# Development environment setup (Windows)

Prerequisites:

* Windows 11
* Visual Studio 2022 with workload "Desktop development with C++"
* Optionally, Visual Studio Code with extensions:
    * C/C++
    * rust-analyzer
    * vscode-just
    * WSL
* PowerShell 7.6 or later
* Node.js with npm (used to install and run the Azurite Azure Blob emulator for `just test-azurite`)
* `rustup toolchain install` to install Rust development tools based on `rust-toolchain.toml`
* (Only if publishing releases) GitHub CLI + `gh auth login`

Setup:

1. Clone the repo to a directory of your choosing.
1. Open a terminal in the repo root.
1. Execute `git config --local include.path ./.gitconfig` to attach the repo-specific Git configuration.
1. Execute `pwsh -File scripts\setup\install-just.ps1` to bootstrap the pinned `cargo-binstall` and `just` binaries.
1. Execute `just install-tools` to install development tools.

The bootstrap verifies a pinned checksum before running `cargo-binstall`; it does not compile
it or change execution policy. The Cargo bin directory must be on PATH (normally configured
by rustup). Tool installation prefers publisher binaries and retains source fallback, so the
C++ build tools remain prerequisites. See [development tool installation](docs/build-and-tooling.md#development-tool-installation)
for the trust policy and source-build troubleshooting.

# Development environment setup (Linux)

Prerequisites:

* Ubuntu 24 installed in WSL
* `sudo apt install -y git git-lfs build-essential cmake gcc make curl libssl-dev pkg-config valgrind`
* Git LFS setup: `git lfs install`
* [PowerShell 7.6 or later](https://learn.microsoft.com/en-us/powershell/scripting/install/install-ubuntu?view=powershell-7.6):
  ```bash
  # Download and install Microsoft package repository
  wget -q "https://packages.microsoft.com/config/ubuntu/$(lsb_release -rs)/packages-microsoft-prod.deb"
  sudo dpkg -i packages-microsoft-prod.deb
  sudo apt update
  sudo apt install -y powershell
  ```
* `rustup toolchain install` to install Rust development tools based on `rust-toolchain.toml`
* Node.js with npm (used to install and run the Azurite Azure Blob emulator for `just test-azurite`)
* If first time Git setup, execute `git config --global credential.helper "/mnt/c/Program\ Files/Git/mingw64/bin/git-credential-manager.exe"` to setup authentication flow

Setup:

1. Navigate to repo shared with Windows host (under `/mnt/c/`). Do not create a separate clone of the repo for Linux.
1. Execute `pwsh -File scripts/setup/install-just.ps1` to bootstrap the pinned `cargo-binstall` and `just` binaries.
1. Execute `just install-tools` to install development tools.
1. Optionally, open Visual Studio Code via `code .` and install its development extensions:
    * C/C++
    * rust-analyzer

# Building and validating

Run the workspace's `just` commands from a terminal in the repository root, whether you
use Visual Studio Code or another editor:

```text
just build
just test
just test-docs
just validate-local
```

`just test` runs tests other than doctests; `just test-docs` runs doctests separately.
`just validate-local` runs the shallow validation suite. Run
`just validate-deep-local` for deep validation on the current platform; it does not
implicitly rerun shallow validation.

To scope package-aware commands, put the package selection first, for example
`just package="cpulist many_cpus" validate-local`. On Windows, run the corresponding
Linux commands through WSL as well when validating platform-specific changes.
See [build and tooling](docs/build-and-tooling.md) for command details and platform guidance.

# Triaging issues

The [Triage guide](docs/triage.md) collects issue-specific troubleshooting procedures,
including how to recognize a failure, recover within defined limits and gather evidence
when investigation is needed.

# Scheduled deep validation and Local App remediation

The [scheduled-validation chapter](docs/scheduled-validation.md) describes nightly
deep checks, readable failure reports, issue triage and repair PR follow-up.
Humans and Local App agents use the same GitHub issues, claims and linked PRs.
Setup is reproducible from `.github\prompts\setup-scheduled-remediation.prompt.md`;
entries remain disabled until explicitly enabled by the operator.

PR/push workflows stay shallow, while scheduled workflows own recurring deep checks.
Repair authors run the relevant [local deep checks](#building-and-validating) and link
their results for review.
The ordinary `just test-scripts` and `just validate-scripts` commands cover the
workflow helpers. The App uses supported native operations and no local
coordination database. See the chapter for setup and GitHub issue handoffs.

# Testing Azure functionality

The `cargo-bench-history` package has an Azure Blob storage backend. Its tests are
special: they are **not** exercised by `just test`, because they need
either a local storage emulator or a real cloud account that an ordinary test run cannot assume
is present. Under `just test` these tests self-skip (no emulator is started), so they never break
a normal test run. To actually exercise them, use one of the dedicated recipes below.

There are two flavours:

* **Azurite (emulator) tests** run against a local [Azurite](https://github.com/Azure/Azurite)
  Blob emulator. `just install-tools` installs Azurite (via npm), and `just test-azurite` starts
  the emulator, runs the tests against it, and stops the emulator afterward — including on failure.
  If an emulator is already running on the default port, the recipe reuses it and leaves it running.
* **Real-Azure tests** run against a real Azure Storage account to exercise the Microsoft Entra ID
  authentication path that the emulator does not cover. Run them with `just test-azure` after
  `az login`. They are opt-in and self-skip unless explicitly enabled.

For account provisioning and the gating environment variables, see `infra/azure-bench-history-test/` and
the `packages/cargo-bench-history/AGENTS.md` testing notes.