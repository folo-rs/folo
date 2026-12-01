# Follow-up work

## MSRV 1.100: simplify optional byte-order mark handling

In [`parse_artifact`](src/resolved.rs), use `text.trim_prefix('\u{feff}')` instead of
`strip_prefix(...).unwrap_or(text)`. This removes one optional UTF-8 byte-order mark
without changing JSON input that has no mark.
