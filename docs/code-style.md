# Code style

Use the nightly toolchain to run `cargo fmt` because we rely on some of its formatting features.

## Line length and Clippy

We limit line length to 100, including API documentation and comments.

There are many Clippy rules defined in the workspace-level `Cargo.toml`.

Follow Clippy rules even in example code that is part of API documentation.
Note that Clippy does not actually check this code, so you have to remember to
apply any Clippy fixes autonomously - if you fix something in real code, see if
there are some (unreported) places in API documentation that also need the same fix.

## Language

Use proper English grammar, spelling and punctuation.

Titles are normal sentences, do not capitalize every word in a title.

Sentences (including in one line comments) end with punctuation:

* This is wrong: `// Create a pool for storing u64 values`
* This is correct: `// Create a pool for storing u64 values.`

Do not forget proper language in tests and examples (both standalone and inline examples).

Be professional. Do not use contractions. Use "do not" instead of "don't", for example.

Do not use parenthesized-plural shorthand like `"run(s)"`, `"0 file(s)"` or
`"item(s)"` in user-facing or computed text (messages, logs, reports). When a count
is available, compute the grammatically correct singular or plural form from it —
we have a fancy computer, so use it. A small helper that returns `"1 run"` versus
`"2 runs"` is preferred over the evasive `(s)` form.

## Whitespace

There should be one empty line between functions.

## Discarding values

Use `_ = expr;` to discard values, not `let _ = expr;`. The `let` keyword is
unnecessary and triggers `clippy::let_underscore_must_use`.

## Cloning into closures

When cloning a variable to move it into a closure, create a separate scope for the
clone and shadow the variable instead of polluting the parent scope with renamed variables.

This applies to all closure types: async blocks, thread spawns, and regular closures.

Bad:

```rust
let handle = mutex.clone();
spawn(async move { handle.something(); });
```

Good:

```rust
spawn({
    let mutex = mutex.clone();
    async move {
        mutex.something();
    }
});
```

The same pattern applies to thread spawning:

```rust
thread::spawn({
    let set = Arc::clone(&set);
    move || {
        set.do_work();
    }
});
```

## Variable shadowing for type conversions

When converting a variable to a different form (e.g. removing a `Pin` wrapper,
dereferencing a pointer to a reference, or re-pinning a reference), prefer
shadowing the original variable name instead of inventing a new abbreviated name.
This keeps the code readable and avoids cryptic short names like `aw`, `aw_ref`,
or `raw`.

Good:

```rust
let awaiter = unsafe { awaiter.get_unchecked_mut() };
let awaiter = ptr::from_mut(awaiter);
let awaiter = unsafe { &*awaiter };
```

Bad:

```rust
let aw = unsafe { awaiter.get_unchecked_mut() };
let raw = ptr::from_mut(aw);
let aw_ref = unsafe { &*raw };
```

Only use a different name when both forms are needed simultaneously in the same
scope.

## Comments must add value not re-state the code

Comments that merely restate what is obvious from the code must not exist.

Comments must add value by explaining why something is done, what it accomplishes, or how it works.

Bad comment:

```rust
/// Unique identifier for this pool instance.
pool_id: u64,
```

Good comment:

```rust
/// We need to uniquely identify each pool to ensure that memory is not returned to the
/// wrong pool. If the pool ID does not match when returning memory, we panic.
pool_id: u64,
```

## Code files do not have chapters

Do not use section separator comments (e.g. `// --- Section ---` or `// ======= Title =======`)
to create visual "chapters" in code. Code organization should be clear from naming and structure.

## Named constants

Avoid magic values in the code and use named constants instead. It does not matter
how many times the magic value is present, even one instance is enough to warrant
a named constant.

This includes zero. `0` is just as much a magic value as `1` or `42` when it
represents a domain concept (e.g. an initial state, a sentinel index, an empty
bitfield, the absence of flags). Define a named constant (`IDLE`, `EMPTY`, `NONE`,
`ROOT`, etc.) and use it instead. Numeric `0` only stays unadorned when it is
literally arithmetic (e.g. `for i in 0..n`, `x.saturating_sub(0)`,
`Vec::with_capacity(0)`).

If constants are only used in one function, put them at the top of that function.

The exception is example code — if a magic value is only used once in an example,
it is fine to leave it inline, as examples must prioritize being concise and readable.

## Keep names simple and unadorned

Avoid unnecessary and repetitive prefixes and suffixes.

For example:

* Builder methods are just a noun. It is `FooBuilder::bar(value)` not
  `FooBuilder::with_bar(value)`.

See [`docs/naming.md`](naming.md) for specific naming conventions.

## Type names

Do not hardcode type names in string literals (e.g. in `impl fmt::Debug`).
Instead use `type_name::<Self>()` or similar to refer to type names.

## Use imports and do not reference types via absolute paths

Types, functions and other items we reference in our code should be imported via `use` statements.

Unless there is a specific need to disambiguate between similarly named types,
do not use absolute paths for referencing items.

This is good:

```rust
use std::time::Instant;

fn foo(i: Instant) {}
```

This is bad:

```rust
fn foo(i: std::time::Instant) { }
```

Referencing types in `std` via absolute paths for no reason is especially sinful.

It is fine to rely on the Rust prelude — no need to explicitly import types from
the Rust prelude.

`use` statements go at the top of the file or module, not inside functions.

Do not `use super::` except in unit tests. Instead, use the full path through `use crate::`.

Exceptions:

* Refer to `std::alloc::System` by full path because the short form of this causes
  AI hallucinations.

## Import items by their public path

If an item is available via a private (e.g. `pub(crate)`) path and a public path,
use the public path.

Wrong:

```rust
use crate::session::AllocationTrackingSession;
```

Correct:

```rust
use crate::AllocationTrackingSession;
```

## Re-export defaults to wildcard

We prefer to re-export public types from private modules using a wildcard import.
There is no need to name the types separately unless we are intentionally filtering.

Good:

```rust
pub use events::*;
```

Bad:

```rust
pub use events::{Event, LocalEvent, EventPool, LocalEventPool};
```

## Lint configuration

Configure rustc, Clippy, rustdoc and Cargo lint enablement and levels in `Cargo.toml`.
Use `[workspace.lints.*]` for workspace-wide policy and a package's `[lints]` table
for package-specific policy.

Do not enable named lints or select their levels through Just recipes, scripts, CI
arguments, environment variables or source attributes. The `-D warnings` command-line
gate enforces warnings as errors; it does not select which named lints run.

If a toolchain cannot read a required manifest lint, defer that lint in `TODO.md`
with the blocking toolchain version. Do not conceal the lint behind another
workflow.

## Lint suppressions

It is fine to suppress Clippy and compiler lints in the code if it is justified.
All suppressions must have a `reason` field to justify them.

Prefer `expect` over `allow` suppressions, except when applying a broadly-scoped
suppression that applies to a whole file or module using inner attributes, in
which case "allow" is preferred.

## Do not use `\n` in println!() statements

To emit an empty line to the terminal, use `println!();` instead of embedding `\n`
in another printed line.

## YAML formatting

Prefer not using quotes around strings, unless the string starts with special
characters.

Example of desired formatting:

```yaml
regular_field: just some text
special_field: ':::starts with special characters, needs quoting'
```
