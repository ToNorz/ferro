//! The guest's virtual timer (`CNTV_*`).
//!
//! The guest programs the timer itself: Hypervisor.framework switches the timer registers
//! with the vCPU. What the VMM does is deliver its interrupt through the GIC (it's PPI 27,
//! which the device tree tells the guest) and, when the vCPU waits for an interrupt, work
//! out how long it can sleep.

use std::time::Duration;

/// The virtual timer's interrupt: PPI 11, GIC interrupt ID 27.
pub const VTIMER_INTID: u32 = 27;
/// The virtual timer's PPI number, as the device tree writes it.
pub const VTIMER_PPI: u32 = VTIMER_INTID - 16;
/// The other timers' PPIs, which the device tree has to list too: secure physical,
/// non-secure physical and hypervisor.
pub const SECURE_PHYS_PPI: u32 = 13;
/// Non-secure physical timer PPI.
pub const PHYS_PPI: u32 = 14;
/// Hypervisor timer PPI.
pub const HYP_PPI: u32 = 10;
/// The GIC's maintenance interrupt (PPI 9, interrupt ID 25), which a guest hypervisor uses
/// with nested virtualization. Not a timer, but the GIC's and the timers' PPIs are kept
/// together.
pub const GIC_MAINTENANCE_PPI: u32 = 9;

/// `CNTV_CTL_EL0` bits.
pub mod ctl {
    /// The timer is enabled.
    pub const ENABLE: u64 = 1 << 0;
    /// The timer's interrupt is masked.
    pub const IMASK: u64 = 1 << 1;
    /// The timer condition is met (read-only).
    pub const ISTATUS: u64 = 1 << 2;
}

/// Whether the timer, with control register `ctl`, is asserting its interrupt.
pub fn interrupt_asserted(ctl: u64) -> bool {
    ctl & (ctl::ENABLE | ctl::IMASK | ctl::ISTATUS) == ctl::ENABLE | ctl::ISTATUS
}

/// How many counter ticks from `now` until the timer, with control register `ctl` and
/// compare value `cval`, will interrupt. `Some(0)` if it's due already; `None` if it's
/// disabled or masked and so won't interrupt at all.
pub fn ticks_until_interrupt(ctl: u64, cval: u64, now: u64) -> Option<u64> {
    if ctl & ctl::ENABLE == 0 || ctl & ctl::IMASK != 0 {
        return None;
    }
    Some(cval.saturating_sub(now))
}

/// Convert counter ticks at `frequency` Hz to a duration, rounding up so a sleep never
/// ends before the deadline.
pub fn ticks_to_duration(ticks: u64, frequency: u64) -> Duration {
    let frequency = frequency.max(1) as u128;
    let nanos = (ticks as u128 * 1_000_000_000).div_ceil(frequency);
    Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assertion_needs_enabled_unmasked_and_due() {
        assert!(interrupt_asserted(ctl::ENABLE | ctl::ISTATUS));
        assert!(!interrupt_asserted(ctl::ENABLE | ctl::ISTATUS | ctl::IMASK));
        assert!(!interrupt_asserted(ctl::ISTATUS));
        assert!(!interrupt_asserted(ctl::ENABLE));
    }

    #[test]
    fn deadlines() {
        assert_eq!(ticks_until_interrupt(ctl::ENABLE, 1000, 400), Some(600));
        assert_eq!(ticks_until_interrupt(ctl::ENABLE, 1000, 2000), Some(0));
        assert_eq!(ticks_until_interrupt(ctl::ENABLE | ctl::IMASK, 1000, 0), None);
        assert_eq!(ticks_until_interrupt(0, 1000, 0), None);
    }

    #[test]
    fn tick_conversion_rounds_up() {
        // Apple Silicon's counter runs at 24 MHz.
        assert_eq!(ticks_to_duration(24_000_000, 24_000_000), Duration::from_secs(1));
        assert_eq!(ticks_to_duration(1, 24_000_000), Duration::from_nanos(42));
        assert_eq!(ticks_to_duration(u64::MAX, 1), Duration::from_nanos(u64::MAX));
        assert_eq!(VTIMER_PPI, 11);
    }
}
