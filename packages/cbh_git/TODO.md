# Follow-up work

## MSRV 1.99: consume captured subprocess stdout

Use `String::from_utf8_lossy_owned(output.stdout)` in [`capture_output`](src/process.rs).
Both `capture` and `capture_in_worktree` use this helper. It owns the bytes and returns an
owned string, so lossy decoding can use the existing buffer rather than requiring a copy
of valid UTF-8.
