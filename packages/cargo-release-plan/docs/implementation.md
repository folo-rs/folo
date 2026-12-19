# cargo-release-plan implementation

User-visible behavior belongs in the package [design](design.md). This guide
describes the internal boundaries that keep that behavior consistent.

## Architecture

The application owns argument parsing, command values, dispatch, external
compatibility execution and the process entry point. Its library target connects
the binary and maintainer tests; it is not a supported Rust library API.
Purpose-specific private packages own the capabilities it coordinates:

* [`crp_workspace`](../../crp_workspace/docs/implementation.md) owns Git/Cargo
  observations, manifest and dependency graphs, tracked contents and source/path identity.
* [`crp_versioning`](../../crp_versioning/docs/implementation.md) owns classification,
  reports, version groups and the complete preparation, planning and application pipeline.
* [`crp_publication`](../../crp_publication/docs/implementation.md) owns publication
  policy, immutable intent, registry/OIDC and GitHub delivery, receipts and operator recovery.
* [`crp_native`](../../crp_native/docs/implementation.md) owns native build execution,
  source worktrees, process supervision, archives and their cleanup.
* [`crp_diag`](../../crp_diag/docs/implementation.md) owns diagnostic reporting and
  deterministic presentation, independently of a process stream.

Dependencies follow responsibility: versioning depends on workspace; publication
depends on versioning, native and workspace; native depends on workspace.
Diagnostics is a dependency-light leaf. The application also uses workspace's
artifact-file mechanics for its compatibility evidence. Components never depend
on application command values or the executable package, including through
development dependencies.

Every library target is marked `private-api = true` and disables library
documentation. Exact normal dependencies declare the application's version group;
user-facing contracts are the CLI and documented configuration and artifact formats.
The [implementation package release prerequisites](package-bootstrap.md) describe
publication ordering and the verification obligations for this family.
The selected command drives command-specific paths through shared components:

```text
Cli -> RunInput -> run()
                    |
                    +-> classify -> check diagnostics
                    |           \-> report JSON + patches
                    |
                    +-> report artifact -> analysis batches / compatibility targets
                    |                 \-> semantic decisions -> proposed plan
                    |
                    +-> prepare -> offline workspace resolution -> evidence + input snapshot
                    |
                    +-> preview -> normalize plan -> disposable prospective workspace
                    |                            \-> rewrite + resolve + classify to fixed point
                    |                              -> expanded plan + captured files
                    |                              -> retained compatibility workspace
                    |
                    +-> apply -> validate original or fully applied snapshot -> install files
                    |
                    +-> check-compatibility -> bound source + external checker -> evidence
                    |
                    +-> release-context / publishing identity probe
                    |
                    +-> prepare-publish -> verified source + policy -> immutable manifest
                    |
                    \-> publish -> registry -> GitHub reconciliation -> platform batches
                              \-> native builds and delivery -> per-attempt outcomes
                              \-> report selected outcomes + job results -> operator summary
```

Modules own subjects rather than syntactic categories. `metadata` and `manifest`
build the work-tree model, `git` owns repository facts, `anchor` resolves release
history, `classify` combines those inputs, `groups` and `plan` expand release
decisions, and the command-specific modules own preparation, preview, application, and reporting.

## Operation-owned acquisition reuse

Adjacent consumers explicitly share an acquisition's workspace, selected history,
root/member documents and tracked listing. Capture hands these observations to
classification without repeating metadata or ref resolution. Each independent entry
acquires new observations. The owning call site consumes or drops observations before
edits, resolution or relocation. Preview reads artifact contents freshly; preparation
retains its separate prospective acquisition.

Versioning retains the full historical tree and lookup indexes with each committed
snapshot, and raw commit-parent facts separately from fresh history-availability
decisions. Complete manifest text identifies operation-owned parsed syntax. Current bytes
are acquired before syntax reuse, and historical workspace reconstruction remains lazy
and context-bound. Parsed lockfiles serve multiple binary closures within a pass;
committed graphs can be shared across passes under the same interpretation.
No observation storage backend or command-line cache controls participate in dispatch.
Compatibility's Cargo build-directory configuration remains independent of these
acquisition lifetimes. See the component guides for ownership and invalidation.

Patch generation requests only differing objects, resolving both endpoints to exact identities
before rendering. Workspace supplies byte-bounded batches and shares duplicate payloads within
each batch; the renderer retains only its current comparison in addition to that lookahead.
The admitted interval owns the shared tracked listing and scoped mode/untracked observations.
Classification retains this handle for adjacent read-only consumers, including packaging probes.
Each package applies the existing resource and packaging rules independently; sharing never
partitions shared resources or extends admission across edits, resolution or another command.

## Executable identity

Executable identity is handled by CLI parsing before workspace acquisition.
The application supplies its compiled version to publication producer and HTTP
adapter wiring, independently of component bootstrap versions. Installation
checks do not need to inspect a consumer repository to identify the executable.

## Standalone planning

Standalone use follows the existing explicit-history preparation, preview,
application and check paths. These operations have no publication-configuration
acquisition dependency. The skill selects whether to acquire configured context
and publication prerequisites or use the user's local history/target refs.
No additional tool mode, configuration schema or publication adapter is needed.
Executable integration coverage runs the complete versioning sequence without a
configuration, remote, publishing metadata or workflow and verifies the final
squashed version/content state.

## Publication preparation

