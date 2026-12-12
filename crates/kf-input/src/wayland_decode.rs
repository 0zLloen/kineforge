//! Pure decoding of `zwp_relative_pointer_v1.relative_motion` (Wayland,
//! research/notes/input.md §2.5). No connection and no OS calls: the capture
//! needs a window (X-R6) and does not exist yet.

use kf_core::Nanos;

/// `src_ts_ns`, `dx` and `dy` of one `relative_motion`.
///
/// The unaccelerated deltas are `wl_fixed` (24.8 signed fixed point) as sent,
/// which is exactly units × 256, the source's `value_scale`; nothing is
/// rounded or clamped. (wayland-client hands them out as `f64`, the same value
/// divided by 256: exact, so × 256 gives it back.)
///
/// `utime` is a 64-bit count of microseconds in two halves, of unspecified
/// base: converted to ns, never offset. `None` if the ns leave i64 (292 000
/// years).
pub fn relative_motion(
    utime_hi: u32,
    utime_lo: u32,
    dx_unaccel: i32,
    dy_unaccel: i32,
) -> (Option<Nanos>, i32, i32) {
    let us = u64::from(utime_hi) << 32 | u64::from(utime_lo);
    let ns = us.checked_mul(1000).and_then(|ns| i64::try_from(ns).ok());
    (ns.map(Nanos), dx_unaccel, dy_unaccel)
}

#[cfg(test)]
mod tests {
    use super::relative_motion;
    use kf_core::{Nanos, ValueScale};

    #[test]
    fn deltas_are_units_times_256() {
        // As on the wire: 1.0, −1.5, the smallest step, the ends of the range.
        for (wire, units) in [
            (0x0000_0100u32, 1.0),
            (0xFFFF_FE80, -1.5),
            (0x0000_0001, 1.0 / 256.0),
            (0xFFFF_FFFF, -1.0 / 256.0),
            (0, 0.0),
            (0x7FFF_FFFF, 8_388_607.996_093_75),
            (0x8000_0000, -8_388_608.0),
        ] {
            let (_, dx, dy) = relative_motion(0, 0, wire as i32, 0);
            let scale = f64::from(ValueScale::X256.get());
            assert_eq!((f64::from(dx) / scale, dy), (units, 0));
            // Each axis is its own.
            assert_eq!(
                relative_motion(0, 0, 0, wire as i32),
                (Some(Nanos(0)), 0, dx)
            );
        }
    }

    #[test]
    fn utime_is_joined_and_converted() {
        let t = |hi, lo| relative_motion(hi, lo, 0, 0).0;
        assert_eq!(t(0, 1), Some(Nanos(1000)));
        assert_eq!(t(0, u32::MAX), Some(Nanos(4_294_967_295_000)));
        assert_eq!(t(1, 0), Some(Nanos(4_294_967_296_000)));
        assert_eq!(t(2, 3), Some(Nanos(8_589_934_595_000)));
        // i64::MAX ns is 9 223 372 036 854 775 µs and a rest.
        assert_eq!(
            t(0x0020_C49B, 0xA5E3_53F7),
            Some(Nanos(9_223_372_036_854_775_000))
        );
        assert_eq!(t(0x0020_C49B, 0xA5E3_53F8), None);
        assert_eq!(t(u32::MAX, u32::MAX), None);
    }
}
