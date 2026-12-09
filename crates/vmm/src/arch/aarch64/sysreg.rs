//! ARM64 system registers, identified the way both the exception syndrome of a trapped
//! `MRS`/`MSR` and Hypervisor.framework's `hv_sys_reg_t` encode them:
//! `op0:op1:CRn:CRm:op2` packed into 16 bits.

use std::fmt;

/// A system register.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct SysReg(u16);

impl SysReg {
    /// The register with this encoding.
    pub const fn new(op0: u16, op1: u16, crn: u16, crm: u16, op2: u16) -> SysReg {
        SysReg(((op0 & 3) << 14) | ((op1 & 7) << 11) | ((crn & 15) << 7) | ((crm & 15) << 3) | (op2 & 7))
    }

    /// The packed encoding, which is also Hypervisor.framework's `hv_sys_reg_t` value.
    pub const fn encoding(self) -> u16 {
        self.0
    }

    /// `(op0, op1, CRn, CRm, op2)`.
    pub const fn fields(self) -> (u16, u16, u16, u16, u16) {
        let e = self.0;
        (e >> 14, (e >> 11) & 7, (e >> 7) & 15, (e >> 3) & 15, e & 7)
    }
}

impl fmt::Debug for SysReg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The generic name assemblers accept for any system register.
        let (op0, op1, crn, crm, op2) = self.fields();
        write!(f, "S{op0}_{op1}_C{crn}_C{crm}_{op2}")
    }
}

/// Multiprocessor affinity: identifies a vCPU.
pub const MPIDR_EL1: SysReg = SysReg::new(3, 0, 0, 0, 5);
/// Processor feature register 0. Its GIC field says whether the GIC CPU interface is
/// reached through system registers.
pub const ID_AA64PFR0_EL1: SysReg = SysReg::new(3, 0, 0, 4, 0);
/// `ID_AA64PFR0_EL1.GIC`, bits 27:24: 1 means a GICv3/v4 system register interface.
pub const ID_AA64PFR0_GIC_MASK: u64 = 0xf << 24;
/// `ID_AA64PFR0_EL1.GIC` value for a GICv3 system register interface.
pub const ID_AA64PFR0_GIC_V3: u64 = 1 << 24;
/// Virtual timer control.
pub const CNTV_CTL_EL0: SysReg = SysReg::new(3, 3, 14, 3, 1);
/// Virtual timer compare value.
pub const CNTV_CVAL_EL0: SysReg = SysReg::new(3, 3, 14, 3, 2);

/// GICv3 CPU interface registers, which the GIC model handles (see `devices::gic`).
#[allow(missing_docs)]
pub mod icc {
    use super::SysReg;

    pub const PMR_EL1: SysReg = SysReg::new(3, 0, 4, 6, 0);
    pub const IAR0_EL1: SysReg = SysReg::new(3, 0, 12, 8, 0);
    pub const EOIR0_EL1: SysReg = SysReg::new(3, 0, 12, 8, 1);
    pub const HPPIR0_EL1: SysReg = SysReg::new(3, 0, 12, 8, 2);
    pub const BPR0_EL1: SysReg = SysReg::new(3, 0, 12, 8, 3);
    pub const AP0R0_EL1: SysReg = SysReg::new(3, 0, 12, 8, 4);
    pub const AP0R3_EL1: SysReg = SysReg::new(3, 0, 12, 8, 7);
    pub const AP1R0_EL1: SysReg = SysReg::new(3, 0, 12, 9, 0);
    pub const AP1R3_EL1: SysReg = SysReg::new(3, 0, 12, 9, 3);
    pub const DIR_EL1: SysReg = SysReg::new(3, 0, 12, 11, 1);
    pub const RPR_EL1: SysReg = SysReg::new(3, 0, 12, 11, 3);
    pub const SGI1R_EL1: SysReg = SysReg::new(3, 0, 12, 11, 5);
    pub const ASGI1R_EL1: SysReg = SysReg::new(3, 0, 12, 11, 6);
    pub const SGI0R_EL1: SysReg = SysReg::new(3, 0, 12, 11, 7);
    pub const IAR1_EL1: SysReg = SysReg::new(3, 0, 12, 12, 0);
    pub const EOIR1_EL1: SysReg = SysReg::new(3, 0, 12, 12, 1);
    pub const HPPIR1_EL1: SysReg = SysReg::new(3, 0, 12, 12, 2);
    pub const BPR1_EL1: SysReg = SysReg::new(3, 0, 12, 12, 3);
    pub const CTLR_EL1: SysReg = SysReg::new(3, 0, 12, 12, 4);
    pub const SRE_EL1: SysReg = SysReg::new(3, 0, 12, 12, 5);
    pub const IGRPEN0_EL1: SysReg = SysReg::new(3, 0, 12, 12, 6);
    pub const IGRPEN1_EL1: SysReg = SysReg::new(3, 0, 12, 12, 7);
}

/// `PSTATE` for entering a kernel: EL1 using SP_EL1, with debug, SError, IRQ and FIQ
/// exceptions masked, as the Linux boot protocol requires.
pub const PSTATE_EL1H_MASKED: u64 = 0x3c5;

/// The affinity fields of vCPU `index`'s MPIDR: 16 vCPUs per cluster (Aff0), clusters
/// numbered in Aff1. This is also the vCPU's `reg` in the device tree and the target
/// PSCI `CPU_ON` takes.
pub const fn mpidr_affinity(index: usize) -> u64 {
    (((index / 16) as u64) << 8) | (index % 16) as u64
}

/// The full MPIDR_EL1 value for vCPU `index`: its affinity plus the RES1 bit 31.
pub const fn mpidr(index: usize) -> u64 {
    (1 << 31) | mpidr_affinity(index)
}

/// The affinity fields of an MPIDR value (Aff3, Aff2, Aff1, Aff0), without flag bits.
pub const fn affinity_of(mpidr: u64) -> u64 {
    mpidr & 0xff_00ff_ffff
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodings_match_hypervisor_framework() {
        // Values of the matching HV_SYS_REG_* constants in <Hypervisor/hv_vcpu_types.h>.
        assert_eq!(MPIDR_EL1.encoding(), 0xc005);
        assert_eq!(CNTV_CTL_EL0.encoding(), 0xdf19);
        assert_eq!(CNTV_CVAL_EL0.encoding(), 0xdf1a);
        assert_eq!(SysReg::new(3, 4, 4, 1, 0).encoding(), 0xe208, "SP_EL1");
        assert_eq!(icc::IAR1_EL1.fields(), (3, 0, 12, 12, 0));
        assert_eq!(format!("{:?}", icc::EOIR1_EL1), "S3_0_C12_C12_1");
    }

    #[test]
    fn affinities() {
        assert_eq!(mpidr_affinity(0), 0);
        assert_eq!(mpidr_affinity(15), 15);
        assert_eq!(mpidr_affinity(17), 0x101);
        assert_eq!(mpidr(1), 0x8000_0001);
        assert_eq!(affinity_of(mpidr(17)), 0x101);
    }
}
