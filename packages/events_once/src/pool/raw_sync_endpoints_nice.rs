//! This simply wraps the core endpoints with a nicer API surface that eliminates
//! the outer generic type parameter, leaving only the inner T of the payload.
//!
//! Hot-path forwarders are inlined so this API layer does not interrupt the
//! generic core's inlining chain. Ref: `packages/events_once/AGENTS.md`,
//! "`#[inline]` annotations have outsized impact in this package".

use std::any::type_name;
#[cfg(test)]
use std::assert_matches;
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::pin::Pin;
use std::task::Poll;
use std::{fmt, task};

use crate::{Disconnected, IntoValueError, RawPooledRef, ReceiverCore, SenderCore};
/// Delivers a single value to the receiver connected to the same event.
///
/// This kind of endpoint is used for events stored in a raw event pool or event lake.
pub struct RawPooledSender<T: Send + 'static> {
    inner: SenderCore<RawPooledRef<T>, T>,
}

// See PooledSender in sync_endpoints_nice.rs for justification.
impl<T: Send + 'static> UnwindSafe for RawPooledSender<T> {}
impl<T: Send + 'static> RefUnwindSafe for RawPooledSender<T> {}

impl<T: Send + 'static> RawPooledSender<T> {
    pub(crate) fn new(inner: SenderCore<RawPooledRef<T>, T>) -> Self {
        Self { inner }
    }

    /// Sends a value to the receiver connected to the same event.
    ///
    /// This method consumes the sender and always succeeds, regardless of whether
    /// there is a receiver waiting.
    #[inline]
    pub fn send(self, value: T) {
        self.inner.send(value);
    }
}

#[cfg_attr(coverage_nightly, coverage(off))] // No API contract to test.
impl<T: Send + 'static> fmt::Debug for RawPooledSender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct(type_name::<Self>())
            .field("inner", &self.inner)
            .finish()
    }
}

/// Receives a single value from the sender connected to the same event.
///
/// Awaiting the receiver will yield either the payload of type `T` or a [`Disconnected`] error.
///
/// This kind of endpoint is used for events stored in a raw event pool or event lake.
///
/// # Reentrancy
///
/// Cloning a waker during polling may synchronously send through or drop the sender. Waking or
/// dropping a registered waker during completion may synchronously poll this receiver to completion
/// or drop an endpoint. Destruction of a registered waker or discarded payload during cancellation
/// may run arbitrary user code, including using the event's pool or lake. Before each callback, the
/// event publishes the resulting state and completes any endpoint or storage cleanup that must
/// survive unwinding.
pub struct RawPooledReceiver<T: Send + 'static> {
    inner: ReceiverCore<RawPooledRef<T>, T>,
}

// See PooledSender in sync_endpoints_nice.rs for justification.
impl<T: Send + 'static> UnwindSafe for RawPooledReceiver<T> {}
impl<T: Send + 'static> RefUnwindSafe for RawPooledReceiver<T> {}

impl<T: Send + 'static> RawPooledReceiver<T> {
    pub(crate) fn new(inner: ReceiverCore<RawPooledRef<T>, T>) -> Self {
        Self { inner }
    }

    /// Checks whether the receiver has reached a terminal state: either a value has been sent
    /// or the sender has disconnected.
    ///
    /// Valid to call only before `Future::poll` has returned `Ready`, whether that completion
    /// is a successful receive or a disconnection.
    ///
    /// # Panics
    ///
    /// Panics if called after `poll()` has returned `Ready`.
    #[inline]
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.inner.is_ready()
    }

    /// Consumes the receiver and returns the received value if it is already available.
    ///
    /// This method provides an alternative to awaiting the receiver when you want to check for
    /// an immediately available result without blocking. It returns `Ok(value)` once a value
    /// has been sent, `Err(IntoValueError::Disconnected)` once the sender has disconnected
    /// without sending a value, and otherwise `Err(IntoValueError::Pending(self))`, returning
    /// the receiver so the caller can try again later.
    ///
    /// Valid to call only before `Future::poll` has returned `Ready`, whether that completion
    /// is a successful receive or a disconnection.
    ///
    /// # Panics
    ///
    /// Panics if called after `poll()` has returned `Ready`.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use events_once::{IntoValueError, RawEventPool};
    ///
    /// fn main() {
    ///     let pool = Box::pin(RawEventPool::<String>::new());
    ///
    ///     // SAFETY: `pool` was pinned via `Box::pin` before renting and remains pinned and
    ///     // valid for as long as the `Box` is alive; `sender` and `receiver` are both consumed
    ///     // below, before `pool` goes out of scope and drops.
    ///     let (sender, receiver) = unsafe { pool.as_ref().rent() };
    ///
    ///     // into_value() is for synchronous checks: it never blocks or requires polling.
    ///     // Before a value is sent, it returns the receiver so the caller can try again later.
    ///     let Err(IntoValueError::Pending(receiver)) = receiver.into_value() else {
    ///         panic!("expected the receiver to still be waiting for a value");
    ///     };
    ///
    ///     sender.send("Hello, world!".to_string());
    ///
    ///     let message = receiver.into_value().unwrap();
    ///     println!("Received message: {message}");
    /// }
    /// ```
    pub fn into_value(self) -> Result<T, IntoValueError<Self>> {
        match self.inner.into_value() {
            Ok(value) => Ok(value),
            Err(IntoValueError::Pending(inner)) => Err(IntoValueError::Pending(Self { inner })),
            Err(IntoValueError::Disconnected) => Err(IntoValueError::Disconnected),
        }
    }
}

impl<T: Send + 'static> Future for RawPooledReceiver<T> {
    type Output = Result<T, Disconnected>;

    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        Pin::new(&mut this.inner).poll(cx)
    }
}

#[cfg_attr(coverage_nightly, coverage(off))] // No API contract to test.
impl<T: Send + 'static> fmt::Debug for RawPooledReceiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct(type_name::<Self>())
            .field("inner", &self.inner)
            .finish()
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::panic::{RefUnwindSafe, UnwindSafe};

    use static_assertions::{assert_impl_all, assert_not_impl_any};

    use super::*;
    use crate::{IntoValueError, RawEventPool};

    assert_impl_all!(RawPooledSender<u32>: Send);
    assert_not_impl_any!(RawPooledSender<u32>: Sync);

    assert_impl_all!(RawPooledReceiver<u32>: Send);
    assert_not_impl_any!(RawPooledReceiver<u32>: Sync);

    // Trait object payloads must preserve Send (regression test for #142).
    assert_impl_all!(RawPooledSender<Box<dyn Send>>: Send);
    assert_impl_all!(RawPooledReceiver<Box<dyn Send>>: Send);

    assert_impl_all!(
        RawPooledSender<u32>: UnwindSafe, RefUnwindSafe
    );
    assert_impl_all!(
        RawPooledReceiver<u32>: UnwindSafe, RefUnwindSafe
    );

    #[test]
    fn into_value_disconnected() {
        let pool = Box::pin(RawEventPool::<i32>::new());

        // SAFETY: We guarantee the pool outlives the endpoints.
        let (sender, receiver) = unsafe { pool.as_ref().rent() };

        drop(sender);

        assert_matches!(receiver.into_value(), Err(IntoValueError::Disconnected));
    }
}
