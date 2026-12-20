# Command tasks and prerequisites

This reference describes the tool operations used by the skill and workflows.
Use `increment-versions` for version planning rather than constructing a manual
sequence from these commands.

Use `cargo release-plan version` to read JSON identifying the executable and its
supported artifact schemas, and `cargo release-plan --help` for its command
interface. The short `--version` output remains available for installation checks.
The copied skill checks schema compatibility rather than requiring an exact
package version.

Angle-bracket values below describe arguments to supply, not literal shell
input. The [integration walkthrough](../integration/local-planning.md) provides
concrete PowerShell command sequences.

## Input acquisition

Each command acquires current inputs and may reuse those observations after the required
input checks during read-only work. Keep inputs stable during
[read-only command stages](../concepts/evidence.md#keep-command-inputs-stable).
Commands acquire new inputs after their own edits or resolution and for new or relocated
workspaces. No workflow-managed cache identifier or observation-storage configuration is
needed. Ordinary Cargo/compiler caches and checker build-directory configuration remain
independent of release evidence.

Keep evidence outside Cargo's target directory if it must survive `cargo clean`.

## Release context and identity

```text
cargo release-plan release-context [--manifest-path <path>] [--config <path>]
    [--release-history <rev>] [--merge-target <rev>] [--verbose]
cargo release-plan check-publishing-identity [--verbose]
```

`release-context` reads the selected working-tree configuration and prints
the [release-context artifact](artifacts.md#release-context). It fetches the configured release branch
unless `--release-history` supplies the known history commit explicitly.
`--merge-target` identifies the intended PR target; a target already in release
history produces a null target in the output. It accepts dirty source
and does not require the configuration to match a committed file. In contrast,
`prepare-publish` requires tracked committed inputs.

`check-publishing-identity` requires GitHub Actions OIDC context but no workspace.
It exchanges and revokes a short-lived crates.io credential without uploading.
Success verifies the caller identity path, not each package's publisher grant.
Do not pass workspace configuration to this command.

## Assessment

```text
cargo release-plan report --out-dir <dir> [--release-history <rev>] [--merge-target <rev>]
    [--manifest-path <path>] [--verbose]
cargo release-plan check [--release-history <rev>] [--merge-target <rev>]
    [--manifest-path <path>] [--config <path>]
    [--format text|github] [--verify-packaging] [--verbose]
```

`report` writes `report.json` and patches for released file changes. Enumerate
the report's statuses, not the patch directory, to find every affected package.

`check` fails on missing increments, inconsistent groups, malformed/stale
workspace requirements and required public-dependency breaking propagation.
With `--config`, it also validates publication inputs offline.

Ordinary assessment uses Git and `cargo metadata --no-deps`: it does not fetch,
contact crates.io, resolve dependencies or compile.
`report`, `prepare`, `preview`, `apply` and unconfigured `check` do not require
`release_plan.toml` or workflow integration. The
[standalone workflow](../advanced/standalone.md) supplies history/target inputs
explicitly and stops at the version-increment PR.

`--verify-packaging` is an explicit audit against `cargo package --list`.
Divergences are warnings rather than changes to the check result. This probe performs
Cargo package preparation and resolution, and allows dirty trees; investigate
clean-tree divergence rather than treating it as proof that the ordinary check
performed the same work. When the workspace resolves dependencies from a Cargo registry,
the probe requires its configured registry index to be available offline.

## Prepare, choose and preview

```text
cargo release-plan prepare --output <dir> [--release-history <rev>] [--merge-target <rev>]
    [--manifest-path <path>] [--verbose]
cargo release-plan analysis-order --report <file-or-dir> [--verbose]
cargo release-plan semver-targets --report <file-or-dir> [--verbose]
cargo release-plan propose --report <file-or-dir> --decisions <decisions.json>
    --out <plan.json> [--verbose]
cargo release-plan preview --prepared <prepared.json> --plan <plan.json> --output <dir>
    [--manifest-path <path>] [--verbose]
```

`prepare` supplies a consistent lockfile and evidence for that source, using
`cargo update --offline --workspace`; it can modify the lockfile. `preview`
produces the complete version and dependency changes in a retained workspace
before recording the exact result to apply. Both commands require all configured
offline resolution inputs. When the workspace resolves dependencies from a Cargo
registry, they also require a populated local registry index cache; path-only and
vendored workspaces do not. In a fresh environment or with an uncached registry mirror,
run `cargo fetch --locked` first. If `Cargo.lock` is missing or out of date, use
`cargo fetch` instead. If an unlocked fetch creates or modifies `Cargo.lock`, rerun
`prepare` before retrying `preview` because `Cargo.lock` is a captured source input.

`analysis-order`, `semver-targets` and `propose` operate only on supplied
artifacts. A report argument can be a JSON file or a directory containing
`report.json`. They invoke neither Git nor Cargo. `analysis-order` and
`semver-targets` print JSON to stdout; `propose` writes its plan to `--out` and
prints a readable summary.

## Compatibility and publication preflight

```text
cargo release-plan check-compatibility --output <new-directory> [--manifest-path <path>]
    [--prepared <prepared.json> | --plan <resolved-plan.json>]
    [--release-history <rev>] [--merge-target <rev>]
    [--deny-findings] [--verbose]
cargo release-plan check-published [--plan <resolved-plan.json>]
    [--manifest-path <path>] [--verbose]
```

`check-compatibility` collects external API evidence without choosing semantic
decisions. Select exactly one source mode:

- `--prepared` checks the captured original prepared inputs.
- `--plan` checks a resolved preview's retained workspace.
- Without either, a fresh read-only report uses `--release-history` and optional
  `--merge-target`. These inputs cannot be combined with already-bound evidence.

It checks the selected inputs and regenerates a report from those same observations.
Assessed source, configuration and history must remain unchanged during checking.
An assessed workspace with selected contracts must have a lockfile accepted by Cargo's
default metadata resolution without changes. It never accepts detached `--report` evidence.
The regenerated report uses report/plan schema `8`.

For a resolved preview, input checks at command entry cover both the original workspace
and the retained candidate. The original
workspace must match the captured initial state or the completely applied plan;
the retained candidate must match the captured final state.

The new output directory contains `compatibility.json`, `semver-checks.log` and
the read-only report. Evidence records the checker identity, comparison versions
and sources, completed comparisons and semantic floors. An
identical-source canary verifies the checker. `check-compatibility` performs no registry
baseline lookup and does not query Cargo feeds for workspace crates; rustdoc compilation
can still resolve ordinary dependencies from the local cache or configured Cargo sources.
When no unexcluded anchored public targets remain, neither checker execution nor a baseline
worktree is required. Procedural-macro
targets are excluded before either, independently of `private-api`, and receive explicit
`unsupported-proc-macro` records. Their public version-group members remain eligible.

Operational failures do not become compatibility passes. Completed findings are
planning evidence by default; `--deny-findings` makes an insufficient increment
fail the command as well. Read `completed`, `compared` and `required_impact`,
not merely the exit code. `completed: true` can include unavailable comparisons;
read their `not_compared_reason` and retain semantic assessment of every affected package.

For a reviewed case where comparison is unavailable, repeat
`--exclude-comparison PACKAGE@VERSION=REASON` once per package selected for a supported
comparison, with a nonblank reason.
For example, `--exclude-comparison 'demo@0.5.0=anchor predecessor has no library'`.
The version must match the anchor version selected from the report.
Unknown packages, duplicate exceptions, empty reasons and version mismatches fail.
Evidence records `explicit-exclusion`, the selected version and `exclusion_reason`, not a
passing comparison. The tool checks the exact selected baseline version, but does not
verify which Cargo targets that baseline provides. If every comparison is explicitly excluded,
the checker and baseline worktrees are not created, but selected-input checks and anchor
version validation still apply.
Keep strict checking for all other packages. Do not exclude unexplained operational failures.
Require an explicit semantic decision for each excluded package; a new library still needs
assessment of its complete API and the existing CLI, behavior and feature contracts.

`check-published --plan` validates the resolved target set and fails on a
never-published or indeterminate publishable target. Non-publishable packages are
excluded. Without a plan, workspace-wide missing/unknown-package discovery is
advisory. Neither mode uploads a first version or verifies Trusted Publisher
administration.

## Inspect and apply

```text
cargo release-plan inspect-plan --plan <expanded.json> [--require-resolved]
    [--manifest-path <path>] [--verbose]
cargo release-plan verify-preview --plan <plan.json> --manifest-path <prospective-manifest>
    [--verbose]
cargo release-plan apply --plan <plan.json> [--dry-run] [--manifest-path <path>] [--verbose]
```

`inspect-plan --require-resolved` validates captured inputs and the retained
compatibility workspace, then prints publication target names and its manifest
path. Non-publishable packages are not publication targets.

`verify-preview` checks that external analysis left the prospective workspace
unchanged. It does not resolve or compile.

`apply` accepts only a resolved preview and installs its exact manifest and
lockfile edits. `--dry-run` validates those same inputs without writing.

## Prepare and publish exact versions

```text
cargo release-plan prepare-publish --source <full-commit-SHA> --output <manifest.json>
    [--manifest-path <path>] [--config <path>] [--verbose]
cargo release-plan publish registry --publication <manifest.json> --output <new-outcome.json>
    [--manifest-path <original-source-Cargo.toml>] [--dry-run] [--verbose]
cargo release-plan publish github --publication <manifest.json> --output <new-outcome.json>
    --batches <new-directory> [--manifest-path <original-source-Cargo.toml>]
    [--dry-run] [--verbose]
cargo release-plan publish binaries --publication <manifest.json> --batch <batch.json>
    --output <new-outcome.json> --artifacts <new-directory>
    [--manifest-path <original-source-Cargo.toml>] [--no-upload]
```

Preparation requires clean source with HEAD matching the full supplied SHA,
tracked configuration and Cargo inputs, a consistent lockfile, and first-parent
membership in the configured release branch. It fetches that branch but makes
no remote publication writes.

Registry publication requires the original captured source. It queries exact
availability and delegates verification and ordered uploads to Cargo. Automatic
uploads require Cargo 1.95 or later and the calling workflow's crates.io Trusted
Publisher registration with GitHub OIDC.
The Cargo floor supports stable multi-package workspace publication: one
`cargo publish` invocation accepts repeated `--package` arguments and orders
dependent uploads. It is separate from the application's compiler requirement;
revalidate that capability when changing the floor. See
[Cargo's publish reference](https://doc.rust-lang.org/cargo/commands/cargo-publish.html#package-selection).

Registry `--dry-run` reads availability without exchanging credentials or
uploading. GitHub `--dry-run` observes tags, releases and assets without writes.
Neither dry run is a completed publication outcome.

`publish github` verifies registry availability for the complete manifest before
reconciling package tags and binary releases. It writes an outcome and frozen
platform batches with relative routing paths and stable `batch_id` values.
Missing-tag failures retain original-source recovery instructions and do not
suppress independent valid work.

`publish binaries` consumes one frozen batch and its parent manifest. It
rechecks tag identity and current assets, builds each executable from the
recorded tag commit, and completes missing ZIP/checksum pairs. `--no-upload`
stages that frozen work without tag/release/asset queries or uploads, retaining
source and archive verification. Missing source objects may still be fetched
from the configured repository, requiring repository-read access.
The [binary-outcome reference](artifacts.md#binary-outcome) defines its per-item
states and completion semantics.

Every attempt needs new outcome and batch/artifact destinations. Name phase
outcomes `outcome.json` inside separate artifact subdirectories when handing
them to the final reporter. The
[publication walkthrough](../integration/publication.md) shows the complete
sequence without caller-authored batch JSON.

## Final publication reporting

```text
cargo release-plan publish report --repository <owner/repo>
    --outcomes <download-directory> --jobs <jobs.json> --output <new-report.md>
    [--publication <manifest.json>] [--no-issue]
```

Run this in the original GitHub workflow context after downloading phase
artifacts. It reads retained `outcome.json` files and the fixed current job
results, then writes Markdown and creates or updates a run-qualified failure
issue when publication is incomplete.

`--repository` identifies the GitHub repository used by the report and must match
the repository captured in a supplied valid publication manifest.

The manifest can be omitted when unavailable; the report still runs but cannot
claim complete delivery. Incomplete publication exits nonzero even when Markdown
and issue creation succeed. `--no-issue` suppresses GitHub writes only.

Retain run/attempt attribution so the reporter can enforce
[outcome identity and freshness](artifacts.md#derived-batches-and-later-outcomes).

## Paths and output

`--manifest-path` defaults to `Cargo.toml` in the current directory. For planning,
`--release-history` defaults to the branch advertised by `origin`, then `origin/main`.
Automation supplies a commit explicitly.
`release-context` is the
explicit configuration-aware acquisition operation; unlike ordinary assessment,
it fetches the configured branch when no explicit `--release-history` is supplied.

Ordinary artifact arguments resolve from the invocation directory. Publication
relative `--config` paths resolve from the selected workspace; absolute overrides
are also accepted. Publication requires the selected configuration to be tracked
inside the repository. Paths recorded in transported
publication artifacts are repository-relative, not host-absolute paths.

Requested machine output stays separate from diagnostics. `--verbose` writes
explanatory selection and validation information to stderr.

## Runtime boundaries

| Work | Prerequisites and effects |
| --- | --- |
| Identity/help | Installed executable; no workspace needed. |
| Release context | Configuration, Git and release-history access unless the caller supplies an explicit history commit; no clean-source requirement. |
| Publishing identity probe | GitHub Actions OIDC identity and crates.io exchange/revocation access; no Cargo workspace or upload. |
| Artifact-only planning | Supported report/decision artifacts; no checkout or network. |
| Ordinary assessment | Git history, work tree and Cargo metadata; offline and no resolution. |
| Preparation/preview | Cargo and all configured offline inputs; registry-resolving workspaces also need a populated registry index cache; can change the relevant lockfile. |
| External API checking | Compatible checker/compiler and local Git anchors; can compile and resolve ordinary Cargo dependencies from configured sources. |
| Publication preflight | Registry reads; plan-scoped checks fail closed, workspace discovery is advisory. |
| Publication preparation | Clean merged source, Git/Cargo, configuration and release-branch access; private repositories require GitHub authentication. |
| Live registry work | crates.io access, supported Cargo, registered caller OIDC identity and package verification prerequisites. |
| Native binaries | Native runner and source toolchain/build dependencies; ZIP creation is built in, and upload authority is separate from compilation. |
| Final report | Retained outcomes, current job results and GitHub run context; issue writes unless `--no-issue`. |

Do not treat the compiler used to install the controller, Cargo's publication
runtime floor and a tagged source's toolchain as one interchangeable requirement.
