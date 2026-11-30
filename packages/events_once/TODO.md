# Follow-up work

## MSRV 1.99: convert directly between `Box` and `NonNull` for raw event storage

Use [`Box::into_non_null`](https://doc.rust-lang.org/1.99.0/std/boxed/struct.Box.html#method.into_non_null)
in the constructors for the [local lake](src/lake/raw_local.rs), [thread-safe lake](src/lake/raw_sync.rs),
[local pool](src/pool/raw_local.rs) and [thread-safe pool](src/pool/raw_sync/pool.rs).
This removes the unsafe `NonNull::new_unchecked` step after `Box::into_raw`.
Pair it with `Box::from_non_null(self.core)` in each destructor. Reconstruction is still
unsafe: keep the original allocation owned by the lake or pool and reconstruct its box
exactly once, after no endpoint can use it.
