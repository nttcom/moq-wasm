use std::ops::Sub;

/// The publisher's clock: the LOC Timestamp, in microseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CaptureTime(i64);

/// The viewer's monotonic clock, in microseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocalTime(i64);

impl CaptureTime {
    pub const fn from_micros(micros: i64) -> Self {
        Self(micros)
    }

    pub const fn micros(self) -> i64 {
        self.0
    }
}

impl LocalTime {
    pub const fn from_micros(micros: i64) -> Self {
        Self(micros)
    }

    pub const fn micros(self) -> i64 {
        self.0
    }

    /// Later by `micros`, or earlier when it is negative. Saturates.
    pub(crate) const fn plus_micros(self, micros: i64) -> Self {
        Self(self.0.saturating_add(micros))
    }
}

/// The difference in microseconds, either direction.
impl Sub<CaptureTime> for CaptureTime {
    type Output = i64;

    fn sub(self, rhs: CaptureTime) -> i64 {
        self.0.saturating_sub(rhs.0)
    }
}

/// The difference in microseconds, either direction.
impl Sub<LocalTime> for LocalTime {
    type Output = i64;

    fn sub(self, rhs: LocalTime) -> i64 {
        self.0.saturating_sub(rhs.0)
    }
}

/// A local time minus a capture time is the clock offset or an arrival delay, in microseconds.
impl Sub<CaptureTime> for LocalTime {
    type Output = i64;

    fn sub(self, rhs: CaptureTime) -> i64 {
        self.0.saturating_sub(rhs.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn differences_are_signed_microseconds() {
        // Arrange
        let early = CaptureTime::from_micros(1_000);
        let late = CaptureTime::from_micros(1_500);
        let local = LocalTime::from_micros(2_000);

        // Act / Assert
        assert_eq!(late - early, 500);
        assert_eq!(early - late, -500);
        assert_eq!(local - late, 500);
        assert_eq!(LocalTime::from_micros(50) - LocalTime::from_micros(50), 0);
    }

    #[test]
    fn time_arithmetic_saturates_instead_of_panicking() {
        // Arrange
        let minimum = CaptureTime::from_micros(i64::MIN);
        let maximum = LocalTime::from_micros(i64::MAX);

        // Act / Assert
        assert_eq!(maximum - maximum, 0);
        assert_eq!(maximum - minimum, i64::MAX);
        assert_eq!(maximum.plus_micros(1), maximum);
    }
}