The publication subject validates committed policy independently of remote state.
Its configuration owns supported native targets but no runner assignments.
Package discovery shares the unresolved Cargo-metadata acquisition boundary with
classification, projecting the binary names, registry
eligibility and archive metadata needed by publication. The optional configured
`check` composes this validation with ordinary version readiness; unconfigured
assessment performs no publication discovery. Discovery does not implement a
feature resolver or buildability preflight; the explicit native Cargo build owns
those checks. See [validation responsibilities](design.md#validation-stays-proportional-to-its-purpose).

Publication preparation composes that policy with the candidate verifier under
`publication::candidate`. The verifier owns clean-head/index checks, tracked
input containment, first-parent membership and candidate-relative version
validation. Its typed request comes from publication preparation, not another
executable or argument parser. Real candidate-boundary tests and the in-process
verification sequence belong to `crp_publication`; source facts are acquired by `crp_workspace`.

Candidate verification calls versioning's typed check operation, not application
dispatch. Workspace observations contain exact dependency edges; versioning derives
groups and their verdicts from those facts without an upward workspace dependency.

The preparation boundary fetches the configured GitHub branch through a
per-invocation Git credential helper and captures its resolved commit. It does not
depend on a local remote nickname or modify global authentication configuration.
Preparation preserves the recorded lockfile without a full Cargo resolution.
The actual publication and native build commands use `--locked`. The publication
manifest then contains repository-relative paths and all exact package requests.
Canonical serde serialization supplies its SHA-256 content identity; schema,
paths, configuration and identities are revalidated on read and before writes.
Atomic no-clobber promotion prevents a different intent from replacing an existing
handoff. Outcomes are not part of that identity and belong to separate artifacts.

## Planning report validation

Artifact-only planning shares the report producer's serde model. Report loading
validates the schema and cross-package identities before consumers build dependency
graphs or version targets. Analysis ordering follows recorded dependencies rather
than exact-version grouping. Compatibility selection follows group closure and separates supported consumer contracts
from unsupported procedural-macro members. The report retains Cargo's target distinction
independently of consumer policy so artifact-only selection matches execution.
Dependency and dependent references must name a reported workspace target; an
incomplete report cannot silently remove a relationship from release assessment.
Classification and report validation share the status derivation from anchor,
declared version, and change evidence. Deserialization cannot manufacture a pending
release without a version increase or comparison evidence for an anchorless package.

Report group validation separates member ordering from uniqueness. Ordinary sortedness
checks the order, while one membership set rejects repeated members within or across
groups. Together these enforce strictly increasing members without a redundant strict
comparison. Shape tests keep package references reciprocal while independently varying
group size, canonical naming, ordering and uniqueness.

## External compatibility evidence

Compatibility is a separate explicit operation, not part of offline classification.
Prepared inputs and resolved previews already carry source identity, so the checker
consumes those artifacts rather than extending report schema solely to make an
unbound report executable. Fresh checks capture inputs for their own read-only
report and share that acquisition with classification and checker selection. Preview checks use the
retained prospective manifest and share versioning's typed resolved-state
verification without producing publication-target JSON.
After checking the selected inputs, compatibility retains only their original repository
root alongside the acquired workspace and selected checker manifest. Captured paths and
resolved file contents are released before checker execution. The original root still
selects the compiler-cache namespace and all Git baseline worktrees, including for checks
of a retained candidate.

Each compatibility invocation builds its report and target selection from admitted
source with current provenance. An adjacent report never supplies admission or targets.

Compatibility owns explicit comparison exceptions from the CLI. It validates the selected
package, baseline version and reason without changing target selection, offline classification
or semantic-decision vocabulary. Exceptions validate the report's anchor version and retain
input admission; only unexcluded anchored packages require checker identity, compiler cache,
canary, execution and a baseline worktree. Every comparison uses `--baseline-root`.
Evidence distinguishes caller-reviewed exclusions from checker output and automatic capability
exclusions. Operational failures never become explicit exceptions.

The supported checker performs default full Cargo metadata on its current workspace,
then resolves and builds separate placeholder projects. Compatibility first admits that
same default resolution with `cargo metadata --locked`, under the checker environment.
This prevents an absent or stale assessed lockfile from being installed by the checker's
metadata invocation. It does not force dependencies offline or freeze the checker's
dependency-source observations or placeholder resolutions. The identical-source canary
owns a separate temporary fixture.
All-excluded runs skip this checker-specific preflight and worktree creation while retaining
selected-input and exact-anchor-version admission.
Read-only stages rely on the stable-input command contract rather than repeating
source fingerprints around each subprocess. Original admission accepts captured initial
or completely applied state; candidate admission checks captured final state and supplies
the classification's acquired workspace for that unchanged interval.

The checker receives all features and one detached Git baseline source per anchor
commit group. Historical Cargo workspace metadata selects each package's manifest
directory inside that source, so `--baseline-root` identifies the workspace member
rather than recursively discovering same-named excluded fixtures elsewhere in the
repository. The checker interprets a direct `Cargo.toml` value as that manifest's
containing directory and still scans nested directories, so this value cannot
exclude a duplicate fixture nested inside the package. The group shares the acquired
worktree until all of its comparisons finish, then the operation removes that worktree
before acquiring the next commit. A small identical-source library canary validates
its ability to run. A short
workspace-identity-keyed target directory avoids generated Windows path
length problems while retaining compatible compiler artifacts across assessment
passes, without affecting other Cargo commands. Checker findings and
execution errors remain distinct; a completed comparison supplies a semantic
floor, not the author's compatibility judgment. Empty supported-target sets do not invoke
external tooling or create baseline worktrees. Unsupported macro records are seeded
before checker acquisition and survive failures in supported comparisons. Only supported
targets with an anchor drive baseline creation and checker preflight.

Checker lookup separates PATH order, file eligibility and observation-error decisions
from native metadata and canonicalization. Credential-removal decisions consume observed
environment names and an injected removal operation; the native command owns applying
those removals. These decisions remain library mutation targets without acquiring external
state. Real source verification, compatibility orchestration and canary execution are
integration boundaries, covered through retained evidence, stale-input rejection and
checker invocation assertions rather than library mutation runs.
New decisions belong outside the excluded acquisition adapters so they retain
in-process mutation coverage.

Baseline versions come from the admitted report, and baseline source comes from detached
Git worktrees keyed by full commit SHA. Targets sharing a commit share one worktree,
while distinct commits use and finish one source at a time. Unanchored targets record
`no-baseline`; excluded and unanchored targets create no worktree. The group registers
its successfully created worktree before verification and explicitly finishes it after
acquisition or comparison failure, preserving cleanup errors beside the operation
failure. `check-compatibility` performs no registry
baseline lookup and does not query Cargo feeds for workspace crates. Rustdoc compilation
still resolves normal Cargo dependencies from the local cache or configured Cargo sources.
Incomplete evidence is persisted before checker errors propagate. Simultaneous comparison,
diagnostic delivery and persistence failures retain their independent diagnostics.

The identical-source canary requires a recognized unchanged summary from the
same checker protocol used for real comparisons. Updating the configured checker
pin requires reviewing its exit-status and summary output against the parser;
unknown output remains an operational failure rather than a compatible result.

The report identifies every package's release-history or anticipated-parent anchor.
Compatibility admits each immutable source after worktree creation and preserves cleanup
failures in its outcome. There is no separate historical registry path.

Registry preflight reuses exact registry observations and resolved-plan inspection.
The plan-scoped form fails closed for unavailable or never-published targets;
workspace discovery remains an explicit advisory. Neither form performs package
administration.

## Registry publication boundaries

Registry observations distinguish an absent exact version from an unavailable
query. Cargo owns workspace packaging, verification and dependency-ordered
uploads; the application selects only missing requests and rechecks availability
after the attempt. Outcomes preserve partial completion and distinguish a dry-run
plan from confirmed delivery. Each attempt writes a new outcome file rather than
overwriting intent or earlier receipts.

The Cargo credential provider acquires a fresh GitHub assertion and crates.io
token for Cargo's initial read preflight and independently per upload after package
verification. Cargo requires that preflight credential even for the public crates.io index;
returning a missing-credential response aborts publication. Read requests have no package
fields. Every issuance validates the protocol, registry and session and rechecks source
identity; publish requests additionally validate the package, version and checksum shape.
Responses disable caching and cross-operation reuse. Unsupported operations and malformed
requests receive Cargo's structured error response without acquiring identity.
Cargo hashes the same archive handle it uploads; the
provider does not reopen Cargo's generated archives. Package normalization and
locked verification belong to Cargo, not a second archive-closure inspector.

Cargo starts short-lived provider processes. Invocation-owned temporary files
therefore retain identity context and issued token leases for the parent to revoke
after Cargo exits. They live outside source and publication artifact directories,
are never transported between jobs, and are removed when the attempt completes.
This avoids a separate credential broker service or token-renewal scheduler.
Registry and GitHub credential variables are removed from Cargo's environment;
the provider receives only its private context location. This is credential
handling within the trusted publication job, not process isolation from reviewed
build code running under the same account.
Registry, native and compatibility compilation share the fixed credential-name
list while their adapters remove named registry tokens and apply operation-specific grants.

OIDC HTTP errors report the operation and status without echoing response bodies,
and credential values have no diagnostic representation. Revocation and temporary
directory failures remain failed outcomes even when uploads succeeded. The
registry build directory is independently owned, so packaging cannot dirty a
source checkout merely because that repository has no target-directory ignore.

## Native binary execution

Archive encoding runs inside `crp_native` using a maintained ZIP library.
It streams the staged executable, preserves the archive entry metadata, finalizes
the ZIP and computes its SHA-256 sidecar without archiver subprocesses.
Native's item deadline and cancellation remain in force during compression and
hashing. The component guide owns the codec and buffering details.

`crp_publication` owns platform-batch coordination behind `publish binaries`.
That command consumes frozen manifest-linked batches; runner assignments
and workflow timeouts belong to the shared action. It supplies validated, non-wire
build requests to `crp_native`. Batch/delivery decisions stay in publication;
`crp_native` owns source and artifact execution validation. Pure decisions are
unit tested in the component; real filesystem and process behavior belongs in its
boundary tests, and executable-connected contracts belong in the application's
native integration suite.

The controller repository supplies Git objects and the shared target directory,
while each release tag selects a disposable immutable source worktree.
Missing objects are fetched by exact commit from the configured GitHub repository;
the caller need not have a local remote named `origin`. Fetch authentication is
scoped to that repository-read command, not inherited by compilation.
The controller workspace's repository-relative location is retained for nested
Cargo projects. Build commands execute there and rustup selects a tracked
toolchain within that source repository; the engine needs no repository-local
PowerShell toolchain adapter. Source preparation verifies the compiler's actual
native host before building.

Owned process groups implement cancellation and deadlines. Build environments
exclude upload credentials and controller toolchain overrides. Independent
packages retain separate Cargo invocations, while compatible target artifacts
are shared. The batch retains source cleanup diagnostics alongside publication
outcomes, including both Git-worktree and directory cleanup failures.
The GitHub asset adapter owns its executable and token separately. Integration
tests supply a native protocol fixture without altering process-global
environment or introducing a second release-command implementation.

## GitHub reconciliation and reporting

GitHub reconciliation checks the complete registry prerequisite before writing
tags. The source-candidate classification is shared across missing-tag requests
and compares the fetched first-parent descendant against the original publication
source's version anchors. Per-package eligibility requires unchanged released
content and the exact requested version. Bounded creation retries refresh that
candidate; a version superseded before tagging produces the explicit operator
handoff rather than another version or broader credentials.

Existing tags retain their commit identity and bypass candidate selection.
Historical package identity is checked without imposing today's configuration or
group policy on an old tag. Reconciliation carries that verified commit into
release requests and batches without replacing it with another tag observation.
Binary releases name the established tag explicitly,
and creation requests retain its observed commit instead of an implicit branch
target. A competing ref created at a different commit is preserved but does not
authorize this attempt's release or binary work.
Paginated asset inventories determine which archive/checksum pairs remain incomplete.
Tag failures retain per-package diagnostics and do not discard valid batches for
other releases. Batch identity hashes the complete native request set, including
tag source commits, independently of a workflow attempt.

The REST client owns structured tag/release/issue operations; publication's asset
adapter retains GitHub CLI upload through native process supervision and the
archive-file interface. Both use the invocation's repository token. Git supplies
source objects independently of either forge API boundary.

Outcome artifacts add optional GitHub run/attempt attribution; publication intent
does not. A receipt is the reporter's internal projection of a phase outcome, not
another operator-managed artifact. The final reporter selects the latest applicable phase receipt for the
current publication/run, then matches binary receipts to the batches named by that
GitHub outcome. A binary receipt cannot precede the reconciliation attempt that
observed the missing assets, even if the batch identity happens to match.
Platform job failures and cancellation remain authoritative over old receipts.
Missing manifests or receipts produce an incomplete report and operator issue,
never reconstructed intent from the current branch. Invalid or ambiguous receipt
evidence does not discard the independently acquired platform job failures.

`release-context` gives both local planning and shared workflows the same
configured baseline and concurrency identity. It is read-only apart from fetching
Git history and does not require clean source. The separate publishing identity probe
exchanges and immediately revokes OIDC credentials without publishing, allowing
caller/workflow registration to be verified before a live release.

## Reusable action boundary

[`folo-rs/cargo-release-plan-action`](https://github.com/folo-rs/cargo-release-plan-action)
owns its root composite, reusable workflows and installation bootstrap.
The boundary follows the repository's benchmark-action distribution pattern:
Rust implements release operations, PowerShell prepares tools, and YAML supplies
jobs, permissions and artifact transport. Action-local implementation details
belong to that repository; the public book owns the consumer contract.

The action manifest selects its tools and supported native runners. Released
executable cache identities include the tool version, operating system and
architecture. Path installation builds the selected checkout instead of
restoring a released executable. The installation compiler is selected separately
from the consumer's or a tagged source's toolchain.

Folo's source-installed controller comes from the invocation checkout, while
immutable worktrees provide package sources. This permits the application to
publish itself without requiring its proposed version to be installed first.
The action's release pipeline separately verifies exact published packages and
promised archives without accepting source fallback or cached executables as
archive evidence. Source-mode acceptance does not satisfy that release gate.

## Subprocess boundaries

All repository access goes through `GitRepo`, which spawns the installed `git`.
The tool therefore follows the repository formats, filters, configuration, and
extensions the maintainer's Git understands instead of maintaining a second Git
implementation.

The subprocess boundary also covers `cargo metadata --no-deps`,
`cargo package --list`, and explicit offline preparation/preview. Classification never
runs a build or a full dependency resolution.

Git paths remain repository-relative and `/`-separated. Operating-system paths
from Cargo are converted once when they enter the manifest model. NUL-delimited
Git output is used for file names and decoded strictly as UTF-8; substituting an
invalid byte could collapse two different paths into one. Other command output
is decoded lossily because replacement there affects only diagnostics.

Every subprocess receives a fixed locale and disabled Cargo color. One routine
Git failure must be interpreted in process: a path absent from a revision. A
translated diagnostic would otherwise turn ordinary package creation or deletion
into an error.

Output capture and nonzero exits belong to integration coverage, including
repository-independent Git operations in disposable directories. Tests that need
repository state use explicit hermetic integration fixtures. The source tree's
Git metadata is never a test prerequisite.

Cargo subprocess arguments retain the required `Cargo.toml` basename even when
canonicalized captured inputs record another spelling. This conversion follows
the containing directory's probed alias behavior; it never redirects a distinct
manifest on a sensitive filesystem. Git lookups continue to use recorded spelling.

### Test boundaries

`cargo-release-plan/tests/integration/compatibility_lifecycle/` separates the shared
process harness from captured-input admission, checker execution, independent target selection
and mutation/relocation scenarios. The topic modules share fixtures and evidence
assertions without sharing test execution or weakening source verification.

`cargo-release-plan/tests/integration/native_binaries/` owns the unified executable's
source, build, archive and cancellation contracts. Publication's native boundary
tests own GitHub asset delivery and recovery; `crp_native/tests/boundaries/` owns
filesystem and supervised-process adapters. `just release-binary-smoke` and ordinary
test/coverage selection reach these owners.
Fixture Git invocations reuse an owned empty global configuration rather than
platform null devices, including commands inherited by native execution.
The [careful runner](../../../docs/build-and-tooling.md#careful-test-execution)
isolates compiler instrumentation at test launch; production build commands keep
the caller's configuration and the source's toolchain selection.

Cancellation fixtures retain the handshake phase, controller status and captured
output before asserting or removing failed source worktrees. Output readers notify
the fixture without reaping its process, preserving ownership until signalling is
complete. The Windows console launcher forwards the controller's full native exit
code and captures its diagnostics alongside launcher failures. Early-exit fixtures
exercise both normal completion and failure before a build-script connection.

Candidate-boundary tests in `crp_publication/tests/boundaries/candidate/` cover actual
Git history, tracked-input semantics and real Cargo verification.
Workspace snapshot acquisition has its own boundary tests. Native scheduling and
last-chance watchdog policy are maintained by the fixtures and nextest configuration.

Registry-publication boundary tests exercise real Cargo and its credential-provider
protocol through the production provider against an isolated sparse registry and identity service.
Cargo's own test-only crates.io transport routing preserves the canonical credential identity
without rewriting requests or relaxing production registry validation. The fixture links the
provider through the nonpublished
[`crp-publication-test-helper`](../../crp-publication-test-helper/docs/implementation.md),
built once per boundary-test process. The path-only development dependency keeps that helper
in the publication component's test dependency graph and out of published archives.
Tests cover preflight and verification ordering,
archive and lockfile identity checks, per-upload credentials and partial
publication without production registry access. Protocol and fixture mechanics
are documented beside the helpers that depend on them.

The registry runtime boundary supplies credential sessions, Cargo process results
and retry delays, bound to native operations by the CLI. Its integration tests
exercise source and registry recovery through owned local services, not production
publication. This is a testing boundary, not a selectable publication backend.

The [workspace in-process boundary](../../../docs/testing.md#unit-tests-stay-inside-the-process)
applies to every fixture and acquisition call. Avoiding Cargo metadata or keeping
a real Git history small does not make an acquisition test a unit test. Tests of
real Git, Cargo and filesystem adapters belong in Cargo integration targets;
decision tests supply acquired values without calling those adapters.

Component `tests/boundaries/` targets preserve direct assertions on acquisition,
files, repository state and foreign error causes. Exact private conditions are
asserted by the owning unit tests, not exposed as a test taxonomy.
The real Git fixture is for integration tests only. Pure Git helpers construct inert handles and
tree entries without observing the host.

The executable-connected `cargo-release-plan/tests/integration/` suite stays in
the binary's package: Cargo supplies `CARGO_BIN_EXE_cargo-release-plan` only to that
package's integration targets. This is the executable-ownership exception to the
usual implementation-crate test layout, not a second implementation or nested
build harness. The shell also checks its internal command wiring.

Captured-input decisions use acquired metadata and a read-only per-directory case
probe. Unit tests supply regular-file, missing-file and error observations, mixed
directory case rules, and exact candidate/replacement bytes. They verify the
persisted fingerprint framing, Unix execute-bit interpretation, alias collapse
without new input admission, and retained verification ordering independently of
the host filesystem. Windows path-prefix conversion and Unix mode interpretation
are compiled for all test hosts because those transformations are pure.

Released dependency discovery resolves Cargo's dependency paths against the same
canonical member index as exact-version grouping. Equivalent member and dependency
spellings, including Windows verbatim paths, retain the same graph in ordinary,
prepared and fresh compatibility reports. Filesystem resolution stays in metadata
acquisition; membership decisions use acquired observations in unit tests.

Offline resolver invocation and changed-artifact selection have in-process cores
that preserve arguments, working directories, bytes and errors. Preparation and
preview retain integration-owned Git/Cargo workspace orchestration and completion
output. Convergence receives a digest operation alongside the resolver pass:
production uses Git hashing, while unit tests provide in-process state identities.
Their decision helpers, changed-write selection and convergence loop remain
mutation targets. Read-only verification separately tests live-input validation
before retained-candidate validation. Only the corresponding real acquisition and
process adapters are excluded from mutation discovery.

Writable fixtures derive their paths and recursive cleanup roots from their own
temporary-directory owners. Production canonicalization and emitted artifact
paths are observations to assert, never authority for fixture writes or cleanup.
This remains true when an assertion unwinds or a path helper is mutated.

Pure decision and validation tests own the combinations of versions, dependency
forms, captured-state differences, and artifact selections. They use small inputs
without acquiring repository state or resolving a Cargo workspace. Orchestration
tests inject acquisition at its existing boundary so they exercise production
ordering, including rejection before writes and completion-marker invalidation,
without rebuilding a successful preview for every failure case.

Proposal generation injects artifact operations into its command core.
Its unit tests retain acquisition and publication order,
plan generation, rendered output, and error propagation without touching files.
Proposal publication also checks stale-output invalidation and failed-write cleanup.
Real artifact path interpretation and file access stay in integration coverage.

Anchored classification converts acquired evidence into a verdict through an
in-process boundary that owns version-regression rejection and evidence retention.
Proposal tests observe exact alignment outcomes for moving members and members
retaining published versions. Final group validation is exercised independently
of normalization, including non-publishable targets, so its plain/equal-version
invariant remains observable even when normal generation already ensures it.
Semantic decision notes use the shared diagnostic sink to expose their decision
level and version inputs without capturing process-global stderr.

Report and check share synthetic classification snapshots with inert repository
handles; their in-process tests never acquire Git, Cargo or filesystem state.
The check core owns classification failure propagation, diagnostic-derived
verdicts and optional packaging coordination. Packaging observations remain
non-gating regardless of the release verdict.

Report publication separates artifact construction and sequencing from the
filesystem adapter. The core selects publishable assessments and nonpublished
version targets, emits the selected patches verbatim, and completes only after
all patches succeed. The adapter owns invalidating the previous marker before
replacing the patch tree and staging JSON beside its destination before promotion.
Integration tests retain replacement and failed-staging coverage; library tests
observe complete report contents, patch selection, publication order and errors.
Only the real classification/publication adapters are excluded from mutation
discovery.

Analysis-order and semver-target command cores acquire a validated report through
an injected loader and serialize the existing selection algorithms' results.
Small unit fixtures connect acquisition and errors to actual JSON output rather
than duplicating graph and group-selection matrices. The filesystem adapters
retain integration coverage for path forms, malformed reports, read-only artifact
consumption and execution without workspace discovery.

Expanded-plan inspection injects captured-state validation, retained-candidate
verification and workspace acquisition into the shared in-process orchestration.
Unit tests observe validation selection and ordering, propagated failures, the
intersection of publishable and selected targets, and complete serialized output.
Only the thin adapter that reads the artifact and connects real Git/filesystem
operations is excluded from mutation discovery. Integration coverage verifies
that inspection uses read-only application validation and rejects stale live or
retained workspaces without resolving Cargo again.

Preview's manifest-edit computation has in-process tests for complete root/member
edits, dependency rewrites and read/parse failures. Application accepts only the
captured preview; admission tests reject incomplete input before filesystem
acquisition, and boundary tests verify exact writes and dry-run preservation.

Integration tests establish the real Git, Cargo, filesystem, and executable
connections: history and index semantics, manifest discovery, offline resolution,
captured-workspace identity, and a complete CLI release-plan round trip. A test
classifies each unchanged workspace state only once where the resulting report
can establish all its assertions. Output-format combinations belong to renderer
tests, not additional repository classifications.

Fixtures remain independently mutable. Immutable Git initialization and empty
global configuration can be shared within a test process, while commits still
use Git's normal index and filtering behavior. Process-local reuse must not be
assumed to span nextest's separate test processes. Both native and mutation runs
use Cargo's test classifications: ordinary testing includes integration targets,
while mutation testing selects only library unit-test targets under the
[workspace policy](../../../docs/testing.md#mutation-testing-target-selection).

History acquisition belongs in integration tests using small hermetic Git histories
without loading Cargo metadata. These verify first-parent ordering, manifest selection and endpoint
retention directly. Local shallow fetches exercise missing-parent evidence and
preserve the distinction between a truncated branch and a true root in the same
repository; commit messages remain separate from parent headers.

Installation acquisition belongs in integration tests using small temporary repositories without
Cargo metadata or resolution. They distinguish historical blobs from work-tree
files, check ancestor and filename configuration precedence, and retain missing
versus unreadable-input behavior. Pure source-comparison and patch-applicability
tests cover the decisions independently of acquisition.

Released-file discovery acquisition belongs in integration tests using small Git indexes and filesystem fixtures
without constructing or resolving Cargo workspaces. They exercise selection,
presence, modes and cleaned blob bytes at the acquisition boundary. Optional
reads and hash-input validation inject metadata and byte-read observations so
disappearance between operations, permission failures and unsupported input
rejection remain deterministic without races or delays.

Filesystem identity tests cover native path spelling and missing-path handling
without assuming case sensitivity from the operating system.
Artifact path resolution accepts injected canonicalization and directory queries
for deterministic operational-error tests. A transient failure must propagate even
if a subsequent query would succeed; tests do not depend on filesystem races or
the host account's permissions. Output staging is tested before promotion so its
same-directory placement, complete contents, and unchanged destination are observable.

## Workspace snapshots

`cargo metadata --no-deps` supplies candidate current members and normalized
dependency relationships. Git-tracked manifests constrain that candidate set.
The current model keeps both every tracked version target and the publishable
`WorkPackage` projection used for classification. An untracked or ignored
manifest found through a member glob can become neither a version target nor a
release assessment. Each tracked current member manifest is loaded and parsed
once per work-tree snapshot; its parsed document and derived package facts are
shared by version-target construction, exact-dependency discovery, and the
publishable projection. Historical workspaces cannot use Cargo without checking
out each commit, so `Snapshots` reconstructs them from tracked manifests.

The reconstruction starts from the root package and declared member patterns,
then follows in-workspace path dependencies to a fixed point while honoring
`exclude`. Explicit members may use `[package] workspace` from elsewhere in the
same Git repository; their workspace-relative parent components are retained
while Git access remains repository-relative. A non-virtual root is always a
member. Parsed manifests are cached per commit because anchor resolution and
content comparison revisit the same snapshots across packages and preview passes.
Reuse is scoped to one operation and bound to the repository, workspace location,
probed path-case rules and registry interpretation. Committed lockfiles share that
cache lifetime; candidate metadata, contents and lockfiles, history-ref resolution
and drift checks are reacquired on each pass.
Historical manifests are read by recorded blob identity in a batch; text decoding
and parsing remain demand-driven so unrelated manifests do not affect membership.

Each snapshot resolves the package fields that may inherit from
`[workspace.package]` and the path dependencies inherited through
`[workspace.dependencies]`. Typed TOML values are retained for comparisons so
formatting changes do not masquerade as inherited-value changes. Dependency
table kinds are retained so versionless dev dependencies omitted by Cargo do not
create false inherited-value changes.

Exact dependencies are discovered from effective raw declarations, not Cargo's
normalized requirements. Both package identity and resolved member directory
must match. Parsing the entire suffix after `=` as a SemVer version enforces a
complete triplet and rejects compound requirements; separate prerelease and
build-metadata checks retain the plain-release-only rule.

Dependency unit tests use synthetic metadata and parsed manifests for declaration
and exposure decisions. Tracked-member selection uses an inert repository handle
and recorded paths, without initializing Git. Real Git and historical path
acquisition belong in integration fixtures. Canonical fallback integration tests
use equivalent filesystem paths without requiring symlink privileges.
Exposure tests retain defining origins through private intermediaries, distinguish
shared origins from their suppliers, and exclude build and development edges at
every hop. Closure is independent of package visitation order.

## Classification

Classification combines one current work-tree model with package-specific
historical snapshots:

```text
baseline first-parent commits
        |
        +-> package timeline -> anchor snapshot
                                      |
work-tree metadata -------------------+-> released-content comparison
                                      +-> inherited-value comparison
workspace lockfiles ------------------+-> installable binary closure comparison
```

### Anchor and change set

Only first-parent commits that can affect a parsed manifest are reconstructed,
plus the newest and oldest commits needed to distinguish a true root from a
shallow boundary. `anchor` walks the resulting package timeline until it finds a
version change, package creation, or insufficient history.

A package not published by the baseline bypasses the walk and becomes new.
Within a walk, an unpublished manifest is skipped rather than treated as absent:
withdrawal releases nothing, but an earlier published version can still be the
anchor.

After resolving the anchor, each side independently supplies the package
directory, packaging rules, resources, nested-package boundaries, and default
README. This keeps moves and changes to packaging structure comparable.

### Content identity and file modes

File equality uses Git object ids. `git hash-object` applies the same clean
filters and line-ending conversion used when committing, so work-tree bytes are
not compared directly with already-filtered historical blobs. The cleaned
work-tree blobs are written into Git's object database and read back by object id
when a patch needs their bytes. This keeps verdict and presentation on the exact
same filter result without changing refs, the index, or work-tree files;
unreachable blobs remain subject to ordinary Git garbage collection.

Historical file modes come from `git ls-tree`. Work-tree modes start from the
index and overlay `git diff-files --raw`: on a checkout with `core.fileMode`
enabled, an unstaged executable-bit change is observed; when it is disabled, the
index remains the stable fallback. Indexed symlink modes are retained as well
because `core.symlinks = false` can materialize a link as an ordinary work-tree
file containing its target text.

File bytes are loaded only after object identity differs, because mode-only
changes render directly and bytes are needed for presentation rather than the
verdict. Each released path first resolves to a terminal identity. Ordinary files
retain their own blob and mode. A symbolic link reads target text without
following the filesystem, normalizes the relative Git path, and follows only
tracked links within the workspace. A visited-path set detects cycles without a
depth threshold. Historical targets come from tree modes and link blobs;
work-tree targets combine effective Git modes with native-link or placeholder
observations. The terminal regular file then supplies the blob identity and
executable mode while the original link retains its archive path. A terminal
directory enumerates its direct tracked children and recursively maps every
terminal file beneath the link's archive prefix. The active directory set rejects
links back into a directory already being expanded.

Each recursive level filters physical descendants at the endpoint's present
nested-package boundaries, then applies package rules to the resulting archive
path. Before resolving a symlink root, the compiled packaging policy conservatively
decides whether any descendant can be selected; definitively excluded subtrees
are skipped without inspecting a broken or cyclic target. Allow-list pruning uses
only complete literal path components before glob syntax, and deny-list pruning
is disabled when negations are present, keeping ambiguous patterns conservative.

This resolution happens before work-tree hashing. `git hash-object` receives only
terminal regular files, so filters and line endings preserve the ordinary
content-identity model without allowing Git or the filesystem to dereference an
unvalidated link. Each work-tree component leading to the terminal file is
inspected without following links; a symlinked ancestor stops assessment before
the path can escape the workspace.

### Package boundaries and resources

Tracked nested manifests define package boundaries independently of workspace
membership. The current side narrows that set to paths still present on disk, so
a deleted nested manifest no longer excludes its former subtree.

Manifest-named resources are resolved separately because they may live outside
the package directory and bypass `include` and `exclude`. Resources outside the
package are flattened to the archive root, matching Cargo's layout. Their
tracked state is queried explicitly so an untracked external README cannot affect
a verdict.

Path case is probed at the workspace root and reused throughout each current and
historical snapshot. Relative-path matching compares whole components and retains
Git's recorded suffix. Historical manifests, configuration and lockfiles resolve
to recorded tree paths before blob lookup. Implicit path members use recorded
directory keys, so dependency aliases cannot omit members or introduce duplicate
membership. The manifest-history pathspec follows the same probed rules.

The read-only filesystem probe forwards directory entries and case-flipped entry
checks, without following symbolic links, to a pure decision function. Unit tests
exercise both possible filesystem responses and ambiguous entries independently of the host volume;
real-filesystem regressions verify the acquisition boundary. An inconclusive probe
chooses case-sensitive matching, which does not widen the selected content.
Insensitive historical selection uses a full Git tree listing: Git can record
files under differently cased directory prefixes that merge in the checkout,
and `ls-tree` cannot express case-insensitive pathspecs. Final packaging and
resource matching determine the released files, not the breadth of the listing.
Cargo's own reserved packaging names and include/exclude patterns retain their
literal matching semantics.

### Patch rendering

`diff` implements a bounded Myers line comparison. Its working set follows the
edit distance rather than total file size, and it falls back to a whole-file
replacement after the budget is exhausted. The fallback remains a correct patch
and cannot change the verdict, which was already established from object ids and
modes.

The search preserves the furthest candidate after taking each edit, not merely
the furthest predecessor. Deletion advances the old-line position and insertion
does not, so equal predecessor positions require deletion. Forward search and
backtracking use the same choice. Small overlapping-line fixtures verify valid
line consumption, minimal edits within the budget, and valid replacement below
that budget without selecting a preferred spelling among equivalent scripts.

The renderer carries a file's content and mode together so an absent side cannot
accidentally receive a mode. Binary files receive presence and mode headers but
no textual hunk.

### Lockfile closures

`lockfile` parses only package identities and dependency references. Each
package with an installable binary target starts a breadth-first walk from the
source-less entry matching both its name and declared version. Name alone is
insufficient because another path dependency can share it; missing source alone
is insufficient because that dependency can also be source-less.

Dependency references are matched by every component Cargo writes: name, then
version and source when present. Parsing indexes these components and resolves
each textual edge to exactly one entry index once, so closure walks do not
search the package list. An unresolved or ambiguous edge makes the lockfile
incomplete and stops classification. A visited set terminates cycles. The root
is excluded from the result even if a dependency cycle reaches it.

The parsed work-tree lockfile is shared across all binary packages.
Historical lockfiles are shared by packages with the same anchor commit, so a
workspace-sized endpoint is parsed once rather than once per package.

An endpoint-specific installation graph supplies effective normal and build
declarations for every tracked workspace member, including unpublished members.
At each matching source-less lockfile node, outgoing edges must satisfy the
declaration's package name, version requirement, and source identity. Checking
only name and version would admit a same-named development dependency from a
different source. Applicable patches and named-registry configuration participate
in that source comparison. Direct path declarations and path patches retain their
manifests' exact package names and versions, including excluded targets. A broad
compatible requirement cannot distinguish separate source-less packages.

An unavailable installation-only path identity is required only when a binary
closure actually reaches that declaration. Unrelated library assessment does not
depend on reconstructing install-time resolution.

Source comparison accepts identical URLs directly and otherwise supports Cargo's
ordinary ASCII hierarchical spellings, including trailing-slash, `.git`, and
GitHub normalization. Missing registry mappings, unknown protocols, and unequal
URLs needing unsupported normalization produce operational errors rather than
silently excluding an installation dependency.

The dependency-table selector is shared with manifest rewriting. Canonical
hyphenated table names take precedence, including when empty; otherwise supported
legacy underscore spellings participate. Reading and rewriting therefore agree
about which declaration Cargo uses.

Both endpoint target shapes come from explicit manifest target declarations and
Cargo's automatic binary layouts, while respecting the manifest's `autobins`
control. Work-tree automatic discovery considers only tracked
paths that remain present, so an untracked or ignored source file cannot turn a
library artifact into an installable binary artifact.

Each endpoint that has an installable binary target must have a lockfile resolving
the package at its corresponding declared version. An endpoint without such a
target contributes an empty closure and does not require a lockfile. Endpoint
selection belongs to closure comparison itself, so classification needs no
separate binary-target gate. Missing or
incomplete required lockfile data stops classification because regenerating
historical resolution would violate the offline, no-full-resolution boundary. A
package absent from the baseline returns as new before lockfile comparison
because it has no historical artifact.

## Check and report

`check` and `report` consume the same `Classification`; neither recomputes release
rules. `check` renders failing package and group verdicts in text and optionally
as escaped GitHub workflow commands. Its packaging probe compares Cargo's list
with the exact work-tree selection produced by classification.

`check`'s verdict is read back from the rendered diagnostics rather than
recomputed from the classification, because every gating rule already appends a
line. A rule added to the rendering therefore cannot be reported without also
failing the check, which a second condition kept in step by hand would allow.

Some rules are properties of the manifests rather than of the released-content
comparison. An intra-workspace requirement must name the version its target
declares, which is checked against the normalized requirement `cargo metadata`
reports, so a bare requirement arrives as a caret one and both spellings that
name the version are accepted. An anchored package must move incompatibly
whenever an allow-list-based public origin does, compared against each
package's own anchor so an increment that landed in an earlier pull request
still counts.

Version-group discovery reads effective declarations from every tracked member
before the publishable projection is built. It resolves local path identity,
dependency aliases, workspace inheritance, dependency kind, and target-specific
tables without a full Cargo resolution. Exact requirements are validated from
the raw effective TOML because Cargo normalization loses suffix and compound
syntax. Validated declarations retain their source and target identities for
stale-version diagnostics. The resulting undirected edges are reduced to
deterministic connected components independently of release classification.

`apply` preserves each requirement's exact-or-compatible spelling while
rewriting the version it names, so applying a plan maintains both forms rather
than having to re-derive them. A hand-written requirement of the wrong form is
therefore caught by `check` rather than silently corrected, which is the right
split: it is a manifest edit, not a release decision.

Which dependencies are public is read in `metadata` from each package's
`allowed_external_types` allow-list, whose leading path segments name crates.
Matching follows `wildmatch`, the pattern language cargo-check-external-types
itself uses, against library target names taken from the target rather than
derived from the package name, so a `[lib] name` override cannot silently break
it.

Allow-list names resolve to defining workspace packages reachable through normal
dependencies. A separate transitive closure follows those owners' declarations,
conservatively including their entire declared public surface. Delivery paths do
not contribute identities merely by sharing an origin. Both traversals visit each
package once, exclude the root and tolerate cycles with a bounded work list.

Classification and reports retain the sorted public-origin closure separately from
ordinary dependency edges. Proposal generation, its invariant checks, prospective
classification and readiness all consume that closure with the same compatibility
key. Preview uses the semantic breaking minimum, including patch movement for
the zero-major, zero-minor series. Requirement rewriting and exact-version groups
continue to use Cargo dependency edges, independently of exposure.

`report` serializes the full package and group assessment, then writes patches
only where file differences exist. It removes the earlier `report.json` entry
without following its referent, accepting absence but propagating removal errors before
replacing the patch tree, and writes the new marker through a same-directory
staging file after every patch succeeds. A failed rerun therefore cannot present
stale JSON and a partial patch set as one complete assessment.

## Plan resolution and application

Proposal generation turns caller-supplied semantic change decisions into ordinary
plan increments. It uses the shared group and plan resolver for version algebra
and target expansion rather than reproducing those rules in workflow scripts.
Group realignment and dependent release propagation settle together before final
plan invariants are checked. Pure Rust scenario tests exercise the generated
outcome, including no regression, complete group alignment, and release coverage
for rewritten dependent requirements.

The repository's PowerShell boundary invokes artifact commands and handles
compatibility subprocesses and registry publication probes. Registry availability
is not evidence for the Rust tool's offline release decision.
Expanded-plan inspection uses the shared target resolver and application dry-run
validation to return publication-eligible names and the evidence manifest. Workflow
adapters therefore do not maintain another plan-schema validator or rediscover
publication eligibility from package naming.
Inspection and compatibility verification share the candidate-location and
captured-state checks, so metadata cannot direct a caller to an unchecked workspace.
Output destinations are caller-owned choices. Proposal, report, preparation, preview
and compatibility writers perform their normal artifact operations without comparing
destination paths with source or configuration inputs.

`plan` owns both planning stages and the resolution shared between them. It first
resolves package and group entries into one target version per tracked version
target. Levels combine by taking the highest and matching explicit versions
coalesce. Mixed decision kinds, conflicting explicit versions, regressions, and
non-plain group targets fail before writes.

A plan's stage decides what resolution guarantees. A proposed plan may reach
packages it does not name, which is how a decision about one group member moves
the group. An expanded plan must resolve to exactly the set it names and must
already carry a version for each, because that document is what a caller
recorded; reaching another package means the exact dependency graph changed after it
was written, and a surviving increment level would be re-resolved against the
manifests of the day. Both are rejected. The stage is matched on rather than
tested as a condition, so a new code path has to state which rule it wants.

Preview resolves the Git-tracked package set, computes manifest edits and resolves
the resulting lockfile before writing the complete artifact.

Preview validates groups and computes all affected manifest edits before applying
them to the prospective workspace. Final application installs only the captured result. All Cargo-visible members remain
rewrite candidates, including non-publishable, untracked, and ignored members,
because they may carry exact pins to a package being incremented. A dependency
requirement is changed only when:

* the entry has a path,
* that path resolves to the named workspace member,
* the resolved versions include the member, and
* the existing requirement does not already name the new version.

The last criterion is the same predicate `check` validates the requirement
convention with, kept in one place so the two cannot drift: `apply` must rewrite
exactly what `check` would reject, and leave exactly what it would accept.
Leaving an already-correct requirement byte for byte keeps an alignment, which
resolves the leading member to the version it already declares, from editing
that member's dependents under an unchanged version.

Paths are normalized lexically first and canonicalized only for link or
case-variant spellings, keeping the ordinary path free of filesystem calls.

### Prepared and prospective resolution

Preparation owns the intended `cargo update --offline --workspace` refresh before
the report is graded. A workspace-wide update avoids ambiguous bare package names
when the lockfile also contains a registry package of the same name. Offline
resolution may reselect transitive edges among versions already locked; it is not
limited to replacing workspace package identities.

Offline Cargo invocations used by preparation, prospective preview resolution and
packaging verification recognize diagnostics that show a cold or incomplete
registry index cache. They report the `cargo fetch --locked` prerequisite while
retaining the original command failure as the source of the semantic error, so the
Cargo stderr and exit status remain available in the diagnostic chain.

The prepared artifact contains only the post-refresh input snapshot. It cannot
carry an alternative file overlay: both semantic grading and prospective cloning
must start from the live state that preparation captured. Fingerprints encode a
tracked link's unfollowed target text, not its dereferenced bytes, and reject
symlinked parent directories. Native links and `core.symlinks=false` placeholders
therefore have one captured identity. The encoded file kind distinguishes that
identity from a regular file containing the same text, so an unstaged type change
invalidates evidence.

Only links selected by a package's released-content rules receive this treatment,
after the bounded resolver validates their complete tracked chain. Resolver
control files (`Cargo.toml`, `Cargo.lock` and Cargo configuration) and untracked
source inputs retain the ordinary-file requirement. Validated intermediate links
and terminal files join the captured path set so later target changes cannot
reuse stale evidence. Validated target directories have their own fingerprint
kind and are recreated in the prospective workspace even when no terminal file
survives, preserving empty directory-link expansions across preparation and
preview.

Preview uses a disposable prospective workspace so version and requirement
rewrites never become original planning inputs. Each iteration derives its
candidate from the prepared input rather than incrementing the preceding
candidate again. Classification uses the same release-history and merge-target
commits throughout. The prospective checkout copies the original
`core.symlinks` setting and preserves native links instead of flattening them
through ordinary file copying, so preparation and preview interpret the same
index entries consistently.
New binary closure effects and their dependent/group consequences expand the
candidate until it is stable. Existing sufficient versions are retained.

The convergence loop is separate from the callback that rewrites manifests,
resolves offline, classifies and captures each pass. It returns only when both
version consequences and captured file contents are unchanged. Library tests
drive successive resolver outputs through this same loop, including changing
files with unchanged version decisions, before any final evidence verification.
The loop returns the stable artifacts; the callback retains that pass's
classification in the caller for both readiness validation and report emission.
No resolver or candidate edit occurs between those consumers. Original source and history
are admitted at command entry. Relocating the completed prospective workspace discards
its observations and requires a new captured-state admission before publishing the plan.

Cycle history retains a Git object digest for each complete version/artifact
state rather than retaining serialized lockfiles and manifests for every pass.
Input fingerprint fields use fixed-width little-endian lengths so changing the
process pointer width does not change their encoding.

The final prospective checkout is retained for external compatibility tools.
Its evidence manifest path is separate from the original input identity used by
application. Compatibility tooling uses both that manifest and its working
directory; a subsequent read-only verification compares the retained checkout
with the captured state. Generated build products do not become released inputs.

The source fingerprint also includes untracked and ignored files beneath `src/`,
because they can affect a workspace build even though they are excluded from
Git-based release classification. Changing them requires fresh compatibility
evidence, not an additional release reason.

The resolved artifact binds the original input snapshot to captured output
files, not to temporary workspace paths. Application recognizes either the
original snapshot or the fully applied snapshot. It rejects other states before
writes and installs captured bytes without invoking Cargo resolution. Lockfile
maintenance is independent of binary relevance: a library-only workspace still
receives a consistent resolved lockfile after version rewrites.

Capture and application canonicalize the selected manifest before Cargo discovers
workspace paths. Prospective directories are normalized after creation as well.
This keeps Windows short-name spellings from being mixed with canonical roots
when paths are rebased, without assuming filesystem case sensitivity.

## Diagnostics

All repository-controlled names pass through one quoting helper modeled after
Git's `core.quotePath` output. Quotes, backslashes, and control characters are
escaped so a path cannot forge another terminal line or GitHub workflow command.
GitHub command properties receive their additional delimiter escaping.

Classification emits lazy notes through a diagnostic sink. Its stderr adapter keeps
the ordinary verbose toggle; recording sinks let unit tests observe emission
conditions and computed values without process-global output capture. Status
explanations consume the completed classification and do not decide its verdict.

Renderer tests compare GitHub annotations with the generated plain diagnostics,
including the manifest destination for unpublished version-group members. They
assert structured fields and scenario values rather than freezing advisory prose.

Subprocess stderr remains intact because Git and Cargo already quote their own
paths, and escaping the entire diagnostic would destroy its multiline structure.

Operational conditions are private `ohno::error` leaves carried through
`ohno::AppError`, preserving command, parse, and filesystem causes.

## Performance boundaries

Process startup and Git/Cargo work dominate end-to-end latency and are not useful
benchmark targets: they measure the host, repository, and caches more than this
tool. Benchmarks instead isolate deterministic in-process work whose cost can
scale with workspace size:

* bounded patch rendering, across low and high edit distances; and
* lockfile parsing and repeated dependency-closure walking, across small and
  large graphs.

Criterion tracks wall-clock behavior without subprocess or filesystem noise.
Callgrind is not used because both measured paths allocate variable-sized output
or parse state, and its fixed allocator model would omit a material part of their
cost. Lightweight benchmark drivers are ordinary public functions in the private
`crp_versioning` and `crp_workspace` components. They reuse production algorithms without
requiring fixture support or a visibility-only feature.
Criterion workload identifiers stay application-scoped across package ownership.
Small unit tests
exercise the adapters' byte and line statistics, root selection and repeated-walk
totals without running a benchmark harness. Both adapters and their underlying
algorithms participate in library-only mutation testing; benchmark smoke runs
separately exercise the measured workloads without collecting measurements.
