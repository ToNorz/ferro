//! Decoding exception syndromes: why a guest exited to the VMM.
//!
//! When the guest does something the hypervisor traps, the exit carries an Exception
//! Syndrome Register (ESR) value. Its top bits are the exception class; the rest (the
//! instruction-specific syndrome, ISS) says which register, how wide, which direction.
//! See "ESR_EL2" in the Arm Architecture Reference Manual.

use super::sysreg::SysReg;

/// A decoded exception syndrome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exception {
    /// `WFI` (wait for interrupt) or, with `wfe` set, `WFE` (wait for event).
    Wait {
        /// Whether it was `WFE` rather than `WFI`.
        wfe: bool,
    },
    /// `HVC` from AArch64: a hypervisor call, which PSCI uses.
    Hvc {
        /// The instruction's immediate.
        imm: u16,
    },
    /// `SMC` from AArch64: a secure monitor call, the other way to make PSCI calls.
    Smc {
        /// The instruction's immediate.
        imm: u16,
    },
    /// A trapped `MRS` or `MSR`.
    SysReg(SysRegAccess),
    /// A data abort from the guest: a load or store to an address with no RAM behind it,
    /// which is how the guest reaches device registers.
    DataAbort(DataAbort),
    /// Any other exception class, by number.
    Other {
        /// The exception class.
        class: u8,
    },
}

/// A trapped system register access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SysRegAccess {
    /// The register.
    pub reg: SysReg,
    /// The general-purpose register transferred (31 means XZR).
    pub rt: u8,
    /// `MRS` (read into `rt`) rather than `MSR` (write from `rt`).
    pub read: bool,
}

/// A data abort's syndrome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataAbort {
    /// Whether the rest of these fields are valid. Load/store pair and other multi-register
    /// instructions don't fill them in, and can't be emulated from the syndrome alone.
    pub valid: bool,
    /// Access size in bytes: 1, 2, 4 or 8.
    pub size: u8,
    /// Whether a load sign-extends the value.
    pub sign_extend: bool,
    /// The general-purpose register loaded or stored (31 means XZR).
    pub rt: u8,
    /// Whether `rt` is a 64-bit (X) register rather than a 32-bit (W) one.
    pub sixty_four: bool,
    /// A store rather than a load.
    pub write: bool,
}

/// Exception classes the VMM handles (ESR bits 31:26).
mod class {
    pub const WFX: u8 = 0x01;
    pub const HVC64: u8 = 0x16;
    pub const SMC64: u8 = 0x17;
    pub const SYS64: u8 = 0x18;
    pub const DATA_ABORT_LOWER: u8 = 0x24;
}

impl Exception {
    /// Decode an ESR value.
    pub fn decode(esr: u64) -> Exception {
        let class = ((esr >> 26) & 0x3f) as u8;
        let iss = esr & 0x1ff_ffff;
        let bit = |n: u32| (iss >> n) & 1 == 1;
        let field = |lo: u32, width: u32| ((iss >> lo) & ((1 << width) - 1)) as u16;
        match class {
            class::WFX => Exception::Wait { wfe: bit(0) },
            class::HVC64 => Exception::Hvc { imm: field(0, 16) },
            class::SMC64 => Exception::Smc { imm: field(0, 16) },
            class::SYS64 => Exception::SysReg(SysRegAccess {
                reg: SysReg::new(field(20, 2), field(14, 3), field(10, 4), field(1, 4), field(17, 3)),
                rt: field(5, 5) as u8,
                read: bit(0),
            }),
            class::DATA_ABORT_LOWER => Exception::DataAbort(DataAbort {
                valid: bit(24),
                size: 1 << field(22, 2),
                sign_extend: bit(21),
                rt: field(16, 5) as u8,
                sixty_four: bit(15),
                write: bit(6),
            }),
            class => Exception::Other { class },
        }
    }
}

/// The name of an exception class, for error messages.
pub fn class_name(class: u8) -> &'static str {
    match class {
        0x00 => "unknown reason",
        0x01 => "WFI/WFE",
        0x07 => "SVE/SIMD/FP access",
        0x0e => "illegal execution state",
        0x16 => "HVC",
        0x17 => "SMC",
        0x18 => "system register access",
        0x20 => "instruction abort",
        0x22 => "PC alignment fault",
        0x24 => "data abort",
        0x26 => "SP alignment fault",
        0x2f => "SError",
        0x30 => "breakpoint",
        0x32 => "software step",
        0x34 => "watchpoint",
        0x3c => "BRK instruction",
        _ => "unrecognized exception",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::aarch64::sysreg::icc;

    const fn esr(class: u64, iss: u64) -> u64 {
        (class << 26) | (1 << 25) | iss
    }

    #[test]
    fn data_abort_store_word() {
        // str w3, [x0]: ISV, SAS=2 (word), SRT=3, WnR.
        let e = Exception::decode(esr(0x24, (1 << 24) | (2 << 22) | (3 << 16) | (1 << 6)));
        assert_eq!(
            e,
            Exception::DataAbort(DataAbort {
                valid: true,
                size: 4,
                sign_extend: false,
                rt: 3,
                sixty_four: false,
                write: true
            })
        );
    }

    #[test]
    fn data_abort_signed_byte_load_into_x() {
        let e = Exception::decode(esr(0x24, (1 << 24) | (1 << 21) | (30 << 16) | (1 << 15)));
        let Exception::DataAbort(da) = e else { panic!("{e:?}") };
        assert!(da.valid && da.sign_extend && da.sixty_four && !da.write);
        assert_eq!((da.size, da.rt), (1, 30));
    }

    #[test]
    fn data_abort_without_syndrome() {
        let Exception::DataAbort(da) = Exception::decode(esr(0x24, 1 << 6)) else { panic!() };
        assert!(!da.valid);
    }

    #[test]
    fn system_register_read() {
        // mrs x5, ICC_IAR1_EL1: op0=3 op1=0 CRn=12 CRm=12 op2=0, Rt=5, read.
        let iss = (3 << 20) | (12 << 10) | (12 << 1) | (5 << 5) | 1;
        assert_eq!(
            Exception::decode(esr(0x18, iss)),
            Exception::SysReg(SysRegAccess { reg: icc::IAR1_EL1, rt: 5, read: true })
        );
    }

    #[test]
    fn calls_and_waits() {
        assert_eq!(Exception::decode(esr(0x16, 0)), Exception::Hvc { imm: 0 });
        assert_eq!(Exception::decode(esr(0x17, 7)), Exception::Smc { imm: 7 });
        assert_eq!(Exception::decode(esr(0x01, 0)), Exception::Wait { wfe: false });
        assert_eq!(Exception::decode(esr(0x01, 1)), Exception::Wait { wfe: true });
        assert_eq!(Exception::decode(esr(0x3c, 0)), Exception::Other { class: 0x3c });
        assert_eq!(class_name(0x3c), "BRK instruction");
    }
}
