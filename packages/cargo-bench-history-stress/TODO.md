# Follow-up work

## MSRV 1.99: consume captured stress-test output

In [`successful_stress`](tests/stress_smoke.rs), move `output.stdout` into
`String::from_utf8_lossy_owned`. The helper owns the buffer and returns an owned string;
stderr only needs to be borrowed for the failure message.

## MSRV 1.100: simplify the optional Git mark prefix

Use `mark.trim_prefix(':')` in [`parse_marks`](src/repo.rs) instead of
`strip_prefix(':').unwrap_or(mark)`. This removes one leading colon and leaves an
unprefixed mark unchanged.
