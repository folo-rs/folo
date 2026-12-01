# Follow-up work

## MSRV 1.99: consume owned command output when decoding text

Use `String::from_utf8_lossy_owned` in [`run_capture_input`, `run_capture_os` and
`run_capture_ok`](src/command.rs). All receive an owned byte vector and return owned text.
Keep the byte-returning APIs and strict Git path decoding unchanged: replacing an invalid
byte in a path would name a different file.

## MSRV 1.100: trim optional prefixes and suffixes without a fallback

Use `str::trim_prefix` or `str::trim_suffix` where these helpers strip one match and
otherwise return the original string:

- [`GitRepo::discover` and `strip_terminator`](src/git.rs): remove one trailing slash
  from the project prefix or one newline from a Git record, not general whitespace.
- [`relativize_directory` and `canonical_source_url`](src/manifest.rs): remove the optional
  ancestor prefix or trailing URL slash respectively.
- [`pattern_may_match_at_or_below`](src/packaging.rs): remove the optional leading `!`.
