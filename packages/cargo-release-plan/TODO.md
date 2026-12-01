# Follow-up work

## MSRV 1.99: consume Git and Cargo stdout in the integration fixture

In [`Fixture::git` and `Fixture::cargo`](tests/integration/fixture.rs), move the owned
`output.stdout` into `String::from_utf8_lossy_owned` after checking the exit status.
This keeps the existing handling of invalid UTF-8 without borrowing stdout and then
copying it. Helpers that receive only `&Output` do not have a buffer to move.
