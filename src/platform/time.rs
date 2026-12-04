//! The clock. Native: `std::time`. WebAssembly: `std::time::SystemTime::now`
//! and `Instant::now` panic there, so the wall clock comes from JavaScript
//! (through the `time` crate's `wasm-bindgen` support) and [`Instant`] is
//! built on it.

use std::time::SystemTime;

#[cfg(feature = "native")]
pub use std::time::Instant;

/// `SystemTime::now()`.
#[cfg(feature = "native")]
pub fn now() -> SystemTime {
    SystemTime::now()
}

/// `SystemTime::now()`.
#[cfg(not(feature = "native"))]
pub fn now() -> SystemTime {
    SystemTime::from(time::OffsetDateTime::now_utc())
}

#[cfg(not(feature = "native"))]
pub use memory::Instant;

#[cfg(not(feature = "native"))]
mod memory {
    use std::time::{Duration, SystemTime};

    /// A point in time for measuring durations (wall clock based).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct Instant(Duration);

    impl Instant {
        pub fn now() -> Self {
            Self(
                super::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default(),
            )
        }

        pub fn elapsed(&self) -> Duration {
            Self::now().0.saturating_sub(self.0)
        }

        pub fn duration_since(&self, earlier: Instant) -> Duration {
            self.0.saturating_sub(earlier.0)
        }

        pub fn saturating_duration_since(&self, earlier: Instant) -> Duration {
            self.duration_since(earlier)
        }

        pub fn checked_add(&self, d: Duration) -> Option<Instant> {
            self.0.checked_add(d).map(Instant)
        }

        pub fn checked_duration_since(&self, earlier: Instant) -> Option<Duration> {
            self.0.checked_sub(earlier.0)
        }
    }

    impl std::ops::Add<Duration> for Instant {
        type Output = Instant;
        fn add(self, d: Duration) -> Instant {
            Instant(self.0 + d)
        }
    }

    impl std::ops::Sub<Duration> for Instant {
        type Output = Instant;
        fn sub(self, d: Duration) -> Instant {
            Instant(self.0.saturating_sub(d))
        }
    }

    impl std::ops::Sub<Instant> for Instant {
        type Output = Duration;
        fn sub(self, other: Instant) -> Duration {
            self.duration_since(other)
        }
    }

    impl std::ops::AddAssign<Duration> for Instant {
        fn add_assign(&mut self, d: Duration) {
            self.0 += d;
        }
    }
}
