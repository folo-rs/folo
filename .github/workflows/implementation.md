# GitHub workflows implementation

This guide maps the workflow design to the repository tools that implement it. User-visible
CI behavior and design tenets are in [design.md](design.md); command flags and step details stay
with the commands and workflow jobs.

## Workflow events and orchestration

GitHub cron times are UTC. Local App schedules are configured separately using
the installed App's scheduling controls.

| Workflow | What starts it | Responsibility |
|---|---|---|
| `deep-validation.yml` / **Deep validation** | Approximately every five days at 18:00 UTC (day-of-month cron step), or no-input manual dispatch on `main`. | Execute full standard and deep main-branch validation, preserve diagnostics and report failures within one run. |
| `standard-validation.yml` / **Standard validation** | Push to `main`, PR opened/synchronized/reopened/ready for review, or a reusable call from Deep validation. | Shallow checks feeding the single required `required-checks` result. |
| `merge-queue-validation.yml` / **Merge queue validation** | Merge-group checks requested for `main`. | Full-workspace dev Clippy, formatting and version readiness feeding `required-checks`. |
| `pr-bench-history.yml` / **PR Benchmark history** | PR opened/synchronized/reopened; closed events cancel without collecting. | Production-backed PR collection and combined analysis/publication for same-repository PRs. |

```text
Deep validation on main: plan -> standard + deep checks -> report failures -> run report issue

Local App triage -> run report -> existing or new problem issues
Local App repair -> claimed problem issue -> PR -> human review and merge

PR / main push -> Standard validation -> required-checks
Merge queue -> Merge queue validation -> required-checks
```

Hosted reporting does not invoke AI or wait for triage. App automations discover
work through ordinary GitHub issues. Closing a triaged run report is independent
of resolving its linked problems. A merged repair closes its issue through the
normal PR relationship, not a main-push confirmation workflow.

Standard validation and its close companion share the `standard-validation-`
ref-specific concurrency group. The merge-blocking job/check name and ruleset
target are exactly `required-checks`.

## Development tool bootstrap and caching

