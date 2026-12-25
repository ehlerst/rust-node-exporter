#[cfg(test)]
use crate::metrics::DataPoint;
use crate::metrics::MetricBatch;

// ---------------------------------------------------------------------------
// Pure helper: convert a synthetic timex-like struct into metric data points.
// This function is testable without calling adjtimex.
// ---------------------------------------------------------------------------

/// A pure-data representation of the fields we need from `libc::timex`.
/// Kept separate from the unsafe FFI call so tests can supply synthetic values.
#[derive(Debug, Clone, Copy, Default)]
pub struct TimexSnapshot {
    /// Time offset in microseconds (libc::timex.offset).
    pub offset_us: i64,
    /// Frequency offset: ppm scaled by 2^16 (libc::timex.freq).
    pub freq_scaled: i64,
    /// Maximum error in microseconds (libc::timex.maxerror).
    pub maxerror_us: i64,
    /// Estimated error in microseconds (libc::timex.esterror).
    pub esterror_us: i64,
    /// Clock status bits (libc::timex.status).
    pub status: i32,
}

impl TimexSnapshot {
    /// Return `true` when the clock is considered synchronized.
    ///
    /// STA_UNSYNC (0x0040) is the only bit we check — if it is set the kernel
    /// has never (or not recently) synchronized.  A zero status or status with
    /// other bits (e.g. STA_PLL) still counts as synchronized.
    fn is_synchronized(&self) -> bool {
        const STA_UNSYNC: i32 = 0x0040;
        self.status & STA_UNSYNC == 0
    }

    /// Convert the snapshot into a slice of `DataPoint`s suitable for
    /// `MetricBatch::add_gauge`.
    #[cfg(test)]
    pub fn to_data_points(self) -> Vec<DataPoint> {
        vec![
            DataPoint {
                value: (self.offset_us as f64) / 1_000_000.0,
                attrs: vec![],
            },
            DataPoint {
                value: (self.maxerror_us as f64) / 1_000_000.0,
                attrs: vec![],
            },
            DataPoint {
                value: (self.esterror_us as f64) / 1_000_000.0,
                attrs: vec![],
            },
            DataPoint {
                // freq is ppm scaled by 2^16 (16-bit fixed-point)
                value: (self.freq_scaled as f64) / 65536.0,
                attrs: vec![],
            },
            DataPoint {
                value: if self.is_synchronized() { 1.0 } else { 0.0 },
                attrs: vec![],
            },
        ]
    }
}

// ---------------------------------------------------------------------------
// Live collector
// ---------------------------------------------------------------------------

/// Collect NTP/clock discipline metrics via `adjtimex(2)`.
///
/// # Safety
///
/// The `libc::adjtimex` call reads kernel timekeeping state into a stack-
/// allocated `libc::timex` struct.  The unsafe block is confined to the FFI
/// call itself; all conversion from the raw struct into `TimexSnapshot` is
/// pure Rust and does not touch raw pointers.
pub fn collect(batch: &mut MetricBatch) {
    // SAFETY: adjtimex writes into a stack-allocated, properly-aligned
    // libc::timex.  The kernel only ever reads the `modes` field to decide
    // whether to set the clock; we zero-initialise it, which means "query
    // only, do not adjust".  This is the documented safe usage.
    let mut tx: libc::timex = unsafe { std::mem::zeroed() };
    tx.modes = 0;
    let _rc = unsafe { libc::adjtimex(&mut tx) };

    // Casts are needed on 32-bit targets (e.g. armv7/armv6) where c_long is i32.
    #[allow(clippy::unnecessary_cast)]
    let snap = TimexSnapshot {
        offset_us: tx.offset as i64,
        freq_scaled: tx.freq as i64,
        maxerror_us: tx.maxerror as i64,
        esterror_us: tx.esterror as i64,
        status: tx.status,
    };

    let values: [f64; 5] = [
        (snap.offset_us as f64) / 1_000_000.0,
        (snap.maxerror_us as f64) / 1_000_000.0,
        (snap.esterror_us as f64) / 1_000_000.0,
        (snap.freq_scaled as f64) / 65536.0,
        if snap.is_synchronized() { 1.0 } else { 0.0 },
    ];
    let specs: [(&str, &str, &str); 5] = [
        (
            "system.clock.offset",
            "Clock offset between local and reference clock",
            "s",
        ),
        ("system.clock.max_error", "Maximum clock error", "s"),
        ("system.clock.estimated_error", "Estimated clock error", "s"),
        (
            "system.clock.frequency_offset",
            "Clock frequency offset",
            "ppm",
        ),
        (
            "system.clock.status",
            "Clock synchronization status (1 = synchronized)",
            "1",
        ),
    ];

    for ((name, desc, unit), value) in specs.into_iter().zip(values) {
        batch.add_gauge_one(name, desc, unit, value);
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_timex_snapshot_synchronized() {
        let snap = TimexSnapshot {
            offset_us: 500,
            freq_scaled: 65536, // 1.0 ppm
            maxerror_us: 1_000_000,
            esterror_us: 500_000,
            status: 0, // STA_UNSYNC not set → synchronized
        };
        assert!(snap.is_synchronized());

        let pts = snap.to_data_points();
        assert_eq!(pts.len(), 5);

        // offset: 500 µs → 0.0005 s
        assert!((pts[0].value - 0.0005).abs() < 1e-9);
        // max_error: 1_000_000 µs → 1.0 s
        assert!((pts[1].value - 1.0).abs() < 1e-9);
        // est_error: 500_000 µs → 0.5 s
        assert!((pts[2].value - 0.5).abs() < 1e-9);
        // freq: 65536 / 65536 = 1.0 ppm
        assert!((pts[3].value - 1.0).abs() < 1e-9);
        // status: synchronized → 1.0
        assert!((pts[4].value - 1.0).abs() < 1e-9);
    }

    #[test]
    fn test_timex_snapshot_unsynchronized() {
        let snap = TimexSnapshot {
            offset_us: 0,
            freq_scaled: 0,
            maxerror_us: 16_000_000,
            esterror_us: 16_000_000,
            status: 0x0040, // STA_UNSYNC set
        };
        assert!(!snap.is_synchronized());
        let pts = snap.to_data_points();
        // status: unsynchronized → 0.0
        assert!((pts[4].value - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_timex_snapshot_default() {
        let snap = TimexSnapshot::default();
        assert!(snap.is_synchronized());
        let pts = snap.to_data_points();
        for p in &pts {
            assert!(p.value.is_finite());
        }
    }
}
