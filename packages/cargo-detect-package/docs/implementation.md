# cargo-detect-package implementation

User-visible scope selection and command behavior belong in the package
[design](design.md). This guide follows the workspace rules for
[implementation documentation](../../../docs/implementation.md).

The crate-level documentation and README direct consumers to move off the unmaintained crate.
The library's module declarations and exports remain necessary for the published binary and
the repository's automation consumer to compile; the detection implementation remains intact.

The application is organized around workspace discovery, manifest parsing, package detection, and
child-process execution. A composition layer coordinates those responsibilities. Filesystem access
passes through the package's platform abstraction so discovery logic does not depend directly on
the host filesystem.

Unit tests drive discovery and manifest parsing through in-memory filesystem mocks. Cargo command
construction is inspected without launching a process; real workspace discovery and command
execution belong in Cargo integration tests.

The read-only query accepts an explicit Cargo workspace root and resolves missing targets
through existing ancestors before calling the same package detector used by command execution.
It does not invoke the command runner or the ambient-current-directory workspace discovery.
Both root and target ancestry use native canonical paths, without case-folding assumptions.
In-memory filesystem mocks cover query decisions; integration tests cover actual deleted paths
and manifest reading.

Operational conditions are private to the responsibility that can add their context and flow into
the application's `ohno::AppError` boundary. Lower-level filesystem, manifest, and process causes
remain attached. The package exports neither those conditions nor a package-specific aggregate, in
accordance with the workspace [error-handling guide](../../../docs/error-handling.md).
