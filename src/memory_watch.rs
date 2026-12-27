//! Giving memory back to macOS when it runs short, through a VM's memory balloon. Shared by
//! the Apple engine (Virtualization.framework's balloon) and the Ferro engine (its own).
//!
//! Every [`TICK`], the engine asks [`MemoryWatch::tick`] what the guest may keep. When macOS
//! is short of memory the guest shrinks a step at a time, dropping disk cache first; once
//! macOS has had room for a while, it grows back, also a step at a time.

use std::time::Duration;

/// How often the engines check.
pub const TICK: Duration = Duration::from_secs(5);
/// How many checks in a row macOS must have room before each step goes back to the guest.
const CALM_TICKS: u32 = 3;

pub const PRESSURE_WARN: i32 = 2;
pub const PRESSURE_CRITICAL: i32 = 4;

/// Start taking memory from the guest once macOS has less than this percentage free.
const FREE_PCT_LOW: i32 = 20;
/// Only give memory back once macOS has at least this percentage free.
const FREE_PCT_HIGH: i32 = 35;

fn sysctl_i32(name: &std::ffi::CStr, default: i32) -> i32 {
    let mut value = default;
    let mut len = std::mem::size_of::<i32>();
    let r = unsafe { libc::sysctlbyname(name.as_ptr(), (&raw mut value).cast(), &mut len, std::ptr::null_mut(), 0) };
    if r == 0 { value } else { default }
}

/// macOS's memory pressure level: 1 normal, [`PRESSURE_WARN`] or [`PRESSURE_CRITICAL`].
pub fn host_memory_pressure() -> i32 {
    sysctl_i32(c"kern.memorystatus_vm_pressure_level", 1)
}

/// Percentage of the Mac's memory that is free or cheap to reclaim, as `memory_pressure` reports it.
pub fn host_free_percent() -> i32 {
    sysctl_i32(c"kern.memorystatus_level", 100)
}

/// The memory watch's next move for a guest with `full` bytes of memory whose balloon target is
/// `current`, given how much memory macOS has to spare.
#[derive(Debug, PartialEq, Eq)]
pub enum BalloonMove {
    Shrink(u64),
    Hold,
    Grow(u64),
}

pub fn balloon_move(full: u64, current: u64, free_pct: i32, pressure: i32) -> BalloonMove {
    const MIB: u64 = 1 << 20;
    // Small steps let the guest drop disk cache first instead of losing memory it is using.
    let step = (full / 8).max(256 * MIB);
    // Leave room for an interactive desktop. Only critical pressure warrants
    // asking for more than a quarter of the guest's memory.
    let reserve = if pressure >= PRESSURE_CRITICAL { full / 2 } else { full - full / 4 };
    let floor = reserve.max(full.min(1 << 30)).next_multiple_of(MIB).min(full);
    let current = current.min(full);
    let tight = pressure >= PRESSURE_WARN || free_pct < FREE_PCT_LOW;
    let roomy = pressure < PRESSURE_WARN && free_pct >= FREE_PCT_HIGH;
    if tight && current > floor {
        let step = if pressure >= PRESSURE_CRITICAL { step * 2 } else { step };
        BalloonMove::Shrink(current.saturating_sub(step).max(floor) & !(MIB - 1))
    } else if roomy && current < full {
        BalloonMove::Grow((current + step).min(full) & !(MIB - 1))
    } else {
        BalloonMove::Hold
    }
}

/// One VM's watch: how long macOS has had room.
#[derive(Default)]
pub struct MemoryWatch {
    calm: u32,
    warned: bool,
}

impl MemoryWatch {
    /// For a guest with `full` bytes of memory that may now keep `current`: the new amount it
    /// may keep, and why, or `None` to leave it.
    pub fn tick(&mut self, full: u64, current: u64) -> Option<(u64, String)> {
        self.sample(full, current, host_free_percent(), host_memory_pressure())
    }

