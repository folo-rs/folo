# Follow-up work

## MSRV 1.100: use the standard drop guard in deque cleanup tests

Replace the test-only `DropGuard(Arc<AtomicBool>)` and its `Drop` implementation in
[`future_deque_core.rs`](src/future_deque_core.rs) with `std::mem::DropGuard::new`.
Keep constructing each guard **before** moving it into the async block: both
`drop_cleans_up_pending_futures` and `drop_with_mix_of_ready_and_pending` must observe
destruction even when the deque never polls the captured future.
