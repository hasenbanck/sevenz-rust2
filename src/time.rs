/// An error that can be thrown when converting to [`NtTime`]
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
pub enum NtTimeError {
    Negative,
    Overflow,
}

/// A type that represents a Windows file time and is used in the 7z archive format.
///
/// Can easily be converted to and from [`std::time::SystemTime`].
///
/// The feature flag `nt-time` implements conversions for [`nt_time::FileTime`].
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct NtTime(pub(crate) u64);

impl Default for NtTime {
    fn default() -> Self {
        Self::NT_TIME_EPOCH
    }
}

impl NtTime {
    const FILE_TIMES_PER_SEC: u64 = 10_000_000;

    /// The [`NtTime`] of the  unix epoch (1970-01-01).
    pub const UNIX_EPOCH: NtTime = NtTime::new(134774 * 86400 * Self::FILE_TIMES_PER_SEC);

    /// The epoch of the [`NtTime`] (0001-01-01).
    pub const NT_TIME_EPOCH: NtTime = NtTime::new(0);

    /// Creates a new [`NtTime`] with the given file time.
    #[must_use]
    #[inline]
    pub const fn new(ft: u64) -> Self {
        Self(ft)
    }

    /// Returns the current system time as an [`NtTime`].
    #[must_use]
    #[inline]
    pub fn now() -> Self {
        use std::time::SystemTime;

        SystemTime::now()
            .try_into()
            .expect("the current date and time is not a valid NtTime")
    }

    fn sub(self, rhs: Self) -> std::time::Duration {
        let duration = self.0 - rhs.0;
        std::time::Duration::new(
            duration / Self::FILE_TIMES_PER_SEC,
            u32::try_from((duration % Self::FILE_TIMES_PER_SEC) * 100)
                .expect("the number of nanoseconds is not a valid `u32`"),
        )
    }
}

impl From<u64> for NtTime {
    /// Converts the file time to a [`NtTime`].
    #[inline]
    fn from(file_time: u64) -> Self {
        Self::new(file_time)
    }
}

impl From<NtTime> for u64 {
    /// Converts the [`NtTime`] into a file time.
    #[inline]
    fn from(nt_time: NtTime) -> Self {
        nt_time.0
    }
}

impl TryFrom<i64> for NtTime {
    type Error = NtTimeError;

    /// Converts the file time to a [`NtTime`].
    #[inline]
    fn try_from(file_time: i64) -> Result<Self, Self::Error> {
        file_time
            .try_into()
            .map_err(|_| NtTimeError::Negative)
            .map(Self::new)
    }
}

impl From<NtTime> for std::time::SystemTime {
    /// Converts a [`NtTime`] to a [`SystemTime`](std::time::SystemTime).
    ///
    /// # Panics
    ///
    /// Panics when the platform's `SystemTime` cannot hold the time. On Windows this applies to
    /// a file time of 2^63 or more. On WASI with Rust 1.93 it applies to a time before 1970.
    #[inline]
    fn from(file_time: NtTime) -> Self {
        file_time
            .checked_system_time()
            .expect("the file time exceeds the range of `SystemTime`")
    }
}

impl NtTime {
    /// Converts the file time to a [`SystemTime`](std::time::SystemTime). Returns `None` when
    /// the platform's `SystemTime` cannot hold the time.
    pub(crate) fn checked_system_time(self) -> Option<std::time::SystemTime> {
        let unix_epoch = std::time::SystemTime::UNIX_EPOCH;
        if self >= NtTime::UNIX_EPOCH {
            unix_epoch.checked_add(self.sub(NtTime::UNIX_EPOCH))
        } else {
            unix_epoch.checked_sub(NtTime::UNIX_EPOCH.sub(self))
        }
    }
}

impl TryFrom<std::time::SystemTime> for NtTime {
    type Error = NtTimeError;

    /// Converts a [`SystemTime`](std::time::SystemTime) to a `FileTime`.
    #[inline]
    fn try_from(st: std::time::SystemTime) -> Result<Self, Self::Error> {
        use std::time::SystemTime;

        // A target's `SystemTime` may start at the Unix epoch. The offset between the epochs is
        // applied to the duration, which holds the full range on every target.
        let offset = NtTime::UNIX_EPOCH.sub(NtTime::NT_TIME_EPOCH);
        let elapsed = match st.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(after) => offset.checked_add(after).ok_or(NtTimeError::Overflow)?,
            Err(e) => offset
                .checked_sub(e.duration())
                .ok_or(NtTimeError::Negative)?,
        };

        let file_time =
            u64::try_from(elapsed.as_nanos() / 100).map_err(|_| NtTimeError::Overflow)?;

        Ok(Self::new(file_time))
    }
}

#[cfg(feature = "nt-time")]
impl From<NtTime> for nt_time::FileTime {
    fn from(value: NtTime) -> Self {
        Self::new(value.0)
    }
}

#[cfg(feature = "nt-time")]
impl From<nt_time::FileTime> for NtTime {
    fn from(value: nt_time::FileTime) -> Self {
        Self::new(value.to_raw())
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;

    #[test]
    fn system_time_from_the_unix_epoch_on_converts_on_every_target() {
        assert_eq!(
            NtTime::try_from(SystemTime::UNIX_EPOCH),
            Ok(NtTime::UNIX_EPOCH)
        );
        let time = SystemTime::UNIX_EPOCH + Duration::new(1, 500);
        assert_eq!(
            NtTime::try_from(time),
            Ok(NtTime::new(NtTime::UNIX_EPOCH.0 + 10_000_005))
        );
    }

    #[test]
    fn system_time_before_the_unix_epoch_converts_down_to_the_nt_epoch() {
        let offset = NtTime::UNIX_EPOCH.sub(NtTime::NT_TIME_EPOCH);
        // WASI targets may have a `SystemTime` that starts at the Unix epoch.
        let Some(nt_epoch) = SystemTime::UNIX_EPOCH.checked_sub(offset) else {
            return;
        };
        assert_eq!(NtTime::try_from(nt_epoch), Ok(NtTime::NT_TIME_EPOCH));
        assert_eq!(
            NtTime::try_from(nt_epoch + Duration::from_secs(1)),
            Ok(NtTime::new(10_000_000))
        );
        if let Some(earlier) = nt_epoch.checked_sub(Duration::from_secs(1)) {
            assert_eq!(NtTime::try_from(earlier), Err(NtTimeError::Negative));
        }
    }

    #[test]
    fn nt_time_from_the_unix_epoch_on_converts_on_every_target() {
        assert_eq!(SystemTime::from(NtTime::UNIX_EPOCH), SystemTime::UNIX_EPOCH);
        assert_eq!(
            SystemTime::from(NtTime::new(NtTime::UNIX_EPOCH.0 + 10_000_005)),
            SystemTime::UNIX_EPOCH + Duration::new(1, 500)
        );
    }

    #[test]
    fn nt_time_before_the_unix_epoch_converts_when_the_target_holds_it() {
        for file_time in [0, 1, 10_000_000, NtTime::UNIX_EPOCH.0 - 1] {
            let before =
                Duration::from_nanos_u128(u128::from(NtTime::UNIX_EPOCH.0 - file_time) * 100);
            assert_eq!(
                NtTime::new(file_time).checked_system_time(),
                SystemTime::UNIX_EPOCH.checked_sub(before)
            );
        }
    }
}