    fn sample(&mut self, full: u64, current: u64, free_pct: i32, pressure: i32) -> Option<(u64, String)> {
        let action = balloon_move(full, current, free_pct, pressure);
        // Ignore an isolated warning. Critical pressure must be acted on immediately.
        let warned = std::mem::replace(&mut self.warned, matches!(action, BalloonMove::Shrink(_)));
        match action {
            BalloonMove::Shrink(target) => {
                self.calm = 0;
                if !warned && pressure < PRESSURE_CRITICAL {
                    return None;
                }
                Some((
                    target,
                    format!(
                        "host pressure {pressure}, {free_pct}% free, requesting {} MiB for the guest",
                        target >> 20
                    ),
                ))
            }
            BalloonMove::Grow(target) => {
                self.calm += 1;
                if self.calm < CALM_TICKS {
                    return None;
                }
                self.calm = 0;
                Some((target, format!("macOS has {free_pct}% memory free; the guest can grow to {} MiB", target >> 20)))
            }
            BalloonMove::Hold => {
                self.calm = 0;
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn holds_while_macos_has_room() {
        assert_eq!(balloon_move(8 * GIB, 8 * GIB, 50, 1), BalloonMove::Hold);
        // Between the thresholds nothing moves either way.
        assert_eq!(balloon_move(8 * GIB, 6 * GIB, 25, 1), BalloonMove::Hold);
    }

    #[test]
    fn shrinks_in_steps_down_to_the_floor() {
        assert_eq!(balloon_move(8 * GIB, 8 * GIB, 10, 1), BalloonMove::Shrink(7 * GIB));
        assert_eq!(balloon_move(8 * GIB, 8 * GIB, 50, PRESSURE_WARN), BalloonMove::Shrink(7 * GIB));
        assert_eq!(balloon_move(8 * GIB, 8 * GIB, 50, PRESSURE_CRITICAL), BalloonMove::Shrink(6 * GIB));
        assert_eq!(balloon_move(8 * GIB, 4 * GIB + GIB / 2, 5, PRESSURE_CRITICAL), BalloonMove::Shrink(4 * GIB));
        assert_eq!(balloon_move(8 * GIB, 4 * GIB, 5, PRESSURE_CRITICAL), BalloonMove::Hold);
    }

    #[test]
    fn short_pressure_spikes_do_not_churn_the_desktop() {
        let mut watch = MemoryWatch::default();
        let full = 4 * GIB;
        for pressure in [PRESSURE_WARN, 1, PRESSURE_WARN] {
            assert!(watch.sample(full, full, 42, pressure).is_none());
        }
        assert_eq!(watch.sample(full, full, 42, PRESSURE_WARN).unwrap().0, 7 * GIB / 2);
        assert_eq!(watch.sample(full, 7 * GIB / 2, 42, PRESSURE_WARN).unwrap().0, 3 * GIB);
        assert!(watch.sample(full, 3 * GIB, 42, PRESSURE_WARN).is_none());
        assert_eq!(watch.sample(full, 3 * GIB, 42, PRESSURE_CRITICAL).unwrap().0, 2 * GIB);
        for _ in 1..CALM_TICKS {
            assert!(watch.sample(full, 2 * GIB, 42, 1).is_none());
        }
        assert_eq!(watch.sample(full, 2 * GIB, 42, 1).unwrap().0, 5 * GIB / 2);
    }

    #[test]
    fn small_guests_keep_at_least_a_gigabyte() {
        assert_eq!(balloon_move(2 * GIB, 2 * GIB, 5, PRESSURE_CRITICAL), BalloonMove::Shrink(GIB + GIB / 2));
        assert_eq!(balloon_move(2 * GIB, GIB + GIB / 2, 5, PRESSURE_CRITICAL), BalloonMove::Shrink(GIB));
        assert_eq!(balloon_move(GIB, GIB, 5, PRESSURE_CRITICAL), BalloonMove::Hold);
    }

    #[test]
    fn grows_back_in_steps() {
        assert_eq!(balloon_move(8 * GIB, 2 * GIB, 40, 1), BalloonMove::Grow(3 * GIB));
        assert_eq!(balloon_move(8 * GIB, 7 * GIB + GIB / 2, 40, 1), BalloonMove::Grow(8 * GIB));
        assert_eq!(balloon_move(8 * GIB, 6 * GIB, 40, PRESSURE_WARN), BalloonMove::Hold);
    }
}
