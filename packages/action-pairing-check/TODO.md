# Follow-up work

## MSRV 1.99: consume the GitHub CLI error buffer

In [`published_manifest`](src/run.rs), pass the owned `output.stderr` to
`String::from_utf8_lossy_owned` when building `ManifestUnavailable`. This keeps replacement
of invalid bytes in diagnostics without borrowing the buffer and then copying the text.
Keep successful manifest output on the strict `String::from_utf8` path.