`setup-environment` restores caches before invoking `scripts/setup/install-just.ps1`
and then the ordinary `just install-tools` recipe. Both use the same verified binstall
bootstrap and publisher-first policy as local development. The bootstrap retries a failed
download or checksum verification once, then fails setup if the retry fails; extraction and
execution remain single-attempt operations. Bootstrap constants are loaded through
`scripts/utility/Constants.psm1`, also used by the pre-setup benchmark canary. See
[development tool installation](../../docs/build-and-tooling.md#development-tool-installation).

The shared development-tool cache owns Cargo-installed executables and their `.crates.toml`,
`.crates2.json` and `binstall` metadata, which record installed versions and Git revisions
so restored tools can be reused or reconciled. It excludes rustup proxies. Its key includes
the platform, runner image and checked-out commit. The commit covers every tracked
installation input without maintaining a separate file list, including historical checkouts
whose revision differs from the workflow event's SHA. A same-image fallback restores an
earlier snapshot, and installation always reconciles the exact pins before use.
This trades a fresh archive and branch-scoped cache entry per commit for complete input
coverage; restored matching tools do not need another download or compilation. These entries
share the repository cache budget with build artifacts and toolchains, so the additional
snapshots can evict other useful caches. Input-list maintenance is avoided at this storage
and upload cost, rather than by treating a cache hit as proof that installation can be skipped.
This cache is separate from `rust-cache`, whose binary caching is disabled, so changing
a tool pin does not discard workspace compilation artifacts. Standalone lint tools and
Bicep retain their independent caches.

Derive the cached executable inventory from `scripts/setup/install-just.ps1` and
`just install-tools`, not from everything found in a runner's Cargo bin directory.
Cargo subcommands match `cargo-*`; package executables without that prefix need their
own entries. Cargo's installation records identify package-owned binaries.
`cargo-clippy`, `cargo-fmt` and `cargo-miri` instead dispatch through rustup to components
of the selected toolchain, so the wildcard excludes them. When an installer adds a
package or a rustup component, apply that ownership rule and check whether its executable
name matches the wildcard. Keep Cargo/binstall registration data with their binaries so
restoration cannot separate an executable from the version/revision used to reconcile it.

Book jobs install into a separate Cargo install root and cache that entire root, including
the binaries and registration metadata, after shared setup. Only book jobs populate this
cache, so ordinary setup jobs cannot reserve its immutable key before book tools exist.
Its key follows the same platform/image/commit policy. The install step selects this root
without changing Cargo's registry home and adds its `bin` directory to subsequent steps'
PATH. Local `just book-install` still follows the caller's ordinary install-root selection.

The install steps supply the job's ephemeral GitHub token for public release discovery.
Local installation does not require authentication or modify credential configuration.
No step bootstraps binstall through compilation or disables signature verification.

### Shared environment cache identity

The scheduled `cache-warmup.yml` job invokes `setup-environment` on the default branch, where
GitHub permits pull-request and branch consumers to restore its caches. Other jobs, including
the benchmark setup hook, invoke the same composite. There is no warmup-specific cache key.
Manual warmup runs use the selected ref; use the default branch to populate broadly reusable
caches. Successful consumers can also save missing environment entries within GitHub's normal
ref scoping.
The Linux warmup matrix includes both values of `install-valgrind` because the APT cache key
includes the requested package set. Non-Linux platforms need only one warmup variant.

The composite restores rustup's cache and then completes the pinned toolchain set **before**
`Swatinem/rust-cache` computes its key. `RustToolchain.psm1` owns the common installer used by
both CI preparation and `just install-tools`: stable with the manifest's components, MSRV, the
general analysis nightly and the schema-paired external-types nightly. It reads `constants.env`
without exporting those dotenv values into the workflow environment. Missing pins or installation
failures stop setup rather than allowing a partial toolchain set to reach cache lookup.
The rustup key includes the pin files and installer inputs so component-policy changes invalidate
the saved toolchain set as well.

`rust-cache` hashes installed compiler identities and Cargo/Rust environment variables in
addition to workspace inputs. Its action step fixes `RUST_BACKTRACE` to the same value for
every caller because that runtime diagnostic setting does not alter compilation. The override
is local to the cache action; validation and other commands retain their own backtrace behavior.
The existing Cargo defaults are shared, while genuine compiler inputs, runner image, platform,
architecture and manifest/lockfile hashes retain their normal cache separation and compatible
dependency fallback.

Installed Cargo tools remain in the independent cache described above. Warmup runs
the complete installer before saving environment caches, while consumers reconcile any missing
or stale inputs after restoration. `save-build-cache` defaults to `false`; jobs opt in only when
they compile in the cached checkout. This includes repository-native CLI verification, not only
library tests and builds. Script-domain selection and no-op publication need not compile anything,
so they leave saving disabled. Mutation jobs build private copies, and the benchmark hook prepares
the invocation checkout rather than the separate measurement checkout; neither owns this cache.
GitHub cache entries are immutable, and `rust-cache` does not resave
an exact hit; letting a setup-only job save first would prevent later compilation from filling
that entry. All jobs can still restore it. This switch does not affect saving
rustup, installed-tool or other environment caches.

## Same-run artifact visibility

Artifact upload completion, run-artifact discovery and transfer readiness are separate observations
in GitHub Actions. Every repository-owned same-run download uses
`.github/actions/artifact-download/action.yml`. It calls `Wait-GitHubRunArtifact` in
`scripts/workflow/ArtifactVisibility.psm1` to freeze exact IDs and names, then lets the official
`actions/download-artifact` v8 release transfer and extract them into isolated staging.

The helper supports artifact ID, exact name and wildcard-pattern selectors. Pattern consumers
state the complete producer count, and the helper counts distinct artifact names so duplicate
results from reruns cannot authorize a partial download.
When a workflow reruns, pattern consumers must map each expected artifact name to its producer job.
The helper queries the current attempt's jobs and requires its latest visible artifact to have
been created after that producer started. Producers that did not rerun retain their earlier valid
artifacts, so failed-job reruns do not rebuild successful matrix legs.
REST inventory requests use a request timeout. The helper retries missing selection and recognized
transient request failures within the shared 12-attempt, 5-second policy. Authentication,
authorization, expiration and malformed responses fail immediately; an exhausted retry budget fails
explicitly. Archive metadata requests use a 30-second timeout.

After preflight, the action performs one official transfer into isolated `first` staging. A failed
transfer, or a successful multi-ID transfer missing any frozen name, triggers authenticated REST
redirect probes for every selected archive. A redirect permits a retry with the workflow token into
fresh `retry` staging. A persistent 404 permits only one immutable-ID fallback to the official
same-run service; incomplete multi-ID sets always fail. The action exposes a destination only after
verifying the complete frozen selection.

The book deployment freezes every exact artifact from the discovered matrix and flattens each
verified artifact directory into the Pages root; current-attempt producer jobs must expose newer
metadata while unchanged jobs retain valid inherited artifacts. The benchmark canary freezes and
transfers the reusable workflow's exact report artifact ID.

## Benchmark workflow artifacts

Folo delegates its ordinary benchmark job graphs to
[`folo-rs/cargo-bench-history-action`](https://github.com/folo-rs/cargo-bench-history-action).
A **reusable workflow** is a GitHub Actions workflow invoked by another workflow through
a job-level `uses:` reference. The action repository provides the following shared workflows:

| Folo caller | Reusable workflow in the action repository |
| --- | --- |
| `bench-history.yml` | `.github/workflows/history.yml` |
| `pr-bench-history.yml` | `.github/workflows/pr.yml` |
| `bench-history-backfill.yml` | `.github/workflows/backfill.yml` |

These shared workflows own preparation and collection; history and PR also own analysis,
report artifacts and GitHub publication. Backfill writes measurements to configured storage
and retains collection completion artifacts and an Actions result card, but performs no benchmark
analysis or publication.
Their jobs invoke the repository's root **composite action**, a bundle of steps
used through a step-level `uses:` reference. It installs and invokes `cargo-bench-history`
for measurements and analysis, and `cargo-bench-history-github` (the **companion**) for
workflow evidence and GitHub issue/comment management.

Folo's caller files retain only triggers, gates, permissions and parameter values. Azure
client and tenant IDs come directly from repository variables; measurement settings are
literal workflow inputs rather than calculated job outputs.
Folo selects source installation, building the tools from the checkout that started the run
rather than selecting individual tool versions.

The fixed `bench-history-setup` hook selects Folo's ordinary cached setup environment with
Valgrind enabled. The callers supply matching `rustflags` values; the companion appends them
to effective ambient Cargo arguments using child-only environment overrides. It honors
`CARGO_ENCODED_RUSTFLAGS` precedence and preserves argument boundaries, and uses the same
environment for collection and snapshot capture. No configuration job or workflow-side
flag-merging script is required in a consumer repository.

The shared workflows also use an internal composite action at
`.github/actions/workflow-tools` in the action repository. It prepares the caller's checkouts,
runs the fixed setup hook when needed, and installs the companion through the same installer
as the root action. Consumers do not call or configure this internal action directly.
The workflows' `$/` action references resolve both composites at the called workflow's own
commit, independently of the measured checkout. Notification requires the companion;
installation/bootstrap failure remains visible and has no second publisher.

The companion turns the configured platform CSV into the matrix. For history and PR it also
supplies the collection job prefix.
Collection jobs use `cbh-collect:<instance>:<platform>` identities. A successful leg produces
version-2 `receipt.json` with repository, instance, workflow run/attempt, frozen head, platform
and an embedded version-1 collection snapshot. The snapshot captures finalized fresh engine
payloads even when append-only persistence skips existing history. Artifacts contain only
that receipt. The source-built history, PR and caller-canary workflows pin the matching
snapshot-capable action adapter; backfill retains its independent collection-only contract.

Analysis uses producer-aware preflight through the shared artifact-download action to freeze
the current collection receipts while retaining valid artifacts from producer jobs that did
not rerun. It then transfers and verifies those exact selections. Rust reconciles receipts with
each platform's latest job attempt, then writes the selected snapshots for exact-current analysis. It
rejects missing, conflicting or mismatched evidence instead of silently narrowing success.
Collection artifacts are outside the persisted history cache.
Artifact downloads pass the ambient GitHub token, repository and run ID explicitly with
Actions-read permission. Fork-origin PR runs have a read-only base-repository token capable
of artifact reads; the same-repository workflow gate is independent of that capability.
The temporary collection file stays outside the uploaded collection root: its content is
embedded in the receipt rather than uploaded as a separate file. Analysis folds those values
directly and queries shared storage only for matching older comparisons.

Automation and measured source are separate for PR runs. The invocation checkout supplies
helpers, tool builds and configuration. A full real-head checkout supplies Cargo scope,
benchmark execution and git topology. Collection
passes its repository and the automation configuration explicitly; analysis passes that
repository and the frozen event head/base. This preserves real commit attribution without
requiring every open PR head to contain new automation files.
The source-built collector inherits the automation-selected toolchain while benchmarking the
frozen head; measurement provenance records that compiler.

Both analysis flows exclude stored dirty snapshots, matching the root action's clean-only
selection. Workflow results describe frozen clean commits rather than developer snapshots
for a matching branch.

The analysis bundle always contains the tool's full Markdown, JSON and summary. The companion
projects validated JSON into `outcome`, `notable`, `can-clear` and `publication-state` outputs.
The history-only `can-clear` output describes eligibility for the all-clear presentation;
`clean` is a publication-state value. The
[companion command contract](../../packages/cargo-bench-history-github/docs/implementation.md#command-and-artifact-contract)
owns these outputs. The same job uploads the reports, then publishes using those local files
and the artifact link.
Main issue writers share an instance concurrency group, and PR comment writers share a project/PR
group. Issue lookup uses project-qualified title search followed by a current read by number;
PR comment lookup remains marker-based. Body markers carry commit and state; outputs outside
the companion's defined formats are not adopted. Titles, advisory wording and book links
come from the companion's message catalogue rather than workflow parameters.

Both sinks use `publish-<sink>-<state>` commands. A successful report selects findings, clean
or inconclusive from validated evidence; scope preflight supplies explicit empty scope when no
analysis is needed. Preflight and failed-state commands share run/attempt/head ownership,
and failed publication never replaces a completed report. Issue inconclusive/failed annotations
preserve the existing investigation rather than creating a status-only issue. The separate
`alert` uses project/run identity, includes closed issues in deduplication and has no
successful-run resolution job. Partial collection can publish qualified findings and alert
on failed jobs without publishing failed status over those findings.

Preflight publishes its actual run-attempt as a job output. A partial rerun can reuse that
successful job, so terminal commands use the preserved owner attempt rather than assuming
the current execution created the pending marker. Successful reports use the current attempt.
The combined analysis/publication job waits for preflight to finish but can still publish
after a failed preflight; a delayed start notice cannot arrive after its own result.

Azure configuration uses `AZURE_PROD_CLIENT_ID` for every production-history operation.
Empty PR scope needs no Azure access. The shared identity has contributor access and branch/PR
federation; PR collection and analysis receive OIDC permission and the analysis/publication job
also receives its GitHub posting scope. PR analysis restores but never saves the Actions
history cache. The tool re-lists configured storage and reads newly stored objects on a
cache miss; topology selection excludes unrelated branch commits from trunk analysis.

Manual pruning and ordinary backfill cover the supported data-maintenance path. Benchmark
workflows expose no targeted historical recollection. Their triggers exclude `merge_group`
and enqueue/dequeue activity because the workflows are advisory.

Manual Azure provisioning remains a separate maintainer operation through `setup-azure`.

### Benchmark backfill caller

`bench-history-backfill.yml` retains Folo's nightly trigger, main-only same-repository dispatch
gate and repository-wide non-cancelling concurrency group. It passes `lookback: 14 days`,
`minimum-age: 24 hours` and the optional `to_commit` override directly to the reusable workflow.
Identity variables and literal measurement inputs need no caller-side execution.

The shared workflow's `prepare-workflow --flow backfill` uses one injected clock snapshot and
the invocation's full first-parent history to calculate the range. Explicit `from`/`to`
ranges remain available to other callers. Preparation freezes selected refs to full commit
SHAs and emits a separate successful no-work result when no automatic endpoint is old enough;
the workflow then skips its benchmark matrix. This is distinct from a fork-policy skip.
It does not ask current-head Cargo metadata whether
there are benchmarks: historical workspaces can contain benchmarks absent from the invocation.
The matrix checks out the resolved `to` commit with full history, while configuration, the fixed
setup hook and source installation remain invocation-owned. The core tool validates and traverses
the inclusive first-parent range, preserving the selected project directory in its worktrees.

Folo selects the maintained v3 reusable workflow at `@v3.0.16` and passes
`install-method: path`, `source-path: .`, shared exclusions, all features and the shared
repetition count and compiler stability flags. Fixed skip-existing behavior makes each platform
resumable. `max-commits: '1'` reaches the core as an attempt budget after existing-result
prefiltering; it does not change range preparation or first-parent traversal. The chosen budget
matches [observed nightly capacity](design.md#nightly-history-backfill), not a hard time bound.
Each attempted commit retains its full repetitions, storage and flush/cleanup; the final log
summary distinguishes stored, existing, empty, failed and deferred work.

The caller omits `ignore-errors`, retaining its strict false default. The v3 workflow has no
whole-job failure-suppression input or job-level `continue-on-error`. Its matrix keeps
`fail-fast: false` and the six-hour exceptional watchdog; genuine failures and timeout remain
unsuccessful job conclusions rather than successful bounded completion.

Backfill creates collection completion evidence and an Actions result card. It creates no
benchmark analysis job, benchmark report artifacts, publication sink or public outputs.
Shared run/work concurrency prefixes differ from Folo's caller group; non-cancelling
`queue: max` project/platform queues serialize aliases of the same configured storage project
without deduplicating invocations by event or SHA.

## Reusable workflow canary

The reusable-workflow canary is a small end-to-end integration check. Its purpose is to catch
failures at the boundaries that local tests cannot execute: calling a workflow in another
repository, obtaining Azure credentials on hosted runners, storing historical measurements,
and passing receipts and reports through the history flow. It checks that the workflow and monorepo
tools work together without requiring published tool versions or a full performance run.

`benchmark-action-canary.yml` calls the action repository's `history.yml` and `backfill.yml`
at the revisions specified in their `uses:` references, with tools built from the Folo checkout
under test. Its backfill calls use the same released revision as the production backfill caller.
On a pull request, it runs only when the source branch belongs to `folo-rs/folo`, not a fork.
History publication is disabled; backfill has no publication.
Its standalone fixture writes deterministic Criterion artifacts through the existing faker
library instead of measuring elapsed time.

The canary is `workflow_call`-only. Standard validation invokes it twice with the same scope
condition. The default `benchmark-canary` call runs Linux and Windows and feeds `required-checks`
and main-push failure reporting. `benchmark-canary-macos` passes `macos-only: true` to run the same
history and explicit-range backfill contracts on Apple Silicon without holding up either gate.
The Linux rolling and no-work cases run only in the default call. Deep validation
reuses the same graph through Standard and forwards its required token permissions. Main
pushes and scheduled/manual main calls select full scope; PRs combine explicit fixture/tooling
paths with Cargo delta's transitive impact on the CLI, companion and faker consumers. Private
CBH partitions and lower-level libraries therefore need no duplicated path/package inventory.
The hosted calls cover the fixture's executable inputs, the Standard and canary workflow
definitions, the actions they exercise, and their runtime configuration. The planner selects
non-test PowerShell helpers by their benchmark-history, setup or utility directory, so adding
a helper does not require updating a file list. This deliberately includes unused helpers in
those directories rather than attempting to resolve runtime PowerShell imports.
Changes confined to general CI planning, helper tests or the Deep caller retain the local
fixture preflight without allocating hosted collection runners.
The path plan records credential eligibility separately from relevance. Forks never call Azure;
they still execute the selected credential-free preflight. The merge queue retains its separate
shallow graph and the same required-check context, without this runtime canary.

Preparation runs `just verify-caller-fixture` before the hosted call. The shared PowerShell
boundary uses Git to require a clean checkout and full `cargo metadata --locked` in the standalone
fixture workspace. `--no-deps` does not resolve dependencies and is not a lockfile freshness
check. The fixture lockfile is independent of the root workspace lockfile; path-package version
changes require `cargo update --manifest-path .github/fixtures/bench-history-caller/Cargo.toml
--offline --workspace` before committing. Validation must reject drift, never refresh it during
measurement. Native integration tests demonstrate committed path-version drift, missing locks
and dirty inputs against actual Cargo and Git.
`just verify-lockfile` also invokes the shared locked-resolution check during version planning,
without demanding cleanliness while release edits are still being prepared.

The caller uses the existing test identity and storage account. A read-only configuration job
exports their non-secret identifiers without signing in: Azure login masks the client ID,
which prevents GitHub from exporting it as a job output. The separate storage job consumes
those identifiers but exports none. Collection depends on both jobs and receives identifiers
directly from configuration.

The storage job creates the fixture's dedicated container through data-plane access; it does
not provision Azure management resources or use production history. Each lane uses distinct
configuration paths and project IDs for history and backfill. The pinned workflows use the config
path for concurrency and the project namespace for storage and history artifacts. Sharing those
inputs could make a queued macOS run delay or cancel required work, or mix the lanes' evidence.
The history flow's collection jobs store measurements and transport receipts. Its analysis
job reconciles platform evidence, analyzes the real frozen head and uploads reports.
The history verification job downloads that artifact and checks the expected synthetic
series and honest outcome/coverage outputs. Lack of a baseline is not mistaken for failure or
asserted to be clean.

`HistoryCanary.psm1` owns output and downloaded-file assertions. The artifact-only job uses
PowerShell because it has no prepared Rust toolchain and must not build the tools merely to
inspect their reports. Its file-boundary integration tests run in the `bench-history` script
domain. Verification compares distinct target triples independently of series counts:
current partitions come from the exact selected collection snapshots. Each partition must contain the fixture's
sole Criterion series, and the report's series and in-scope census totals must agree with those
partitions. Excluded ghosts do not enter that comparison. Workflow outputs must still report
complete platform collection and no regressions, and the nonempty bundle must agree with the
analysis outcome. Publication state must agree with that outcome: clean analysis is clean,
while partial or insufficient baselines are inconclusive. Statistical coverage does not
substitute for platform collection evidence.

For backfill, configuration freezes the real event head and its first parent as the inclusive
`to` and `from` endpoints. The shared workflow runs the nested synthetic fixture on the
selected lane's platforms. The pinned workflow takes config from the invocation checkout, not
from each measured commit, so a lane config need not exist at both endpoints.
Both real endpoints must have consistent fixture locks. A lockfile repair checkpoint followed
by its guard/workflow integration provides valid adjacent inputs; changing the range, discarding
dirty flags or weakening the clean-endpoint assertions would hide the defect.

The separate `verify-backfill` job queries `list runs --json` across all stored machine keys and
targets at the frozen endpoint. It checks the expected project and requires both current range
endpoints as clean stored commits in one comparable partition for every target. Additional
machine partitions and older runs cannot substitute for the selected range. The listing is
retained as test evidence even when its verification assertions fail;
it is distinct from the reusable backfill workflow's collection evidence and Actions result card.
The reusable workflow has no benchmark analysis or report phase.
The verifier does not manufacture a workflow verdict or require a judged-clean analysis outcome.
`Assert-BackfillCanary.ps1` owns the query and assertions under script analysis.
`BackfillCanary.Tests.ps1` invokes that script with mocked Cargo output to exercise
its acceptance and rejection behavior without Azure access.

The hosted caller proves historical storage across native targets. Same-runner installed-tool
smoke coverage in the action repository proves skip-existing resumption without relying on
separate hosted invocations receiving the same hardware fingerprint.

An additional Linux rolling call supplies zero minimum age and a sub-second lookback,
selecting only the event head through the quiet-window fallback. Its isolated project and
endpoint query establish actual stored results independently of the explicit-range call.
A separate no-eligible call uses an age older than all repository history; job evidence must
show successful preparation and v3 `result` completion with no executed backfill matrix. Neither scenario copies the
planner into the caller. Frozen-clock tests own exact cutoff and calendar assertions.
The no-work verifier matches the complete nested job-name segment, so Standard and Deep caller
prefixes do not hide executed work or substitute an unrelated preparation job.
The no-work probe uses its own configuration path because the reusable action keys concurrency
by that path; it must not compete with rolling collection for the same pending-run slot.

The reusable canary's always-run `result` job requires success from every configuration, storage,
collection, backfill and verification job. Only the inner no-eligible backfill matrix may skip;
its preparation, `result` job and no-work verification must succeed. Missing, failed, cancelled or unexpectedly
skipped contract jobs fail the reusable call and the Standard fan-in.

Invalid input, failed collection, stale attempts and lifecycle mutation cases remain covered
by the companion's mock/native suites and the action adapter tests. A successful synthetic
source caller does not satisfy the action repository's exact published-installation gate.

## Standard validation structure

`standard-validation.yml` groups related checks into shared environments, with sequential
steps that retain independent findings after a failure. Independent jobs and platform legs
retain parallel execution with matrix fail-fast disabled. Check-step conditions use
`!cancelled()` and successful setup outcomes rather than GitHub's implicit `success()` gate.
They preserve the original scope conditions and any check-specific prerequisites. Failed steps
keep their failure status, so the combined job fails without a separate verdict step or
`continue-on-error`. Setup and other genuine prerequisite chains still stop when an input fails.
The `prepare` job publishes the affected-package set and the independent path plan, supplemented by native-helper package
impact for script integration tests. Release validation remains unconditional and independent
of preparation, with separately reported steps in one environment.

The `clippy-dev-docs` Linux/Windows matrix and the advisory `clippy-dev-docs-macos`
job share setup and steps for dev-profile Clippy, documentation and minimum-dependency
compilation. The Ubuntu leg first checks workspace formatting. Documentation steps
build all-feature and default-feature documentation and run doctests. `check-frozen` runs last because it
rewrites the manifests and lockfile, so later checks cannot accidentally use frozen inputs.
Each platform proceeds independently rather than waiting for other platforms' Clippy results.
These jobs also run `just release-binary-smoke` before minimum-dependency freezing.
Its independent `release_binary_smoke` selection combines path inputs with Cargo
impact on the helper. Script-only selection starts the matrix without expanding
empty Cargo scope into a workspace-wide check. The required-checks fan-in rejects
a skipped or absent selected required job.
The `test-x64` matrix shares its Linux/Windows environment across coverage-instrumented tests,
benchmark smoke tests and external-type checks. Test or upload failures do not suppress
benchmark or external-type checks. Coverage reporting consumes successful measurement;
uploading consumes the generated report. A separate `verify-windows-imports` job runs
`just verify-windows-imports`, which builds the release
`many_cpus_spawn_on_inherited_processors` example and inspects the final PE import table with
Visual Studio `dumpbin`. The checker fails on inspection errors or static imports of the CPU-set
APIs that older Windows versions cannot load. It consumes structured import output rather than
searching executable bytes, because the dynamic resolver intentionally embeds the procedure names
as strings. Pester fixtures model `dumpbin` import rows and prove that each prohibited procedure
fails this gate. Path selection for the check's tooling and Cargo dependency impact for
`many_cpus` or `many_cpus_impl` start the job independently of the package scope that controls
`test-x64`.

Only pull requests use affected-package and tooling-input selection. Pushes to `main` and
scheduled/manual main runs use the full set without invoking delta.

### Bicep validation

The `test-scripts` job also executes `just validate-bicep` when the non-Cargo plan selects
maintained Bicep templates/parameters, `bicepconfig.json`, the compiler wrapper or shared
tooling inputs. Its step has an independent post-setup condition, so another check's failure
does not suppress compilation and a Bicep failure still fails the required fan-in.

The native compiler, its pinned API type catalog and the configured linter own validation.
The PowerShell wrapper only selects maintained inputs, invokes the compiler and forwards
SARIF warning/error verdicts under the workspace's zero-warning policy. It performs no
Azure authentication, resource lookup or deployment. Diagnostics are retained on failure.

### Azure emulator coverage

The Azurite coverage job runs both the CLI integration suite and the storage partition's
adapter tests with a required emulator. Selecting only the CLI package would exercise
production storage through commands but omit the adapter unit tests, which cover additional
network paths. The combined selection contributes their coverage to the same Azure upload.

### Real-Azure authentication

`test-azure` runs `just test-azure` with the developer credential and then with the application's
self-minting GitHub OIDC credential. Setup, compilation and `azure/login` are shared.
Both credential passes require successful login, but either pass can report failures
independently of the other.
An empty step-local `AZURE_CLIENT_ID` selects the developer credential; the self-minting
step sets it to `AZURE_TEST_CLIENT_ID`. The latter ignores the Azure CLI session for application
storage access, while test-container cleanup still uses that session.

The job retains the same-repository PR gate required by the test identity. Scheduled main
runs use its existing main-branch federated subject; queue validation has no Azure job.
Each scenario creates its own container, and an always-run cleanup sweep collects older leaks.
The age guard preserves recently written containers used by concurrent workflow runs.

### Non-Cargo change planning

The `prepare` job runs `scripts/build/ValidationPlan.psm1` with Git and preinstalled
PowerShell before setting up the development environment for Cargo delta. Rust is impractical
at this boundary because setup has not run; the path planner also supports callers without
a prepared Rust environment. Both planners share one full-history checkout and runner.

The planner reads immutable event SHAs from a full-history checkout. Pull requests compare
their head with its merge base against the event's base SHA, covering all PR commits without
including unrelated base-branch changes. Git emits NUL-delimited paths with rename detection
disabled, so a move contributes both its removed path and its added path without filename
quoting ambiguity.
Unavailable revisions fail. Main pushes and scheduled/manual main runs explicitly select
the full suite without reading change-set revisions.

Script directories are coarse test domains. The module declares recipe ownership and
cross-domain consumers, and defaults unfamiliar script/recipe locations to the full suite.
Setup, shared utility, planner and fan-in changes select every tooling check. Fixtures select
their owning tests. Analyzer configuration and script files select static analysis independently
of the Pester scope.

Workflow/action YAML and actionlint configuration select workflow lint. They do not select the
`build` or `scheduled` domains merely because a workflow calls those helpers. Separate rules still
select benchmark helper tests, the hosted benchmark canary and release-packaging smoke for their
explicit inputs. Changes to build helpers select the dependent `scheduled` domain.

Internal documentation and agent guidance, including `docs/scheduled-validation.md`,
`.github/skills/scheduled-*/SKILL.md` and
`.github/prompts/setup-scheduled-remediation.prompt.md`, do not select script tests.
There is no internal-document link test or test executing copied skill examples. The
scheduled catalog tests check generated entry identities and independent results without
duplicating the configured platform, shard or package lists.

After Cargo delta, the same job combines the path-selected domains with affected native helpers used by
script integration tests. Dependency impact comes from Cargo delta rather than treating
every lockfile change as a full-script-suite trip wire. Live manifest changes also select the
scheduled tests that read workspace metadata. The resulting domain array is explicit even
when empty. `test-scripts` runs that union once; `just test-scripts "book release"` is the local
equivalent, while an omitted argument retains full discovery. Unknown domains or explicit
directories containing no tests fail rather than producing a successful empty run.

The `test-scripts` job also runs static analysis in the same environment. It is selected when
either analysis or tests are needed, while each step keeps its own path/domain condition.
Analysis runs first; its failure does not suppress selected tests. Diagnostics are uploaded
even after a failure.

Recipe files follow their automation responsibility: benchmark history and release commands
have separate imports, while setup installers live beside the setup module. Workflow
entrypoints stay in GitHub's required location. Co-location reduces selection coupling but
does not replace declared dependencies.

### Public API diff publication

`public-api-diff.yml` checks out the immutable PR head with full history and uses the
event base and head to compute the merge base. The existing Cargo delta analysis selects
affected packages against that commit. Live Cargo metadata limits the report to publishable
workspace libraries present at either comparison revision. It tracks library-target presence
independently from publication policy, so changing `publish` cannot create a false one-sided
API diff. Baseline publishable libraries absent from the head are included even when cargo-delta
does not return a deleted package name. A temporary delta configuration
binds its Git change detection to the same commit as the baseline snapshot, independent of the
default `origin/main` setting.
The pinned nightly and `cargo-public-api` compare each selected package with simplified output
and all features on the Linux runner. The generated comment identifies this target scope;
platform-gated APIs for other targets are not included. It also labels the simplified filter,
which excludes blanket, auto-trait and auto-derived implementations. A library target present at only one
revision is represented against an empty API, preserving additions and removals. Its in-place
commit checkouts require temporary output files outside the checkout. The producer continues
after package errors, writes their reports and then fails the job. Setup and selection failures
leave no report, which the publisher reports as an incomplete run. If individually valid
package reports would exceed the aggregate 8 MiB artifact budget, the producer replaces the
largest outputs with package-level limit errors until the complete report fits. Baseline
worktree cleanup cannot hide a primary generation failure; both errors are reported together.

The PowerShell producer shares the publisher's failure-reporting boundary: it must record
individual Rust tool failures without depending on compiling another Rust helper. Its pure
selection and report-shaping functions accept test data without Git or Cargo.

`public-api-diff-publish.yml` listens only for completed `Public API diff` workflow
runs. Its job accepts only pull-request runs, checks out
`github.event.repository.default_branch` and requests Actions-read plus Pull-requests-write.
Its head-repository/branch concurrency group uses `queue: max`; completed producer runs
can wait without replacing one another while a publisher is running. GitHub bounds this
queue, cancels new runs when it is full and orders retained runs by entry into the
concurrency group rather than producer notification arrival; see
[GitHub's queue semantics][github-concurrency-queue].
It resolves the exact `public-api-diff-<run>-<attempt>` artifact through trusted GitHub
metadata, verifies its reported archive size and digest when supplied, bounds the streamed
download, validates the ZIP entry names and expanded size, and atomically stages only
`public-api-diff.json`. It never auto-extracts the producer archive or checks out its head.

`scripts/workflow/PublicApiComment.psm1` owns the version-one artifact contract:
repository, PR number, base/head SHAs, workflow run/attempt and a `packages` array.
That array may be empty. Each entry has a unique `name`, `status` (`changed`,
`unchanged` or `error`) and bounded `output`. The
publisher does not depend on `workflow_run.pull_requests`, which may be empty for forks.
It resolves the one open PR whose live head repository and SHA match the completed run.
The module compares artifact identity fields with immutable workflow inputs and verifies
that the live PR remains open at that head. It recomputes the effective merge base from the
live base tip and head, rejecting reports based on a different merge base while allowing
unrelated base-tip advances. It rejects malformed text, duplicate package names and duplicate
publisher-owned marker comments. A marker qualifies as owned only when the body begins with it and
`github-actions[bot]` authored the comment. Tool output is rendered through a code fence
longer than any backtick sequence it contains. Runs larger than the comment limit retain
bounded scope counts and links to the authoritative artifact; unsuccessful producers keep
any valid evidence but qualify it as non-authoritative. A hidden run-and-attempt record
establishes report order independently of presentation, with legacy run-link parsing retained
while older comments remain. The rendered header identifies the merge-base commit used for
the comparison. An older run cannot replace a newer result. When a producer has no verifiable
comparison, the publisher preserves any newer or unidentifiable owned result. Immediately
before a POST or PATCH, the publisher also reads the producer run and requires its live
attempt to equal the triggering attempt, preventing an older same-head publication from
replacing a rerun.

The artifact acceptance policy uses internal budgets rather than cargo-public-api limits:
the 8 MiB JSON total and 2 MiB per-package caps bound in-memory validation; the 12 MiB ZIP
cap permits a worst-case report plus archive overhead. The 60 KiB rendered-comment cutoff
leaves headroom beneath the stricter 65,536-byte writer guard, after which GitHub receives
a compact count-based summary and the full evidence remains in the artifact.

`GetPublicApiArtifact.ps1` is the trusted download entry point. It refuses unexpected
artifact identities or metadata over the archive budget, streams the binary into a
runner-temporary file with an enforced byte cap, validates the optional GitHub digest,
and checks ZIP entries and expanded bytes before atomically publishing the one expected
JSON file. The workflow discards that staged path again when acquisition fails.

`PublishPublicApiComment.ps1` is the thin workflow entry point. GitHub CLI owns the
paginated API reads and single create/update write; a failed ambiguous write is
reconciled by reading the marker-owned comment before the publisher reports failure.
Immediately before the write, the publisher resolves the latest matching
`Public API diff` run for the same head repository, branch and SHA, regardless of
whether that run is currently active, and requires that
run ID and attempt to match the triggering producer. This also prevents a delayed older
run from replacing a newer same-head result.
If the publisher cannot obtain a report, its diagnostic directs maintainers to both the
producer upload and publisher download steps; this becomes a contract failure only for a
successful producer. If the publisher obtains and rejects a report, it fails the contract
regardless of producer conclusion.
This split keeps token authority in the default-branch workflow even when a fork PR
produces the report.

[github-concurrency-queue]:
https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/control-workflow-concurrency#example-queueing-multiple-pending-runs

### Workflow lint environment

`setup-workflow-lint` restores the same portable actionlint/ShellCheck cache as
`setup-environment` and invokes the same pinned, checksum-verifying installers under
`scripts/setup`. It needs neither Rust toolchain setup nor system package installation.
The workflow invokes `actionlint -color` directly, matching `just validate-workflows` without
installing Just solely to dispatch that command. Local full setup continues to install these
same binaries. Keep the command and cache keys aligned when editing these entry points.

The release and benchmark collection queues use GitHub's
[`queue: max` concurrency setting](https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/control-workflow-concurrency#example-queueing-multiple-pending-runs)
so waiting commits and PRs are retained instead of replacing one another. The pinned actionlint does not
recognize this key ([upstream issue](https://github.com/rhysd/actionlint/issues/657)).
`.github/actionlint.yaml` excludes only that exact diagnostic for their named workflow files;
other concurrency diagnostics and other workflows remain checked.

## Merge queue validation

The queue workflow is independent of Standard validation and has no preparation/delta job.
Its Clippy matrix runs `just clippy dev` with no package selector on the same platforms as
standard dev Clippy. The Ubuntu leg first runs `just format-check`, sharing setup.
Clippy still runs after a formatting failure when setup succeeded.
A separate full-history job installs the source-built tool once through the shared
root action's workspace-independent `version` operation. The thin release adapter
invokes that executable for `release-context` with the event's `merge_group.base_sha`
as the proposed target, then forwards the normalized history/target pair to the
unconfigured `check`. This is the same narrow version-readiness operation exposed by
the root action without a second tool installation. A synthetic queue predecessor
is not actual release history.

The queue does not inherit minimum-dependency, binstall or SemVer steps from the similarly
named standard jobs. Its fan-in names every dependency as must-succeed and retains the
literal `required-checks` check name. Queue-ref concurrency is independent of Standard
validation and its PR-close companion.

## Release validation

`cargo-release-plan` compares released content with version anchors and owns the report schema
and version-readiness verdict. Actual release history supplies catch-up anchors;
an unmerged target supplies its final pending versions/content as an anticipated
squash release. PR and queue event target commits are passed separately from release
history, which the configured context acquires. Known non-PR `main` runs pin that history
to their tested source commit, so a later main push cannot invalidate an older scheduled
check. Other event names do not by themselves establish already released source.

The unconditional `validate-versions` job calls the shared action's read-only `check.yml`.
It selects source installation from the invocation checkout and Folo's committed
`.cargo/release_plan.toml`. The shared graph owns version readiness, publication
metadata validation, report-selected compatibility and evidence artifacts. It does
not rewrite manifests or refresh dependencies. Private-API packages do not become
Rust API comparison targets merely because they contain a library target.
The caller supplies guarded known-main `release-history`; the shared workflow reads
the PR target from its event rather than treating that target as released history.

The Rust application owns preparation, compatibility evidence, artifact validation,
version planning, preview/application and registry preflight. The copied skill guides
those operations; repository PowerShell does not maintain another planning or
publication-preflight implementation. CI's report/check path stays read-only, with
no hidden preparation or dependency refresh.

The parent's final snapshot is an anticipated squash release, not a replacement for
actual history. Additional child content needs its own increment independently of
queue batching. Both callers retain the literal `required-checks` fan-in.

Local `just validate-versions` delegates configuration-aware checks through the thin
`scripts/release/ReleasePlan.psm1` process adapter. It shares context validation and
forwarding with the queue's installed-tool invocation. Local calls without explicit
history or target use Folo's cached `origin/main`; a missing local ref is an error,
not permission to fetch silently. Portable version planning and
compatibility execution belong to the application and its
[local-planning guide](https://folo-rs.github.io/folo/cargo-release-plan/integration/local-planning.html).

There is no separate version-approval prompt. The complete pull request and its
Version/release plan section carry the human review of release impact.

## Release publication

`workflow_dispatch` accepts `verify-publishing-identity` for the separate
exchange/revoke-only path. It calls the pinned reusable identity workflow from
`release.yml`, preserving crates.io's registered caller filename. The normal
publication and publication-failure paths all exclude that input.
The reusable workflow builds the controller in a job without `id-token: write`,
so installation subprocesses cannot request OIDC credentials. It transfers the
verified executable by artifact identity to the credential-only probe job.

The normal job calls the pinned shared `release.yml` with source installation.
The canonical repository and `main` gates remain in Folo's registered caller;
registry, GitHub, native batches and reporting live in the shared graph. Its
commands use `.cargo/release_plan.toml` rather than repository-local publisher logic.

The controller is built from the invocation checkout. An optional full `source`
dispatch input selects original publication data for recovery after artifacts expire;
it does not change automation source. The shared publisher freezes the manifest and
passes it through registry publication, reconciliation, native batches and the report.
Independent valid batches remain eligible after partial reconciliation failure.

The outer `release-${{ github.ref }}` group is retained while earlier publishers
drain. It queues with `queue: max` and does not cancel running publication. The shared
graph uses a distinct inner workspace group, preventing caller/callee deadlock
while serializing the entire nested run.

### Release binary batches

The shared workflow owns runner selection and invokes `cargo-release-plan publish binaries`
with manifest-linked frozen batches. `crp_publication` owns batch and delivery policy;
`crp_native` owns source worktrees, supervised native builds, archives and cleanup.
Folo supplies policy, not a second matrix planner or upload engine.
The [application implementation guide](../../packages/cargo-release-plan/docs/implementation.md#native-binary-execution)
owns the execution and resource boundaries.
[Standard validation](#standard-validation-structure) covers the nonpublishing
source and archive path before release.

## Merge-blocking result

The `required-checks` job is the intended single ruleset target. Each validation workflow's
fan-in contains every one of its merge-blocking jobs. `scripts/build/RequiredChecks.psm1` rejects failed,
cancelled, missing, and unknown dependency results by default. It permits `skipped` for jobs whose
event, platform, or package scope legitimately excludes them.

For tooling checks it reads `prepare`'s explicit path plan and reconstructs script selection
using its affected-package output. The execution-domain output must agree with that
selection. Every selected tooling job must succeed; every tooling dependency must be present,
even when not selected. Preparation remains a must-succeed dependency, so a failed planner
cannot turn downstream skips into merge approval.
The same reconstruction checks the explicit hosted-canary output against the path/trust plan
and affected consumers. A selected required call must succeed;
skipping is accepted only for an explicitly irrelevant or credential-ineligible call,
never for absent or malformed scope.

The gate only observes what `needs` supplies, so it also rejects an unconditional dependency
that its must-succeed list names but the payload omits. A name that drifts out of the `needs:`
list therefore fails the fan-in instead of silently disappearing from it.

The queue fan-in uses the same gate with every dependency in its must-succeed list
and no `prepare` dependency. No queue dependency can be skipped as out of scope.
Repair branches use the same repository/event conditions as other branches.

### macOS advisory validation

Hosted macOS runners can stay queued or never start because of limited capacity.
Standard and merge-queue validation therefore run macOS jobs separately from the required
Linux/Windows matrices. The macOS Clippy jobs share the same steps as their required
counterparts through YAML aliases. The [benchmark canary](#reusable-workflow-canary)
uses a separate reusable call for macOS for the same reason.

Do not add macOS jobs to the required dependency graph, even indirectly through
a mixed matrix or reusable call. `needs` waits for the entire dependency;
`continue-on-error` would still wait and would hide a real failure. The `required-checks`
job evaluates only its own `needs` results and does not infer a cause from queue state.
Actions shows macOS results as they are: investigate failures and keep the checks
green, but do not wait for queued jobs or describe an unrun check as passing.
Scheduled validation still reports macOS results. Folo does not publish macOS release
binaries (see [target selection](../../docs/release-automation.md#target-selection));
configured release targets and their promised artifacts remain required.

## Scheduled validation implementation

The scheduled scripts own planning, check invocation and readable reporting.
The App skills own diagnosis and ordinary issue/PR work. There is no shared state
machine connecting these components; their handoffs are GitHub reports and issues.

### Scheduled standard validation

The `standard` job calls `standard-validation.yml` after the main-only plan gate. Reusing
the workflow includes its complete check graph and platform matrices instead of maintaining
a scheduled copy. GitHub preserves the caller's `schedule` or `workflow_dispatch` event in
the reusable workflow. Both scope planners select full-workspace/full-tooling outputs for
these events. The standard platform matrices are shared with PR and main-push validation.
All jobs check out the same event commit. The main-only plan gate establishes that
this is released source, so standard release validation pins history to that commit
instead of fetching a newer tip during the scheduled run.

The caller forwards the Codecov secret and grants the permissions declared by the called
jobs, including the test identity's OIDC permission. Main-branch federation works for these
events without an additional Azure credential. The standard push-only `alert` does not
publish a second issue during a scheduled run. The parent `report` depends on `standard`
alongside every deep job and collects failed nested jobs from the same Actions run.

Standard validation's scheduled/manual concurrency group includes the run ID, so frequent
main pushes cannot cancel scheduled standard checks. The scheduled suite does not reuse
previous successful results or skip unchanged packages.

### Deep execution

The workflow's `plan` job reads the full check catalog and supplies the matrix as
a job output. Each `checks` job uses an ordinary checkout of the workflow's main
commit, installs the environment and invokes the same Just recipe used locally.
The catalog defines recipes, platforms, packages and shards; there
is no hosted selection of a different source commit or reduced scope.

Mutation checks use `1/2` and `2/2` on Linux and Windows. The shared `checks` job
timeout is 360 minutes, allowing for cold-cache setup and the workload per shard.

Each execution leg runs independently with fail-fast disabled. Jobs combining independent
checks use the same setup-gated continuation as standard validation: release compilation
continues after release Clippy fails, and ARM benchmark smoke tests continue after test or
upload failures. Always-upload steps
preserve its readable summary and raw diagnostics even after failure. The thin
capture wrapper records the exact Just command and preserves its exit status.
Its result defaults to failure until capture returns a recipe exit code, so
pipeline interruption cannot produce a successful final summary. A preserved
summary does not establish completion when native outcomes remain unfinished.
Generic process capture owns stream handling and child cleanup, not checker behavior.
The result directory stays outside the source checkout so source-isolating tools cannot
copy live diagnostic streams or generated artifacts. The wrapper rejects source-local
output before creating files or starting the recipe. Git ignore rules are not an
isolation boundary: cargo-mutants can copy ignored files.

The workflow places results under the runner's temporary directory and shares that
explicit path between execution and always-upload. Local entrypoint invocations default
to a unique directory under the system temporary directory and print its location;
callers may supply an empty external output directory. Logs are written directly there,
so partial diagnostics survive interruption without a final staging/copy step.
Successful artifact preservation does not turn failed validation green.

Diagnostic appends share a bounded UTF-8 summary. Finalization reserves the actual
final-result footer within GitHub's per-step byte limit, shortening diagnostics at
a UTF-8 character boundary when necessary and retaining a visible omission notice.
This final boundary also covers execution-error text written outside the diagnostic
helpers. The wrapper owns the entire step-summary payload and copies the finalized
artifact bytes unchanged, without newline conversion, a new byte-order mark or
appending to earlier content. Raw logs and native mutation artifacts stay complete.

The Just recipes own toolchain selection, test runners, helper preparation and
configuration. Ordinary Miri therefore uses nextest and its `default-miri` profile
in both development and CI. The many-seed recipe computes its own shard range.
The catalog retains per-package shard counts for `miri-harder`, with every current
package using `1/1` to cover the full seed range on one runner. Job identifiers
follow `miri-harder-<package>-<shard-index>` so names match the invoked recipe.
`just mutants` runs cargo-mutants with its native unmutated baseline and accepts an
output directory for collecting artifacts. There is no scheduled-only Cargo
argument builder, target enumeration or mutation verdict derived from result files.
A successful empty shard is reported as no mutation work; the wrapper does not
reconstruct a test invocation or claim that a baseline ran.

The full workflow executes every night, without persistent coverage receipts or
successful-run reuse. Ordinary dependency/build caches remain available.

The dependency-audit, release-build, example, dependency-policy, feature-powerset,
unused-dependency and ARM test jobs depend on the same main-only plan
gate and run their Just recipes over the full workspace. They retain their own
platform matrices; the dependency audit runs once on Ubuntu. The release-build job runs
release-profile Clippy before building in the same environment. The ARM test job also
provisions Valgrind for benchmark smoke tests and uploads its JUnit results to Codecov.
Their failures are reported from Actions job logs rather than the deep-check wrapper's
summary artifacts.

### Manual checks

Manually starting **Deep validation** on `main` runs the same full suite as the
schedule. The workflow has no selection inputs and does not run on PR heads.

Repair authors run relevant local checks and link results with their tested SHA in the PR discussion.
These are reviewed alongside normal required checks; Standard validation does not
run a special repair gate or recreate a worker's version edits. Unavailable local
platform coverage is disclosed for human review, not claimed as a passing result.

### Failure reporting

The `report` job depends on planning and every check matrix and runs on failure.
It uses the same main checkout as the other jobs. Its normal GitHub permissions
allow reading Actions results and check-run annotations and writing an issue. Preinstalled PowerShell and
the GitHub CLI are sufficient, even when checker/toolchain setup failed.

The reporter reads the run's effective job results, including executions reused by
a job rerun, and collects available check summaries and failed-job log excerpts.
After resolving effective executions, it examines completed cancelled jobs through
their check-run annotation URLs. A failure annotation stating that the job exceeded
its maximum execution time includes that job in the report without rewriting its
`cancelled` conclusion. The observed platform reason takes precedence in the error
summary; diagnostics identify interrupted execution and absence of a final checker
result in the available summary. Partial results remain observations, not outcomes
for unfinished work. Other cancellations do not independently create a report.
Annotation lookup failures fail reporting rather than silently classifying a
cancellation as intentional. Established failures are published first, with linked
cancellation-reason gaps, before that reporting invocation fails. Reused executions retain their original check-run,
log and artifact identities; newer successful executions supersede earlier cancellations.
This selection does not change the workflow's failure-based report-job trigger or
assert that an all-cancelled workflow invokes reporting.
It does not require the overall workflow to finish before reporting. Missing artifacts or
inaccessible logs are explicit gaps in the report, not reasons to omit a failure.
Issue content contains observed failures and direct links, not serialized API
inventories. The renderer bounds diagnostic text per unsuccessful job, retaining
the start and end of the job-log and check-summary excerpts, visible omission
notices, and structured artifact destinations outside the clipped text. Short
metadata receives its allocation first, then verbose sources share the remaining
budget and are each clipped once; assembly does not discard another source's
opening or final context. Artifact destinations come from the Actions inventory,
not from matching wording inside a check summary. Full diagnostics
remain in the linked logs and artifacts. Fixed-size failed-job inventory pages
and complete diagnostic sections are packed into size-limited Markdown messages;
source verbosity cannot create an unlimited continuation sequence.

The visible attempt prefix and inventory/job headings identify completed sections
on resumption. A section is never split between messages, so an observed heading
means its entire snapshot was published. Existing snapshots remain unchanged when
the run completes, diagnostics become unavailable or packing of missing sections
changes. Human reports and partial reports without these headings receive the
bounded sections in their existing discussion rather than a replacement issue.

All reporter mutations are serial and paced, including report creation and duplicate
reconciliation. Explicit HTTP rate-limit refusals permit finite exponential retries
after the longer of the secondary-limit cooldown and server-provided retry/reset
deadlines. No reconciliation reads happen during that cooldown. Other write
failures, including lost responses and malformed successful JSON, are ambiguous:
the reporter reads back the expected effect, continues only if it is observed, and
otherwise fails without replaying that write. An unavailable reconciliation also
fails. A later invocation searches the existing issue and all comment pages before
publishing missing sections. Duplicate explanations are likewise reused if their
subsequent closure fails.

The publication limits and cooldowns are implemented in `ScheduledReport.psm1` and
`ScheduledGitHub.psm1`. They follow GitHub's
[REST API best practices](https://docs.github.com/en/rest/using-the-rest-api/best-practices-for-using-the-rest-api).
Pester exercises large reports and partial, throttled and ambiguous publication
against fake GitHub responses with mocked waits, never live content-creation bursts.

Report lookup uses repository-scoped, open-issue title search, followed by the
exact prefix filter from
[run-report recognition](../../docs/scheduled-validation.md#run-report-recognition).
It never scans the general issue inventory or closed reports. All search pages
must be complete and within GitHub's accessible result limit before publication;
incomplete discovery fails rather than becoming an empty queue. Matching candidates
are deduplicated and ordered by issue number, then refreshed by number to reject
stale closed or retitled search hits before reading their content or discussion.
The same fixed prefix constructs generated titles. No label API or assignment
is needed.

An exact visible attempt link identifies the execution within an eligible report.
Body identity takes precedence over comparison links in comments; paginated
discussion can supply identity when the body does not. The current workflow attempt
identifies the report, while each job's
execution identifies its diagnostic artifact. Successful validation does not close earlier reports.
Search indexing may lag an ambiguous issue creation. A missing indexed match does
not authorize replaying that write; unresolved publication fails visibly. A
successful create supplies the issue number for subsequent comments without
rediscovery. Separate invocations can reconcile visible open duplicates, but
publication does not promise exactly-once creation or reuse after report closure.
Reporting errors fail the reporter job and remain visible in Actions. Recovery
can rerun that job through normal Actions controls. Rerunning all failed jobs may
also rerun checks; neither path needs a separate reporting workflow or journal.

Triage and repair use the workflows described in
[scheduled validation](../../docs/scheduled-validation.md). Their GitHub comments,
labels, assignees and PR links remain understandable without App installation or
access to an executor's local files.
