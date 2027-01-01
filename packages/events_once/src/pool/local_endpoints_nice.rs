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

use crate::{Disconnected, IntoValueError, LocalReceiverCore, LocalSenderCore, PooledLocalRef};

/// Delivers a single value to the receiver connected to the same event.
///
/// This kind of endpoint is used for events stored in a single-threaded event pool or event lake.
pub struct PooledLocalSender<T: 'static> {
    inner: LocalSenderCore<PooledLocalRef<T>, T>,
}

// The endpoint reaches a local event through `UnsafeCell`, which disables `RefUnwindSafe`
// inference. Event operations publish stable state before callbacks that may unwind, so the
// endpoint cannot expose an inconsistent state across an unwind boundary.
impl<T: 'static> UnwindSafe for PooledLocalSender<T> {}
impl<T: 'static> RefUnwindSafe for PooledLocalSender<T> {}

impl<T: 'static> PooledLocalSender<T> {
    pub(crate) fn new(inner: LocalSenderCore<PooledLocalRef<T>, T>) -> Self {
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
impl<T: 'static> fmt::Debug for PooledLocalSender<T> {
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
/// This kind of endpoint is used for events stored in a single-threaded event pool or event lake.
///
/// # Reentrancy
///
/// Cloning a waker during polling may synchronously send through or drop the sender. Waking or
/// dropping a registered waker during completion may synchronously poll this receiver to completion
/// or drop an endpoint. Destruction of a registered waker or discarded payload during cancellation
/// may run arbitrary user code, including using the event's pool or lake. Before each callback, the
/// event publishes the resulting state and completes any endpoint or storage cleanup that must
/// survive unwinding.
pub struct PooledLocalReceiver<T: 'static> {
    inner: LocalReceiverCore<PooledLocalRef<T>, T>,
}

// See PooledLocalSender for justification.
impl<T: 'static> UnwindSafe for PooledLocalReceiver<T> {}
impl<T: 'static> RefUnwindSafe for PooledLocalReceiver<T> {}

impl<T: 'static> PooledLocalReceiver<T> {
    pub(crate) fn new(inner: LocalReceiverCore<PooledLocalRef<T>, T>) -> Self {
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
    /// use events_once::{IntoValueError, LocalEventPool};
    ///
    /// fn main() {
    ///     let pool = LocalEventPool::<String>::new();
    ///     let (sender, receiver) = pool.rent();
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

impl<T: 'static> Future for PooledLocalReceiver<T> {
    type Output = Result<T, Disconnected>;

    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        Pin::new(&mut this.inner).poll(cx)
    }
}

#[cfg_attr(coverage_nightly, coverage(off))] // No API contract to test.
impl<T: 'static> fmt::Debug for PooledLocalReceiver<T> {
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
    use crate::{IntoValueError, LocalEventPool};

    assert_not_impl_any!(PooledLocalSender<u32>: Send, Sync);
    assert_not_impl_any!(PooledLocalReceiver<u32>: Send, Sync);

    assert_impl_all!(
        PooledLocalSender<u32>: UnwindSafe, RefUnwindSafe
    );
    assert_impl_all!(
        PooledLocalReceiver<u32>: UnwindSafe, RefUnwindSafe
    );

    #[test]
    fn into_value_disconnected() {
        let pool = LocalEventPool::<i32>::new();

        let (sender, receiver) = pool.rent();

        drop(sender);

        assert_matches!(receiver.into_value(), Err(IntoValueError::Disconnected));
    }
}
