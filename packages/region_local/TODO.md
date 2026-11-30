# Follow-up work

## MSRV 1.100: use the standard cleanup guard during regional initialization

Replace `scopeguard` in [`RegionalState::initialize`](src/region_local.rs) with
[`std::mem::DropGuard`](https://doc.rust-lang.org/1.100.0/std/mem/struct.DropGuard.html).
If the user-supplied initializer panics, the guard must clear the initializing state and
signal waiting threads. Dismiss it only after publishing the ready value and signaling waiters
on success. `initializer_panic_does_not_block_other_threads` covers the panic path.

Remove this package's `scopeguard` dependency. Once [region_cached](../region_cached/TODO.md)
also drops it, remove the unused workspace dependency.
