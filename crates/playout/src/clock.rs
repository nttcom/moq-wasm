use crate::time::{CaptureTime, LocalTime};

/// The one playout offset: `LocalTime - CaptureTime`, in microseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Clock {
    offset_micros: i64,
}

impl Clock {
    pub(crate) fn from_origin(capture: CaptureTime, local: LocalTime) -> Self {
        Self {
            offset_micros: local - capture,
        }
    }

    pub(crate) fn offset_micros(self) -> i64 {
        self.offset_micros
    }

    pub(crate) fn due_at(self, capture: CaptureTime) -> LocalTime {
        LocalTime::from_micros(capture.micros().saturating_add(self.offset_micros))
    }

    pub(crate) fn shift_micros(&mut self, delta: i64) {
        self.offset_micros = self.offset_micros.saturating_add(delta);
    }
}
