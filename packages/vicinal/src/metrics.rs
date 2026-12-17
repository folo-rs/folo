//! Metrics for the vicinal worker pool.
//!
//! This module provides events for observing task scheduling and execution latencies.
//! The metrics use per-thread event instances to minimize contention. Worker task metrics use
//! push publishing so task execution performs no atomic metric operations. A worker publishes its
//! accumulated task metrics when its queue becomes empty, after a bounded batch of completed tasks
//! during continuous work, and when it exits.

use std::cell::RefCell;
#[cfg(test)]
use std::thread::LocalKey;

use fast_time::Clock;
use nm::{Event, Magnitude, MetricsPusher, Push};

/// Histogram buckets for scheduling delay in milliseconds.
///
/// The scheduling delay is the time between when a task is spawned and when it starts executing.
/// We expect most tasks to be picked up within a few milliseconds when the worker is not busy.
const SCHEDULING_DELAY_MS_BUCKETS: &[Magnitude] = &[0, 20, 50, 100, 200, 500, 1000];

/// Histogram buckets for task execution time in milliseconds.
///
/// The execution time is how long the task function takes to run.
/// We expect a wide distribution since tasks can be anything from simple to complex.
const EXECUTION_TIME_MS_BUCKETS: &[Magnitude] = &[0, 20, 50, 100, 200, 500, 1000, 2000, 5000];

thread_local! {
    /// Shared clock instance for telemetry.
    pub(crate) static CLOCK: RefCell<Clock> = RefCell::new(Clock::new());

    /// Publishes task observations accumulated by the current worker thread.
    ///
    /// Task execution only updates thread-local observation storage. The worker loop pushes the
    /// accumulated values when the worker becomes idle, after a bounded batch of completed tasks,
    /// or when it exits.
    static WORKER_METRICS_PUSHER: MetricsPusher = MetricsPusher::new();

    /// Event for observing the delay between task spawn and task execution start.
    ///
    /// The magnitude is the delay in milliseconds.
    pub(crate) static SCHEDULING_DELAY_MS: Event<Push> = Event::builder()
        .name("vicinal_scheduling_delay_ms")
        .histogram(SCHEDULING_DELAY_MS_BUCKETS)
        .pusher_local(&WORKER_METRICS_PUSHER)
        .build();

    /// Event for observing the execution time of tasks.
    ///
    /// The magnitude is the execution time in milliseconds.
    pub(crate) static EXECUTION_TIME_MS: Event<Push> = Event::builder()
        .name("vicinal_execution_time_ms")
        .histogram(EXECUTION_TIME_MS_BUCKETS)
        .pusher_local(&WORKER_METRICS_PUSHER)
        .build();
}

/// Publishes task metrics accumulated by the current worker thread.
///
/// Access can fail while thread-local storage is being destroyed. A worker exiting during that
/// phase cannot publish any remaining observations, but publication must not introduce a panic.
pub(crate) fn push_worker_metrics() {
    _ = WORKER_METRICS_PUSHER.try_with(MetricsPusher::push);
}

/// Gives unit tests access to the worker's pusher without widening production visibility.
#[cfg(test)]
pub(crate) fn test_worker_metrics_pusher() -> &'static LocalKey<MetricsPusher> {
    &WORKER_METRICS_PUSHER
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use nm::{Event, Push, Report};

    use super::*;

    thread_local! {
        /// Supplies one uniquely named observation that this test publishes.
        static TEST_PUSH_EVENT: Event<Push> = Event::builder()
            .name("vicinal_push_worker_metrics_test")
            .pusher_local(&WORKER_METRICS_PUSHER)
            .build();
    }

    #[test]
    fn push_worker_metrics_publishes_pending_observations() {
        const SAMPLE: i64 = 1;

        TEST_PUSH_EVENT.with(|event| event.observe(SAMPLE));

        push_worker_metrics();

        // Push publication promises that the observed event is visible in the next report.
        let count = Report::collect()
            .events()
            .find(|metrics| metrics.name().as_ref() == "vicinal_push_worker_metrics_test")
            .expect("the worker metrics push publishes the observed event")
            .count();
        assert_eq!(count, 1);
    }
}
