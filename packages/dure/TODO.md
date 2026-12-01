# Follow-up work

## MSRV 1.99: consume stderr in the verbose-list integration test

In [`list_explains_itself_only_when_verbose`](tests/cli.rs), return
`String::from_utf8_lossy_owned(output.stderr)` from the test helper. The helper owns the
bytes and only needs the decoded text after checking the exit status.

## MSRV 1.100: simplify optional Windows path prefix removal

In [`display_path`](src/path_display.rs), use `str::trim_prefix` for the ordinary
extended-length prefix instead of `strip_prefix(...).unwrap_or(&text)`. Keep the separate
UNC branch: it must restore the network-share prefix, not merely remove one.
