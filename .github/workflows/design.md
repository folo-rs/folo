# GitHub workflows design

The high-level design of this repository's CI/CD workflows: the patterns they share,
the tenets behind them, and how the pieces relate. Per-job mechanics live in inline
YAML comments and in the `just` recipes the steps call; this document stays high-level.
Ownership of the release-validation pipeline is in [implementation.md](implementation.md).

## Scheduled validation

The [scheduled validation contract](../../docs/scheduled-validation.md) separates
check execution, failure triage and repair. Each handoff is an ordinary GitHub issue
that a human or Local Copilot App agent can understand and act on.

The **Deep validation** workflow runs the full standard and deep suites against merged `main`
approximately every five days at 18:00 UTC to reduce Actions usage and avoid contention with
morning work, or when started manually on `main`. The cron day-of-month step restarts each
month, so the interval can be shorter at month boundaries.
It is not triggered by PRs or forks.
Its failure-reporting job files a readable **Scheduled validation failed on &lt;date&gt;**
issue when planning or checks fail. A triager investigates all reported
failures and creates or updates separate problem issues. The report closes when its
failures have been accounted for; the problem issues stay open until resolved.

Report discovery uses only open issues with the fixed title prefix defined by
[run-report recognition](../../docs/scheduled-validation.md#run-report-recognition).
Labels do not identify reports. The exact workflow attempt distinguishes executions;
the title's date is descriptive. Closed reports and alternative titles are outside
discovery, so replaying publication after triage closes a report can create another.

Problem grouping follows the cause or independently actionable symptom, not job
boundaries or log fingerprints. Infrastructure failures are problems too; checks
blocked by a failed prerequisite are not themselves evidence of source defects.
Existing human-filed issues can serve as the problem issues.

GitHub assignees, labels, comments and linked PRs record ownership and progress.
There is no off-GitHub coordination store or encoded issue protocol. Claims are
ordinary collaboration, with explicit release or handoff rather than time-based
takeover. Personally operated Local App automations perform triage and repair;
GitHub-hosted workflows do not invoke AI. Final approval and merge remain human.

### Shallow and deep validation

**Standard validation** runs the ordinary shallow PR and push checks.
**Merge queue validation** runs a lightweight full-workspace gate for combined candidates.
**Deep validation** runs the full standard and deep suites at the main commit selected by its event,
without affected-package or tooling-input selection. It reuses Standard validation rather than
maintaining a separate copy of its checks.
Deep validation covers ordinary Miri, many-seed Miri, mutation testing and careful checks.
It also runs dependency vulnerability auditing (`audit`),
release-profile Clippy and builds (`build-release`),
example execution (`run-examples`),
dependency default-feature policy checks (`default-features-check`), feature-powerset
compilation (`hack`), unused-dependency checks (`machete`) and ARM64 tests and benchmark
smoke checks (`test-arm`). These lower-yield checks run
on the scheduled cadence or on manual dispatch rather than on every push.
Release-profile Clippy rarely diverges from dev-profile Clippy, release builds add little
beyond it, examples rarely change or break,
and dependency default-feature policy mistakes have limited impact and can be repaired
asynchronously. These checks therefore do not block merging.
Planning, check jobs and failure reporting belong to that same workflow.
The local entry points have fixed meanings: `validate-local` is shallow and
`validate-deep-local` is deep. Repair authors run relevant local deep checks against the
reviewed commit and link their results for human review. Repair PRs use the same
required checks and version validation as other PRs, without a special merge gate.

Local and scheduled deep validation share the same Just recipes. Scheduling chooses
scope and captures diagnostics; it does not implement different checker commands or
pass/fail rules. Necessary check behavior belongs in the shared recipes.

Many-seed Miri jobs use the canonical recipe name, `miri-harder`, in their job names.
Each selected package runs its full seed budget in one shard by default. Additional
shards are reserved for packages approaching the job timeout; scheduled validation
does not need extra horizontal scaling solely to shorten already-small jobs.

Mutation testing favors runner availability over maximum parallelism. Each platform
uses two shards, with a longer job budget to accommodate their work.

Scheduled runs execute the entire standard and deep suites even on unchanged source. Build caches
remain ordinary performance aids, not receipts used to skip validation. Hosted
execution and reporting do not depend on the availability of a Local App.

### Failure diagnostics

Checker findings and execution failures make the Actions job and workflow fail.
Independent matrix jobs and check steps continue so a failed check does not suppress other findings.
Checks require successful setup and any check-specific prerequisites, and cancellation stops
further validation.
Readable reports include useful diagnostics, source and direct job links; full logs
and tool artifacts supplement rather than replace the explanation. Setup failures
are reported even when no checker artifact exists.
Successful runs and intentional operator cancellation alone do not create failure issues.
When reporting runs, platform-confirmed execution-limit cancellations belong in the
report with their actual conclusion and interrupted diagnostics, without attributing
unfinished work to a source defect or inventing checker outcomes.
Generated diagnostics remain separate from source inputs, including while a checker
copies the source tree for isolated execution. Partial logs remain available after
interruption, and genuine checker failures retain their status and artifacts.

Step summaries fit GitHub's upload limit including the authoritative final result
and exit code. Diagnostic truncation is visible and retains references to complete
artifacts; it does not change the check verdict.

Failed-run issues retain a bounded excerpt and direct diagnostic links for every
unsuccessful job, not whole verbose summaries. Omitted diagnostic text is explicit.
Publication is paced and resumable: retries retain the same attempt's report and
already-published sections, even if the original logs later expire. Known throttling
receives bounded backoff; an ambiguous write is not blindly repeated.

An empty mutation shard is explicitly reported as no work, not a passing baseline.
The shared mutation recipe runs cargo-mutants' baseline for nonempty shards.
Missing output is not proof of an empty shard. Reproduction instructions preserve
known invocation scope; interleaved Miri output does not justify inventing a failing
test or seed. An unexplained intermittent failure is not resolved by a green retry.

Repair branches follow the same validation and benchmark conditions as other
same-repository branches. Ordinary repository/event conditions apply; branch names
do not select permissions or opt out of jobs.

## Job granularity and gating

Validation groups short, related checks that share a runner environment into named steps,
reducing concurrent runner demand and avoiding queue and setup costs that outweigh the checks
themselves. Preparation shares a checkout and runner; version readiness and API compatibility share their release-validation
environment. Independent expensive checks retain parallel jobs when that improves feedback
time. Separate steps preserve failure attribution. After successful setup, independent checks
continue after earlier failures and the job fails if any check fails. A failed prerequisite
blocks only the work that depends on it; cancellation stops further checks. Artifact collection
and resource cleanup still run after failure. The local recipes
define the local check suites, while workflow jobs own execution cadence, platform selection,
prerequisites and evidence capture. Clippy stands in for a bare `cargo check` here: Clippy compiles the code as a
prerequisite to linting it, so a standalone `check` job would only re-prove what a green
Clippy already guarantees.

## Public API diff publication

Public API review uses a sticky PR comment generated for every open PR, including drafts,
and refreshed by
`opened`, `synchronize`, `reopened` and `ready_for_review` events. Target-branch updates alone
do not refresh comments, avoiding a burst of comment updates across every open PR when a
shared target advances. A PR author can refresh one comparison by merging the latest target
into the PR branch, which triggers `synchronize`. The unprivileged `pull_request` producer
may compile and inspect PR source but receives no write permission. It publishes a bounded,
structured JSON artifact and never invokes GitHub comment APIs. It compares affected
publishable libraries from the event's merge base to its frozen head and records
package-level failures rather than hiding them. The producer runs on Linux, so the comment
labels its simplified output as Linux-target coverage and does not imply that APIs gated to
other platforms or filtered implementation details are unchanged. The rendered comment
uses a `diff` fence for API output coloring and includes its merge-base commit so readers can
assess how target advances affect freshness.

A separate `workflow_run` workflow is the only comment writer. GitHub runs it from the
trusted default branch, not from the completed run's head. Before writing, its PowerShell
publisher resolves the unique open PR from the completed run's head repository, branch
and SHA, which also covers fork runs whose `workflow_run.pull_requests` array is empty.
It validates the artifact schema and workflow identity, verifies the live PR is still open
at the completed run's head SHA and effective merge base, and requires the producer run's
live attempt to match the triggering attempt before any comment write. A base-tip change alone
does not invalidate a report when the merge base is unchanged. It renders only validated
fields and tool output. A hidden marker at the start of a `github-actions[bot]` comment
identifies publisher ownership;
user-authored marker copies are ignored, while duplicate publisher ownership fails
visibly. Older runs cannot replace a newer report, and failures without a verifiable
comparison cannot replace a newer or unidentifiable report. Ambiguous writes are reconciled
by reading the owned comment back instead of blindly retrying.
The publisher uses non-cancelling `queue: max` concurrency so multiple notifications can
wait without replacing one another. GitHub bounds that queue, orders it by entry into the
concurrency group, and cancels newly arriving work when the queue is full. Serialized
stale runs can still fail their live-head check.

Producer failure or cancellation leaves a useful failure notice for the affected head.
A valid artifact from an unsuccessful run retains its available diff but qualifies it as
non-authoritative. A successful producer that omits its artifact, or any producer that
publishes an invalid artifact, fails the publisher contract. The publisher posts diagnostics
only when doing so cannot overwrite a newer or unidentifiable result. Oversized diffs link
to the complete workflow artifact and retain bounded changed/incomplete package counts
instead of exceeding GitHub's comment-body limit.

## Selective validation

Package-scoped jobs consume Cargo dependency impact, so a one-package PR does not rebuild
the workspace. Non-Cargo checks have independent change domains: workflow lint consumes
workflow and lint-tooling inputs, script analysis consumes scripts and analyzer inputs, and
script tests consume their owning automation domains and shared dependencies. A change that
touches only tooling must still receive the relevant checks even when Cargo selects nothing.

Script tests run the union of selected domains, including integration tests for affected
native helpers. Domain selection includes fixtures, configuration and shared consumers, not
just the file containing a test. Shared validation machinery changes exercise every tooling
check. Ordinary Rust source changes do not by themselves select unrelated tooling checks.

Workflow edits select actionlint and a dedicated script suite for repository-specific
relationships, such as required-check fan-in and reusable-workflow bindings. They do not
select all tests for the helpers called by those workflows. Explicit integration inputs still
select their owning checks, including the benchmark canary and release-packaging smoke.
Tests exercise behavior and relationships rather than repeat configured catalogs or
generic YAML checks already covered by actionlint.

Internal maintenance documentation and agent guidance do not select script tests. CI does
not check their links or execute their example snippets. Public book builds and Rust API
documentation checks retain their own validation scope.

Selection covers the complete pull request, including deleted and renamed inputs.
An unavailable change set is an error, not an empty selection. Pushes to `main` and
scheduled/manual main runs use the full set as a backstop. The workflow itself always starts,
so required-check reporting does not depend on GitHub's workflow-level path filters.

The `prepare` job publishes both Cargo and non-Cargo scope. Its complete outputs are required
before downstream checks can run or be accepted as intentionally skipped.

The deterministic benchmark caller canary is a required integration check when its tools or
execution inputs are affected. Cargo dependency impact selects its executable consumers, including
changes in private implementation packages and their dependencies. Changes to the synthetic
caller or its runtime inputs also select it. General CI planning and helper tests can select
the fixture preflight without requiring Azure collection.
The standalone fixture's locked-resolution and cleanliness preflight needs no credentials and
runs for relevant fork PRs too. Hosted collection only runs for same-repository PRs and main
pushes or scheduled/manual main calls. A selected canary must complete every contract check;
missing scope or unexpected skips cannot pass the required fan-in.

Release validation (`validate-versions`) remains unconditional: release-plan generation compares every
publishable package's released content to that package's version anchor, not just to the PR
base. Publication metadata validation accompanies it because Cargo target discovery can
change release obligations without a manifest edit. API compatibility uses the report's
consumer-contract selection and a working compatibility tool; a failed version-readiness
verdict does not suppress comparisons when the report supplied targets.

## Platform strategy

Hosted image selection follows the
[latest-label policy](../../docs/build-and-tooling.md#hosted-runner-images).
Repository-owned macOS matrices use `macos-latest`. ARM64 validation and cache warmup retain
`ubuntu-24.04-arm` and `windows-11-arm` because GitHub has no corresponding latest
labels; replacing them with `ubuntu-latest` or `windows-latest` would select x86_64.
Reusable workflows delegate runner selection to their owning action; check that
action's runner manifest and generated matrices when updating its caller revision.

### Lightweight workflow jobs

Short workflow coordination and metadata jobs use GitHub-hosted `ubuntu-slim` runners.
These jobs avoid workspace compilation, runtime tests, benchmarks and long network or
artifact retry paths. They fit the image's single CPU and 15-minute execution limit while
using checkout, PowerShell, `git`, `gh`, small pinned tools or small evidence artifacts.
Required-check fan-in, cancellation, planning, discovery, workflow lint and bounded issue
publication can therefore preserve their result semantics without occupying a standard runner.

Jobs keep standard runners when they need more capacity, a complete development environment,
Rust compilation, external service workloads, benchmark execution, large artifact transfers or
long retry headroom. Runner selection does not change their platforms, permissions, checks or
gating relationships.

Test passes are organised as an x86_64/ARM64 pair. The x64 pass carries coverage
instrumentation (which needs a nightly-only toolchain component), while the ARM pass
doubles as the MSRV pass and exists to exercise architecture-gated code that x86_64 runners
never compile. The x64 pass runs in Standard validation; the ARM pass runs in Deep
validation. macOS is Apple Silicon, so it rides the ARM pass. Scheduled Miri
coverage includes architecture-gated paths as declared by its manifest. Platform-agnostic checks
(formatting, workflow validation, script tests) run on a single Linux runner because their result cannot
vary by platform.

The Windows x64 pass also inspects a representative release executable's final import table. The
import table lists external functions that the Windows loader must resolve before the program can
start. Capability-dependent operating system entry points stay behind runtime resolution so the
same binary can start on older Windows versions and select the fallback platform.

Dev-profile Clippy, documentation builds, doctests and minimum-dependency compilation share
the Linux, macOS and Windows matrix on pull requests, main pushes and scheduled/manual main
runs. Documentation generation on each platform checks its platform-specific API surface,
while sharing the compilation environment keeps runner demand low.
MSRV *compilation* stays covered on every PR by `check-frozen`, which compiles all targets on
the MSRV toolchain against the frozen minimum-version lockfile even though the ARM MSRV test
pass runs in Deep validation. Release-profile Clippy also runs only in Deep validation.

Only pull-request events select affected packages and tooling inputs. Main pushes and
scheduled/manual main runs use the full scope and skip delta. Pull-request delta analysis
uses `origin/main`. Main-push failures file tracking issues (see Failure alerting).

## Merge queue validation

The merge queue checks the combined candidate with full-workspace dev-profile Clippy,
formatting and version readiness. Clippy compiles all targets and features on Linux,
Windows and macOS. No affected-package selection precedes these checks. Minimum-dependency,
SemVer, binstall, runtime and other standard checks remain in PR and full main validation,
not in the queue gate.
The benchmark caller canary follows that runtime-test policy: it runs in Standard validation,
not on `merge_group`, and does not require expanding the Azure federated subjects.

This gate trades repeated pre-merge validation for earlier merges. Passing PRs do not
prove that their combined changes pass runtime tests. Full Standard validation on main
pushes provides early detection; scheduled validation repeats both the full standard and
deep suites and reports failures even when no new commits arrive. Neither backstop gates
publication: publish-on-merge can release a combined-change regression before detection.

The dedicated queue workflow handles `merge_group` exclusively and reports the same
`required-checks` name as PR validation. Enabling the queue also requires changing the
repository ruleset from strict branch-up-to-date checks to required merge-queue checks.
Workflow changes alone do not change that live repository policy.

## External type surface

A dedicated check step in the x64 test job fails validation when a library exposes an external
type — one that is neither a standard-library type nor defined by the crate itself (a type from
another crate, first-party or not) — in its public API without that type being listed in the crate's
allow-list. The intent is to catch *accidental* additions to the external surface (a leaked
dependency type, a forgotten `pub`), not to prohibit external types outright; an intentional
exposure is admitted by adding it to the crate's
`[package.metadata.cargo_check_external_types]`. The user-facing principle and the allow-list
mechanics live in `docs/external-types.md`.

The check drives nightly rustdoc's unstable JSON output, which pins an exact schema version,
so it runs on its own pinned nightly (`RUST_NIGHTLY_EXTERNAL_TYPES`) held separate from the
general nightly and bumped only in lockstep with the tool. Like the other package jobs it is
delta-scoped, iterating the affected crates one manifest at a time and leaving the tool's
`--skip-unsupported` flag to pass over crates it cannot document (proc-macro and binary-only).
Because a public API can differ by platform through cfg-gated items, the surface is verified
on both a Unix and a Windows target, so a Windows-only or Unix-only leak cannot slip through.
Two targets suffice because platform-variant public surface here is gated only on
`cfg(windows)`/`cfg(unix)` (Linux stands in for macOS) or hidden behind a platform abstraction
layer with an identical public facade, and nothing public is `target_arch`-gated;
`docs/external-types.md` records the assumption and when the matrix must grow.


## Concurrency

Commit-driven and PR-driven workflows cancel superseded runs, keyed on the ref, so pushing
a new commit abandons the outdated run. That supersession only fires when a *new commit*
arrives on the branch, so closing or merging a PR — which pushes nothing to the PR branch —
would otherwise leave its in-flight Standard validation run to burn to completion. A dedicated
companion workflow closes that gap: it triggers on the PR-close event and joins the target
workflow's concurrency group so cancel-in-progress reclaims the stale run. Standard validation
uses that close companion. PR benchmark history handles `closed` in its own workflow: the
event enters its group and skips collection and publication. PR groups use project/PR identity,
so a same-named fork branch cannot cancel another PR's benchmark work.
Merge queue validation has its own queue-ref-specific group. Standard validation uses
run-specific groups when called by scheduled/manual validation, so neither main pushes nor
other scheduled runs cancel that full-scope backstop. The close companion stays
pull-request-only. The exception
is history collection on `main`, whose workflow-level group is keyed on the event type and
commit **SHA**. Each commit is a distinct measurement, while redundant same-event runs at
the same commit supersede one another. This includes repeated manual dispatches at the same
tip; starting another replaces the earlier manual run. The event type keeps manual and
push-triggered runs for that commit separate.

Push-to-main history collection runs at most one job per platform across workflow runs.
Linux and Windows have separate queues, so one platform does not wait for the other.
Distinct commits wait without occupying runners or cancelling running or pending collection,
up to GitHub's queue capacity. The limit covers only push-triggered collection: surviving
manual runs use run-specific collection groups, and downstream analysis does not hold a
collection slot. Independent collection lanes do not bypass workflow-level deduplication.

A schedule-driven workflow carries a concurrency block only when a duplicate run would be
expensive: the nightly history backfill groups on itself with
cancellation **off**, so a manual dispatch queues behind the scheduled run rather than
duplicating hours of benchmarking. Keeping it out of collection's SHA-keyed group matters for
the same reason — a scheduled run's SHA is the current tip, so a shared group would let the
nightly and that tip's own collection cancel each other.

PR benchmark collection additionally runs at most one job per platform across the repository.
Linux and Windows use separate worker pools, so they do not block each other. Other PRs wait
in the platform's concurrency queue without cancelling running or pending collection, up to
GitHub's queue capacity. PR-keyed workflow supersession and the close event still cancel
outdated work, including collection waiting for a platform slot. This limit applies only to PR
collection; delta analysis and comment maintenance do not wait for a collection slot, and main
history collection and backfill retain their independent concurrency policies.

## Thin steps

Workflow steps stay thin so their logic can be exercised locally. Nonpublished Rust utilities
own structured parsing and policy logic wherever the calling environment can execute Rust.
PowerShell handles boundaries where that is impractical, including toolchain bootstrap and
native App coordination without a prepared Rust environment. Thin `just` recipes expose the
commands; reusable PowerShell orchestration belongs in Pester-tested modules under `scripts/`.
The [automation language guidance](../../docs/build-and-tooling.md#automation-language-and-boundaries)
defines that boundary.

### Same-run artifact visibility

Artifact upload completion does not guarantee immediate visibility to a later job in the same
workflow run. Same-run consumers therefore run an authenticated bounded visibility and freshness
gate, freeze the exact selected IDs and then use isolated staging directories with the pinned
official download action. Pattern consumers require their complete producer set, so eventual
consistency cannot silently become a partial result or an unbounded workflow hang.

The gate retries only temporary metadata absence and recognized transient request failures.
Authentication, authorization and expiration failures retain ordinary immediate failure behavior.
If the first transfer fails or omits an expected artifact, the workflow checks archive redirects
with its own credential and retries into fresh staging. A final single-ID 404 may use the official
same-run service fallback, but a multi-ID selection must complete every archive. Only a complete,
verified staging tree reaches the caller.

Steps implementing a design obligation explain the reason beside the step or cohesive step group
and link to its owning design or implementation heading. This keeps authority, ordering and
failure-handling decisions visible without duplicating their full rationale. Every `run:` step
uses `pwsh`; the `setup-environment` composite is the sole Bash exception because it bootstraps
PowerShell itself.

## Pull-request version readiness

Published content changes require an explicit **change level** — `breaking`, `nonbreaking`, or
`patch` — decided before release. The change level describes the substance of the change;
tooling maps it to a Cargo increment level or an exact target version. This applies to the
workspace as a whole rather than only packages selected by delta analysis: an earlier change can
remain pending even when the current pull request does not touch that package.

Actual release history comes from the publishing branch. A stacked PR also supplies
its unmerged parent's final snapshot as an anticipated squash release. Extra child
content needs its own increment; the parent's intermediate version-edit commits do
not define releases. Existing release-history anchors retain catch-up work from
unversioned changes. The same distinction applies in a merge queue: grouping PRs
does not replace their independently assessed version decisions.

Version increments follow Cargo's compatibility rule rather than plain semantic versioning:
the leftmost non-zero component acts as the major component, so a compatible change to a 0.y
package advances its patch component and a 0.0.z package has no compatible increment at all.

Automated API comparison supplies evidence for those decisions but does not replace semantic
review. It is fail-closed when its input format or execution is unsupported. Comparisons cover
only packages that present a consumer contract, which a package states in its own manifest by
declaring a private API or by saying nothing. Published implementation and test-support packages
declare themselves private; changes in a grouped
implementation package are assessed through the owning public package instead, which loses
nothing because a re-exported item appears in that package's own API.

The checks support a valid empty consumer-contract set without turning that case into a
workspace-wide comparison.

A change level rests on released evidence rather than on the version a manifest already declares.
A package's own released-content diff, the workspace values it inherits, the locked dependencies
an executable releases, and the decisions taken for its dependencies all participate, and any
package-metadata change establishes at least `patch`. A version group whose members disagree is
realigned mechanically and needs no change level of its own. Every tracked member contributes to
the highest version and receives the resolved version, including members with publication
disabled. Released-content protection applies only to publishable members: alignment advances
the whole group when retaining an already-published version would rewrite one of those members.
Only publishable packages can take the first-publication path. The [`increment-versions`
skill](../../skills/increment-versions/SKILL.md) carries out this policy and owns the procedure,
and [`docs/release-versioning.md`](../../docs/release-versioning.md) is the chapter that
governs it.

Two consequences of a package's manifest are checked directly rather than left to that review.
Every requirement on another workspace package names the exact version its target declares, so a
released manifest describes the combination the workspace built rather than a range it never
resolved. Exact `=major.minor.patch` requirements between workspace members declare version-group
edges. Their undirected connected components determine the groups, so not every dependency within
a group must be exact. Incrementing a package therefore also increments its in-workspace
dependents whose manifests the rewrite changes. And an anchored package must release an
incompatible version whenever an allow-list-based public origin does, because an incompatible
origin release can change the identity of any exposed types for consumers. Public origins are
derived conservatively from the whole `allowed_external_types` allow-list that the external-types
check already verifies, so this rests on a declaration the repository maintains rather than on a
second inference of the public API.

A requirement of the wrong form is a manifest defect rather than a missing increment, so it is
corrected by editing the requirement.

## Required checks fan-in

Standard and Merge queue validation post a fan-in job whose GitHub check name is the ruleset string.
Their event triggers are disjoint, so each PR or queue candidate receives one merge gate. GitHub's
required-checks field is a string match on that name: it cannot express "this matrix
job, but only the legs that actually ran", and it cannot see a check that was skipped
rather than posted. A job with both `strategy.matrix` and a job-level `if:` that evaluates
false never expands the matrix, so contexts such as `test-x64 (ubuntu-latest)` stay on
Expected — Waiting for status to be reported forever if they are listed as required.

A ruleset that requires merge-blocking Standard validation therefore lists only this fan-in. The
job is `if: always()`, `needs:` every merge-blocking job in Standard validation (including
`prepare` and `validate-versions`), succeeds when every dependency reports `success` or an
allowed `skipped`, and otherwise fails.
Unconditional gates may not skip. Change-selected tooling jobs must succeed when selected;
only an explicit no-work plan permits them to skip. Missing plans or dependencies fail the
fan-in. Advisory jobs stay off that list. `alert` stays off it
— it files issues on a failed push to `main`, it is not a merge gate.

When a new merge-blocking job is added to Standard validation it is added to this `needs:` list; it
is never added to the GitHub ruleset. Unconditional gates are also named in the fan-in's
must-succeed list. Matrix jobs that can skip via a job-level `if:` can only be made
required through this fan-in.

The queue fan-in requires every dependency to succeed. Its Linux/Windows and version
checks use the same gate without a change plan, because queue scope is unconditional.

Hosted macOS validation is [advisory](implementation.md#macos-advisory-validation) because
runner capacity is unreliable. Its checks keep their real results but never hold up
the required status, even if they remain queued. This does not change release requirements.

`alert` keeps a `needs:` list of its own, which also names the coverage notification but
does not wait for macOS. The two lists answer different questions — what blocks a merge, and what
is worth an issue after a push to `main` — and folding `alert` onto the fan-in would tie issue
filing to the fan-in's skip policy and begin filing issues for cancelled runs.

## Published user guides

Markdown user guides live under `packages/<package>/book/` and are published together as one
GitHub Pages site. The book workflow discovers that convention rather than keeping a second
catalog, builds each book in an independent matrix leg, and merges the resulting artifacts under
`/<package>/`. A generated landing page at the site root reads each book's title and description
from `book.toml`, so adding a book requires no workflow edit.

Pull requests build every discovered book but never deploy, providing a real rendering check
without publishing unmerged content. Pushes to `main` and explicitly dispatched runs assemble the
artifacts, generate the landing page, and deploy through the GitHub Pages artifact flow. mdBook and
its preprocessors are version-pinned in `constants.env` so local and hosted builds use the same
rendering toolchain.

## Coverage reporting

Coverage is a side effect of the ordinary test run, not a separate re-execution. A single
commit therefore produces several coverage uploads — one per platform, plus a conditional
upload from the Azure-backend job. A platform upload is itself conditional on a report
existing: a delta-scoped run can measure only packages that carry no instrumented code, which
yields nothing to report, nothing to upload and nothing to notify about. Codecov is configured
to hold all notifications until a final gate job signals that every expected upload for the
commit has landed, so the reported figure is computed from the complete set rather than
flapping as partial uploads arrive. The gate keys off "every expected upload succeeded or was
legitimately skipped", never off a hardcoded upload count, because the Azure upload is
conditional; when no coverage landed at all, it releases nothing.

Codecov operations trust the upstream action and HTTPS CLI distribution without
additional signature or checksum verification. This avoids intermittent verification-key
import failures across coverage uploads, test-result uploads and notification release.
Required operations still fail on uploader errors. Coverage produces advisory PR
comments without creating GitHub checks or defining a target percentage.
See the [Codecov triage guidance](../../docs/triage.md#codecov-verification-key-import-failures)
for the tracked failure and troubleshooting.

## Azure backend testing

The `cargo-bench-history` Azure storage backend is validated in layers of increasing
fidelity, each an additive sibling of the last: against a local Azurite emulator (the layer
that also feeds coverage), against a real Azure Storage account with shared-key access
disabled (proving real Microsoft Entra ID signature validation the emulator fakes), and
against that same account through the tool's self-minting GitHub OIDC credential (the exact
path the production history collection depends on). The backend's network paths self-skip
when no emulator or account is reachable, so the ordinary multi-platform test jobs stay
green without one; the Azure jobs flip that skip into a hard failure so a misconfigured job
can never silently pass by testing nothing. All Azure authentication uses GitHub OIDC
workload-identity federation — no long-lived secret is stored — and is gated to same-repo
runs by explicit workflow policy.

Real-Azure authentication modes share a job and run sequentially against independently
created test containers. Each pass selects its credential through step-local configuration;
the application's self-minting mode does not use the developer session for storage access.
The shared login remains available for test cleanup.

## Federated identity

Every Azure sign-in in these workflows uses GitHub OIDC workload-identity federation, so no
long-lived storage secret is ever committed or held as a repository secret. A job requests a
short-lived GitHub OIDC token (`permissions: id-token: write`), and Azure exchanges it for
managed-identity credentials only when the token's *subject* matches a federated credential
registered on that identity. The subject encodes the triggering event: a push to a branch
presents `repo:folo-rs/folo:ref:refs/heads/<branch>` (e.g. `…:ref:refs/heads/main`), while a
pull-request run presents `repo:folo-rs/folo:pull_request`. The audience is always
`api://AzureADTokenExchange`. The two non-secret identifiers a job needs — the managed
identity's client id and the tenant id — are non-secret repository variables for the
production benchmark callers. They pass `vars.AZURE_PROD_CLIENT_ID` and `vars.AZURE_TENANT_ID`
directly to the shared workflows. `constants.env` retains the infrastructure and test
configuration; keep the corresponding repository variables aligned when those identities
change. Analysis does not need another identity.

Azure-touching work selects **same-repo** PRs. Under GitHub's default fork permissions,
GitHub removes the capability to request an OIDC token after evaluating workflow YAML;
a fork cannot restore it by editing its permissions or selection predicates, and approving
execution does not elevate that capability. The PR subject names the upstream repository
when issued, so Azure subject matching is not itself a fork-head filter. Workflows running
in the fork repository have a different repository identity and do not match this trust.

One production identity serves history; disposable backend tests retain their own test identity:

| Event | OIDC subject | Identity | Consumer |
| --- | --- | --- | --- |
| push to `main` | `…:ref:refs/heads/main` | prod | History collection and analysis |
| schedule on `main` | `…:ref:refs/heads/main` | prod | History backfill |
| dispatch on `main` | `…:ref:refs/heads/main` | prod | History collection and analysis |
| pull request | `…:pull_request` | prod | PR collection and analysis |
| push to `main` | `…:ref:refs/heads/main` | test | `test-azure` backend tests |
| schedule/manual dispatch on `main` | `…:ref:refs/heads/main` | test | Scheduled `test-azure` backend tests |
| pull request | `…:pull_request` | test | `test-azure` backend tests |

`merge_group` is not a trusted subject. Queue validation does not include `test-azure`,
avoiding an exchange that cannot succeed.

The production identity has account-scoped `Storage Blob Data Contributor`. Analysis and
GitHub publication share a job with Azure federation and the required GitHub posting scope.
PR collection writes to the same configured store as main collection, and analysis reads the
PR head and its baseline there. Existing measurements remain immutable under `--skip-existing`.

Deployment provisions one production identity with branch and PR federation and preserves
existing storage settings and history. Disposable tests remain outside the production account
because their fixtures are created and deleted independently. See
[`infra/azure-bench-history-prod`](../../infra/azure-bench-history-prod/README.md).

## Benchmark history

Folo's history, PR and backfill callers delegate their job graphs to the action repository's
`history.yml`, `pr.yml` and `backfill.yml` reusable workflows. Folo owns their triggers,
identity configuration and measurement settings, including the nightly window parameters.
The callers contain configuration only: shared Rust plans the historical window and effective
compiler flags, and shared orchestration owns checkout, setup and tool installation.

History collection runs on every push to `main`, measuring the pushed tip rather than
repeatedly measuring an unchanged scheduled tip. A push may contain several commits, including
batched queue merges; ordinary backfill supplies additional history within its window.
Collection writes to a dedicated production storage account under a dedicated
production managed identity, kept entirely separate from the throwaway account the test jobs
use, so the long-lived data store never depends on test infrastructure. Collection is
append-only and idempotent, which is what makes a re-run safe and lets a read-through cache
of the bulk history persist between runs.

Collection excludes the slow, special-purpose `benchmarks` package and the deprecated
`infinity_pool` package. `infinity_pool` is retained for legacy use, not ongoing performance
development, so measuring it would consume CI time and regression-triage effort without
supporting active maintenance goals. Main collection and nightly backfill use the same
package exclusion list; PR collection removes those packages from its affected set before
deciding whether there is anything to measure. Deprecation does not require deleting a
package's benchmark suite.

Analysis considers only benchmark identities measured at the queried context commit. Once
an excluded package is absent there, its stored historical series are dropped before
detection, so old regressions do not remain in current reports. Those measurements remain
available when explicitly querying a historical context where they were collected; neither
blessing nor deleting stored history is part of a collection exclusion.

Collection stamps every engine's results with the runner's **own auto-detected hardware
fingerprint**, with no fixed key override. The GitHub-hosted pool is heterogeneous, so a
single shared key would blend genuinely different machines into one jittery series;
fingerprinting instead splits the pool into one clean series per hardware type. Because
collection is a matrix and analysis is a single job that cannot re-derive those keys from its
own hardware, each collect leg writes a run/attempt-bound receipt embedding its exact fresh
measurements. The analysis job uses only the selected executions' current values and measured
benchmark/metric roster. Unrelated collections cannot join even if all their selectors match.
The hardware key describes comparability, not provenance: matching older history remains a
baseline for selected measurements, while current values come only from the receipt snapshot.
The cost of that split is sparseness: consecutive commits land on whatever
hardware the pool handed out, so each per-key series sees only a fraction of `main`'s commits.
The nightly backfill below exists to densify them.

To blunt the residual within-machine jitter, collection runs the whole suite several
times per commit and keeps, per metric, the minimum sample: runner interference is one-sided
(a contended host only ever makes a benchmark slower) and the repeats are spaced apart in
time, so the minimum is the reading least perturbed by transient noise. This trades a
proportionally longer collection job for a more stable series.

Both this workflow and its PR variant benchmark only the x86_64 Linux and Windows runners.
ARM and macOS are only nominally supported — they must pass tests (see the Platform strategy
section) but their performance is not tracked — so benchmarking them would spend runner
minutes producing series no one reads.

Every selected package is benchmarked with all Cargo features enabled. This makes Cargo include
benchmark targets guarded by `required-features` and builds each selected package in its
all-features configuration. The push, PR and nightly-backfill callers specify matching
feature, exclusion, repetition and compiler-flag inputs so one path does not narrow the
measurement configuration of a stored point.

Unsuitable measurements are removed by a maintainer's manual `prune` invocation. A gap after
pruning is acceptable; ordinary backfill may fill it within its scope. The workflows expose
no targeted historical recollection or additional hole-filling path.

The stored history can also change *out of band* — a blessing or unblessing, a `prune`, or an
administrative overwrite performed from a developer machine. Those surface in the rolling issue on
the next push, which re-lists the store (so out-of-band additions are seen) while deletions and
overwrites bump the cache-invalidation marker (so those are seen too). There is deliberately no
"analysis only" dispatch mode: analysis takes *exact measurements collected by selected jobs*
from the collect matrix, so a mode that skipped collection would have no current observations.
A subsequent ordinary collection/analysis run picks up historical storage changes.
The downstream job reads accumulated history, uploads its report and publishes without a
cross-job report handoff. A rolling, advisory issue is found by server-side title search for
`Benchmark history findings for <project>`, with a locally checked exact project identity.
Its `(updated YYYY-MM-DD)` suffix records the UTC date of the last body update; the measured
commit and freshness remain explicit in the body. There are no labels or whole-repository
body scans. History preflight
marks old findings stale; findings replace the report, while fully judged, complete clean
evidence writes all-clear without automatically closing the issue. Incomplete or unjudged
analysis annotates the existing report without clearing findings; a failed pending run
replaces only its own status annotation. Regressions never fail the run.

Partial collection is disclosed in the published body without suppressing findings. Receipts
are reconciled with each platform's latest job attempt: failed retries cannot reuse old
successful receipts, and untouched successful legs remain usable across partial reruns.
Total collection failure is an error, not a fabricated non-notable report.

Because a GitHub issue body is size-capped and a large
analysis can exceed it, the issue carries a **condensed summary** (the top findings) and
links to the **full report bundle**, uploaded for every completed analysis — so the issue
fits while complete results, including quiet or partial reports, remain accessible.

### Benchmark setup hook

Benchmark preparation uses the fixed repository-local
`.github/actions/bench-history-setup/action.yml` convention. Folo's hook wraps its ordinary
setup action with the Valgrind requirement enabled. Compiler stability flags are measurement
inputs, not setup code: every production caller supplies the same `rustflags` value.
The companion combines it with the effective ambient Cargo flags for measurement child
processes, preserving unrelated options. The reusable workflows own tool installation and
their remaining job preparation.

The shared value combines function-entry alignment with selective alignment of blocks
without fall-through predecessors, matching the workspace's
[compiler layout policy](../../docs/benchmarks.md#compiler-layout-policy).
It applies through the Cargo-built Rust dependency graph as well as the benchmark.
The code-size cost is accepted; all-block alignment is not part of the policy.

Requirements for reusable workflows and their composite-action building blocks in the external
`cargo-bench-history-action` repository, including optional setup-hook behavior, belong to the
[reusable-action design](../../packages/cargo-bench-history/docs/reusable-action.md#47-two-consumption-layers--reusable-workflows-over-composite-actions).
They are separate from Folo's repository-local hook.

### Reusable workflow canary

A synthetic caller checks shared history and backfill orchestration on Linux, Windows and
Apple Silicon macOS using the existing test identity and storage container, not production
history. Separate project identities isolate the flows. The fixture produces deterministic
Criterion data without wall-clock measurements.

History coverage checks receipts, report transport and honest outcome/coverage outputs.
Every expected target must contribute synthetic measurements, while multiple machine
partitions per target remain valid. Statistical coverage may be partial or insufficient
even when platform collection is complete; neither condition permits missing targets,
inconsistent report artifacts or regressions.
Backfill coverage freezes the real event head and its first parent as an inclusive range,
then checks that every expected target has stored historical measurements. A separate
test-verification query reads the core tool's structured run listing across all machines and
targets. Each target must have both current endpoint commits stored cleanly in one comparable
partition; older data and aggregate run counts cannot substitute for that range. This query
and its retained failure-time evidence belong to the canary,
not the reusable backfill flow. That flow remains collection-only: it retains collection
evidence and an Actions result card without benchmark analysis reports or publication.
Same-runner installed-tool tests separately cover skip-existing resumption.

A rolling-window call uses zero minimum age and a sub-second horizon to exercise automatic
selection and the single-commit fallback at the real event head. It writes to a separate
test project so explicit-range data cannot satisfy its verification. A no-eligible call
uses a minimum age older than the repository and must finish without executing a backfill
matrix. Exact duration boundaries and calendar arithmetic use frozen-clock Rust tests.

See [canary implementation](implementation.md#reusable-workflow-canary) for the job boundaries.

### Nightly history backfill

A scheduled caller densifies the per-machine-key series the push workflow leaves
sparse. At 02:00 UTC — clear of the cache warmup's midnight slot — it invokes the shared
`backfill.yml` workflow over a window of recent `main` commits, in fixed skip-existing mode on
the same platforms, prioritizing the newest missing commit for whichever machine key its runner
draws that night. It is purely a producer: it performs no analysis, emits no receipts or
benchmark analysis reports, and has no publication sink or alert. It retains collection
completion evidence and presents that collection-only outcome in its Actions result card.
Analysis stays with the push workflow, which surveys a densified series the next time one of its
runners draws that same machine key.

The caller supplies `lookback: 14 days` and `minimum-age: 24 hours`. Shared Rust preparation
computes the window once using full Git history and one clock snapshot, before any benchmark
setup or Azure access. Its newest end is the newest first-parent commit at least 24 hours old,
which keeps the nightly from racing a push-collect that may still
be measuring a recent commit (collection runs for hours). Its oldest end is 14 days
back: history older than that has no comparison value against the current tip, since detection
reads only a short window of recent points, and the same bound caps how far back the
measurement-configuration caveat below can plant an odd-looking point. With no eligible commit,
shared preparation explains the successful no-op and starts no benchmark jobs. The horizon
is relative to preparation time, not to the selected end. Quiet history and an override
older than that horizon produce a single-commit range. Scheduled and manual runs are
restricted to `main` in this repository.

The caller sets `max-commits: '1'` to attempt at most one missing commit per platform each night.
A complete commit with `best-of: 3` usually takes roughly four to five hours, including a cold
backfill worktree build outside the shared dependency cache, so this matches observed nightly
capacity. Preparation and source installation also consume the job budget. It is a work bound,
not a duration guarantee: the shared six-hour hosted-runner ceiling remains an exceptional
watchdog, never a normal completion mechanism.

The full inclusive range remains eligible, traversed newest-first. Already-recorded commits
are skipped before applying the attempt budget. Empty harvests, failed benchmarks and
write-time duplicates consume an attempt; pre-check skips do not. A successful bounded pass
finishes the selected commit's full repetitions, engine storage and cleanup, then reports
stored, existing, empty, failed and deferred work without claiming the whole range completed.
An empty or failed attempt can consume the pass without storing new measurements and remains
eligible on later runs: the limit creates no persistent skip marker or cursor.
Later passes can fill further gaps for the same machine key while they remain in the window.

Build, benchmark, credential, tool and infrastructure failures remain visible as failed jobs.
The caller does not opt into per-commit error continuation, and the shared workflow does not
suppress unsuccessful job conclusions. Matrix fail-fast stays disabled so one platform's failure
does not cancel the other. A watchdog termination is also a failure; if it interrupts per-engine
storage, a partially stored commit may still require `backfill --overwrite` to repair.
The nightly creates no alert issue; its workflow conclusion is the failure signal.

It carries its own concurrency group instead of joining history collection's. A scheduled run's
SHA *is* the current tip, so sharing that SHA-keyed, cancel-in-progress group would put the
nightly and the tip commit's own collection into one group where whichever started later kills
the other — hours of benchmarking discarded in either direction. The backfill's own group merely
stops a manual dispatch from duplicating a scheduled run, queueing it instead. This repository-wide
caller group is distinct from the reusable workflow's run and canonical project/platform queues,
which retain earlier invocations without event/SHA deduplication or cancellation. The dispatch
exists as an escape hatch: it can override the computed newest endpoint to step over a commit
that fails or yields no measurements and would otherwise be re-selected every night. The shared
preparation resolves the selected endpoints to full commit SHAs, and execution checks out the resolved `to` commit with
full history. The core tool owns first-parent validation and traversal. Historical scope comes from
each historical workspace, not a benchmark-inventory check at the invocation head.

Two fidelity caveats ride along, both worth recognising before an unexplained step in a series
is read as a real regression. A backfilled commit is built with the toolchain that commit pins,
but its configuration, setup hook and source-built tools come from the invocation checkout.
Its `RUSTFLAGS` and benchmark scope settings are caller intent that a general-purpose tool cannot
recover from a historical worktree, so a commit older than the newest change to those settings
is measured slightly differently from its pushed neighbours; the
14-day window is what bounds this. Separately, the hosted runner images roll weekly and the
hardware fingerprint does not capture the image version, so a gap filled tonight may be measured
on a newer image than the neighbour it sits between — an exposure the pushed series already
carries, and strictly better than leaving the gap empty.

### PR benchmark history

PR feedback answers whether the frozen PR head changes benchmark performance relative to its
base. Automation is built from the event's merge checkout so updated helpers are available
to older PR heads. Benchmark execution and topology use a separate full checkout of the real
head; no measurement is stamped with the synthetic merge commit. The event's frozen head and
base frame the comparison.

Collection is **impact-scoped**: the shared preparation command compares the measured head
with its merge base, resolves package ownership and expands impacted packages to dependents.
Every workspace package is a candidate. The shared collection exclusions remove packages
that this workflow does not maintain. An empty scope routes directly to an explanatory
comment, without collecting or requiring Azure configuration.

Collection writes the frozen head to the same configured production store as main, using the
same identity and append-only `--skip-existing` policy. Each successful leg uploads only its
run/attempt-bound receipt containing its fresh snapshot. A successful rerun retains existing
stored history but captures freshly measured current values. Analysis uses selected receipt
snapshots for the head and ordinary matching stored history for the baseline, then publishes
in the same job.
It restores the main history cache without saving PR cache entries; receipt staging is
outside the persisted cache path. Git topology excludes unrelated PR commits from trunk
analysis, so sharing storage does not add those measurements to the trunk series. Stored
PR measurements follow ordinary retention and manual maintenance; the workflow does not prune them.

Analysis uses the exact benchmark and metric identities captured by collection, not package
name-prefix guesses. Engine-dependent identities therefore retain every measured series and
exclude unrelated measurements, including unmeasured metrics of otherwise present benchmarks.

Findings land in a single **rolling PR comment**, identified by a hidden marker. It reports
both improvements and regressions, and discloses package scope, missing collection platforms,
and unjudged series independently. Named outcomes distinguish clean evidence from insufficient
baseline or nothing in scope. A total collect failure produces no fabricated report. Findings
remain advisory and never change the process exit code.

A preflight job runs after scope and companion preparation, without waiting for a collection
slot. It seeds or refreshes an owned in-progress placeholder when results are not yet available,
or adds a replaceable staleness banner to older results. The analyzed commit is retained as a
full machine marker and a human-readable commit link. Unknown commit distance is disclosed
rather than presented as fresh.

Analysis and publication use `!cancelled()` so superseded work does not publish. The companion
also checks the live head immediately before writing: stale or
unverified freshness is qualified, and already-current newer results are preserved. Comment
writers share one per-instance/per-PR concurrency group.

Publication uses the companion's `publish-comment-<state>` family. Empty scope and successful
but inconclusive reports use `inconclusive`, with the actual reason rather than a claim of zero
measurements. Only complete clean evidence uses `clean`; partial findings remain `findings`.
`publish-comment-failed` may run after failure or cancellation, but changes only the placeholder
owned by that exact run, attempt and head; it never replaces real results or a newer placeholder.
The close event enters workflow concurrency without starting benchmark or posting jobs.

### Merge queues and advisory benchmarks

The benchmark workflows are not required checks and do not run on `merge_group` or enqueue/
dequeue activity. PR feedback describes the frozen PR head/base; it does not claim to benchmark
the combined queue candidate. Push-to-main collection measures the merged branch tip, including
batched changes, and ordinary backfill fills its configured history window. No queue-specific
Azure trust, result storage or publication flow is needed.

GitHub requires merge-group results for required checks. The repository's ordinary
`required-checks` validation covers that role; benchmark jobs must not be added to required
checks without a queue-compatible implementation. The external action repository separately
requires an installation/release-availability gate on its own merge candidates, as specified
by its [configuration contract](../../packages/cargo-bench-history/docs/reusable-action.md#122-configuring-the-action-repository).
Folo's `required-checks` result does not satisfy that separate gate.

## Failure alerting

The push-triggered history collection, release and validation workflows open one-off issues
on failure. Benchmark-history `alert` identifies the project and workflow run, without labels.
Retries and reruns find the same alert among open and closed issues and leave it unchanged;
another failed run receives another issue. A later successful run neither closes nor rewrites
earlier alerts. These are records requiring investigation, not a rolling workflow-health
indicator. They are separate from the rolling regression issue and its status annotations.
The nightly backfill files no alert (see Nightly history backfill).

Benchmark-history issue alerts require the prepared companion executable. If companion
preparation or artifact transfer fails, the workflow remains visibly failed, but an issue
alert is not guaranteed; there is no independent publisher.

A release failure also opens a per-run issue that stays open for human investigation.
A push-to-`main` Standard validation failure follows the same per-run shape as the
release alert — a fresh `ci-failure` issue per failing run, no dedup and no auto-close —
because failures on merged code warrant individual triage. It fires *only* on push to `main`:
a PR failure is already self-evident as the red check and needs no issue, so the alert is
gated on the `main` ref (which a
`pull_request` run never presents) and on `failure()`, leaving a green or skipped-only run to
file nothing.

## Release automation

Merging reviewed version increments to main publishes their packages to crates.io and
reconciles GitHub tags, binary releases and cargo-binstall archives. The operational flow
lives in [`docs/release-automation.md`](../../docs/release-automation.md).

### Release-equivalent snapshots

Folo uses the application's
[release-source identity model](https://folo-rs.github.io/folo/cargo-release-plan/concepts/publication.html).
Verified equivalent sources do not require workflow-write authority or serialize
merges. They do not promise byte-identical rebuilt binaries.

### Publishing identity probe

A manual `verify-publishing-identity` dispatch on `release.yml` verifies the
registered caller through the reusable release action. The controller is built
without granting installation code OIDC credential-request authority. The probe
exchanges and immediately revokes a temporary crates.io credential without
package upload, tag/release writes or binary publication. The
[implementation guide](implementation.md#release-publication) owns job isolation
and executable transport.

The probe and normal publication paths are mutually exclusive. Every mutating
publication job explicitly excludes probe dispatches, including on `main`.
The crates.io Trusted Publisher registration names `.github/workflows/release.yml`
as the caller.
Success validates that identity path, not every package-specific publisher grant.

### Publication and recovery

Folo's registered `release.yml` selects the exact verified release tag of the shared
release workflow. Initial runs and full reruns resolve that caller-selected tag to a
commit, while failed-job or single-job reruns reuse the commit resolved on the first attempt.
The caller builds the controller from the invocation checkout and supplies
`.cargo/release_plan.toml`; the shared graph owns registry, GitHub, native batches
and operator reporting. No repository-local publisher or reconciliation policy exists.

Release-triggered runs use non-cancelling queued concurrency to retain pending
commits as well as the running publication. Hosted queue capacity and external
cancellation remain operational limits; queuing does not serialize merges.

The shared graph freezes publication intent and keeps native build source separate
from controller source. Failed reconciliation does not suppress independent valid
native batches, but the overall run fails and posts an operator issue.

If concurrent merges leave a missing tag for a superseded version, an operator
creates that exact tag at the original recorded source and retries the original run.
Existing tags are never moved. Recovery does not broaden workflow credentials or
block merges. Expired artifacts require an explicit original-source dispatch rather
than silently selecting current `main`.

### Platform-grouped binary builds

Each selected native target triple has one batch job containing its incomplete binary releases. It shares
environment preparation and compatible Cargo artifacts while preserving separate
package builds and separate release assets. Each binary retains its own version,
tag and immutable source commit; batching never combines package feature selection
or changes which source a release represents.

Recovery refreshes each binary release's archive/checksum completeness before doing
build work. Structural and frozen tag-identity validation admit the batch before
execution begins. After that preflight succeeds, independent execution failures
do not suppress remaining work, and any failed
binary release fails the job. Standard validation runs the selected binary smoke
path without release queries or writes, retaining source, build and archive
verification. See [release binary batches](implementation.md#release-binary-batches)
for the command boundary.

## Cache warmup

The scheduled warmup prepares and caches the complete shared development environment on the
default branch for each supported runner platform. Validation, release, benchmark and other
setup consumers reuse that environment rather than maintaining workflow-specific toolsets.
Manual warmup runs intended for cross-branch reuse also run on the default branch.
Linux warmup covers both ordinary setup and the Valgrind-enabled package set used by benchmarks.

Warmup and consumers use the same preparation and cache identity for equivalent platform,
runner-image and build inputs. Cache lookup must not depend on whether toolchains were restored
or installed during this job, nor on diagnostic settings such as backtrace reporting.
Compiler-affecting settings and platform compatibility boundaries remain part of build-cache
identity. See [shared environment cache identity](implementation.md#shared-environment-cache-identity).

Caches are an optimization, not a prerequisite: eviction, changed pins and runner-image rolls
can require a cold setup. Consumers reconcile the declared environment and may populate missing
environment caches. Saving workspace build artifacts is opt-in for jobs that compile in the
cached checkout; setup-only jobs and builds in isolated checkouts must not claim its shared
immutable build-cache entry with an empty target directory.
Periodic warmup reduces inactivity misses but does not guarantee retention or prebuild every
consumer's workspace compilation.

## Shared infrastructure

All non-trivial jobs use the `setup-environment` composite action to install a single,
consistent toolchain (`just`, PowerShell, the Rust toolchain, and release tooling);
deviating from it to hand-pick a minimal per-job toolchain costs more in maintenance than
the mostly-cached setup time it would save. Toolchain versions are defined once in
`constants.env` and `rust-toolchain.toml`. Shared setup helpers read these pins before Just is
available, and developer recipes use those same helpers, so no version or toolchain set is
duplicated into a workflow file.

The Linux ARM64 PowerShell bootstrap uses an upstream release archive because the
Microsoft APT repository does not provide a native package. Its pinned runtime must
satisfy the Azure deployment bundle's PowerShell prerequisite and the native integration
fixture's requirement. Regression tests in the `bench-history` script domain compare the
pin with those executable requirements, so both bootstrap and bundle changes select them.
The bundle integration tests exercise parameter validation, cleanup and mocked deployment
without Azure access.

Development tools prefer publisher binaries with locked source fallback. The bootstrap
executable is checksum-pinned; subsequent tools follow the publisher-build trust policy in
[development tool installation](../../docs/build-and-tooling.md#development-tool-installation).
Quickinstall is disabled. Source-only and Git-pinned tools keep their source installation,
and platform restrictions and version pairings remain intact. Tool caches reconcile exact
pins independently of workspace build artifacts. Cache identities cover the complete source
revision without a separate installation-input list. Book-only tools have independent
storage so jobs that do not install them cannot reserve an incomplete snapshot.

The one deliberate deviation from "one identical environment everywhere" is Valgrind. It is
installed only where a job actually executes Callgrind measurements — the benchmark
collection jobs, the test jobs that smoke-run every bench target, and the cache warmup that
primes their caches — because Valgrind pulls in glibc debug symbols that are pinned to the
exact glibc build on the runner image. Installing it in every job would put every Ubuntu job
in the repository at the mercy of routine Ubuntu security updates, so the opt-in confines
that exposure to the jobs that cannot work without it. For the same reason the APT package
cache is scoped to the runner image version, so it rolls forward with the image instead of
serving debug symbols that no longer match — and because that scoping makes every image roll
resolve packages afresh, the APT index is refreshed on every Linux job rather than trusted as
the image left it.

## Copilot agent environments

The coding agent uses `copilot-setup-steps.yml` to provision the shared development tooling.
Code review uses the independent `copilot-code-review.yml` configuration, which
[takes precedence for reviews](https://docs.github.com/en/copilot/how-tos/use-copilot-agents/request-a-code-review/use-code-review#customizing-copilot-code-reviews-environment).
The full review and its context gathering run on a fresh standard GitHub-hosted Ubuntu
runner. The setup job checks out the repository without installing repository-specific tools
or dependencies. This keeps review startup fast and independent of development-toolchain
provisioning without changing the coding environment.

Standalone setup-validation runs use the workflow name and PR number as their concurrency
identity, so same-named branches in different forks cannot cancel each other's checks.
Push and manual runs use the ref instead. This grouping does not schedule Copilot sessions.

## Transient-fault handling

CI touches unreliable infrastructure — package mirrors, the GitHub API, runner disks — where a
single blip (an HTTP 5xx, a rate-limit refusal, a dropped connection, a runner disk I/O error)
is not a real failure and must not fail a whole job. Such faults are retried automatically, and
at the lowest feasible level: one flaky download or one API read is re-attempted in place rather
than restarting the job around it. Shell bootstrap and download callers share
`scripts/utility/Retry.psm1`: `Invoke-WithRetry` re-runs an action a few times with exponential backoff
capped at a ceiling, and `Test-TransientFailure` classifies an error message so callers can retry
only genuinely transient faults.

Retry wraps the operations most exposed to that risk: the in-repo Rust toolchain install (the
`rustup toolchain install` a runner disk blip once failed with no retry, dropping a whole job on
one bad sector), the cargo-binstall bootstrap (one retry of the download and checksum
verification), the actionlint/shellcheck/azcopy/Bicep tool downloads (which re-fetch *and*
re-verify the checksum, so a truncated payload re-downloads rather than being trusted).
The public-API publisher retries only its GitHub reads and isolated binary downloads; its
comment creates and updates retain marker-based reconciliation instead of replay. Same-run
artifact metadata and archive redirects also retry recognized transport and server failures.
The Rust benchmark companion and release publication client own equivalent typed HTTP policies.

Non-idempotent creates never retry blindly: the companion reconciles a failed response
against the intended marker and body. Reads and complete-body updates are idempotent and
retry transient failures within a bounded policy. The adapter honors acceptable
retry delays and surfaces permanent failures; redirects and transport-level automatic retries
cannot bypass the operation-specific policy.

The idempotent installs and downloads are
different: their motivating faults — a runner disk I/O error, a truncated fetch — are not reliably
classifiable from the error text, and the operations are cheap to repeat, so they retry *every*
failure within a small, bounded budget, and a genuinely deterministic failure (a bad version pin, a
checksum that never matches) costs only the capped backoff window before it surfaces.
Unavailable freshness evidence is qualified explicitly; it does not silently produce a
current-looking benchmark report.

First-party marketplace actions (checkout, cache and the like) are trusted to handle network
operations internally, so they are not wrapped in a third-party retry action. Same-run artifact
consumers use the repository visibility gate described above because metadata visibility can lag
upload completion before the official download action starts.

## Job timeouts

Every job that runs `setup-environment` must budget for a *cold* cache. When the shared
dependency and toolchain caches miss — the warmup workflow lapses, a runner image rolls, or a
version pin changes — that step recompiles everything from scratch and can take up to ~90
minutes (which is why the warmup job, whose only work *is* that setup, is itself capped
generously). A job-level `timeout-minutes` bounds the whole job, setup included, so any
explicit cap is sized as the job's own work budget *plus* that ~90-minute cold-setup
allowance; sizing a cap to the warm-cache setup time alone would make a cache miss spuriously
fail the job. Jobs whose work is comfortably bounded carry no explicit cap and rely on
GitHub's default ceiling, which already clears a cold setup with room to spare. Explicit caps
exist only to stop a genuinely stuck run, never to bound the expected duration. The nightly
history backfill uses an attempt limit for normal completion and retains the shared six-hour
ceiling as an exceptional watchdog. Exceeding that ceiling remains a failed job.
