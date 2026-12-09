//! PSCI, the Power State Coordination Interface: how an ARM64 guest starts secondary CPUs,
//! turns them off, and powers off or resets the machine.
//!
//! The guest makes PSCI calls with `HVC` (the device tree says so), following the SMC
//! Calling Convention: function ID in `x0`, arguments in `x1`–`x3`, result back in `x0`.
//! This module only decodes calls; the vCPU loop carries them out, since that needs the
//! state of every vCPU.

/// A decoded PSCI (or SMCCC) call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    /// `PSCI_VERSION`.
    Version,
    /// `CPU_SUSPEND`: idle this vCPU until something wakes it.
    CpuSuspend,
    /// `CPU_OFF`: turn the calling vCPU off.
    CpuOff,
    /// `CPU_ON`: start another vCPU.
    CpuOn {
        /// MPIDR affinity of the vCPU to start.
        target: u64,
        /// Physical address to start executing at.
        entry: u64,
        /// Value for the new vCPU's `x0`.
        context: u64,
    },
    /// `AFFINITY_INFO`: is a vCPU on or off?
    AffinityInfo {
        /// MPIDR affinity of the vCPU asked about.
        target: u64,
        /// Affinity level; only level 0 (a single vCPU) is supported.
        level: u64,
    },
    /// `MIGRATE_INFO_TYPE`.
    MigrateInfoType,
    /// `SYSTEM_OFF`.
    SystemOff,
    /// `SYSTEM_RESET`.
    SystemReset,
    /// `PSCI_FEATURES`: is a function implemented?
    Features {
        /// The function ID asked about.
        function: u32,
    },
    /// `SMCCC_VERSION`.
    SmcccVersion,
    /// Anything else, which returns [`NOT_SUPPORTED`].
    Unsupported {
        /// The function ID.
        function: u32,
    },
}

/// PSCI version 1.0.
pub const PSCI_VERSION_1_0: u64 = 0x1_0000;
/// SMC Calling Convention version 1.1.
pub const SMCCC_VERSION_1_1: u64 = 0x1_0001;
/// `MIGRATE_INFO_TYPE`: no trusted OS that needs migrating.
pub const MIGRATE_INFO_NOT_REQUIRED: u64 = 2;

/// Success.
pub const SUCCESS: u64 = 0;
/// The function isn't implemented.
pub const NOT_SUPPORTED: u64 = -1i64 as u64;
/// An argument is invalid.
pub const INVALID_PARAMETERS: u64 = -2i64 as u64;
/// `CPU_ON` for a vCPU that is already on.
pub const ALREADY_ON: u64 = -4i64 as u64;
/// `CPU_ON` for a vCPU that is already starting.
pub const ON_PENDING: u64 = -5i64 as u64;
/// `CPU_ON` with an entry point outside guest RAM.
pub const INVALID_ADDRESS: u64 = -9i64 as u64;

/// `AFFINITY_INFO` results.
pub mod affinity {
    /// The vCPU is on.
    pub const ON: u64 = 0;
    /// The vCPU is off.
    pub const OFF: u64 = 1;
    /// The vCPU is starting.
    pub const ON_PENDING: u64 = 2;
}

/// Function IDs. 32-bit calls are `0x84…`, 64-bit calls `0xC4…`.
pub(crate) mod fid {
    pub const VERSION: u32 = 0x8400_0000;
    pub const CPU_SUSPEND_32: u32 = 0x8400_0001;
    pub const CPU_SUSPEND_64: u32 = 0xC400_0001;
    pub const CPU_OFF: u32 = 0x8400_0002;
    pub const CPU_ON_32: u32 = 0x8400_0003;
    pub const CPU_ON_64: u32 = 0xC400_0003;
    pub const AFFINITY_INFO_32: u32 = 0x8400_0004;
    pub const AFFINITY_INFO_64: u32 = 0xC400_0004;
    pub const MIGRATE_INFO_TYPE: u32 = 0x8400_0006;
    pub const SYSTEM_OFF: u32 = 0x8400_0008;
    pub const SYSTEM_RESET: u32 = 0x8400_0009;
    pub const FEATURES: u32 = 0x8400_000A;
    pub const SMCCC_VERSION: u32 = 0x8000_0000;
}

/// Decode a call from the guest's `x0`–`x3`.
pub fn decode(x: [u64; 4]) -> Call {
    let function = x[0] as u32;
    // 32-bit calls only pass the low 32 bits of each argument.
    let arg = |i: usize| if function & 0x4000_0000 == 0 { x[i] & 0xffff_ffff } else { x[i] };
    match function {
        fid::VERSION => Call::Version,
        fid::CPU_SUSPEND_32 | fid::CPU_SUSPEND_64 => Call::CpuSuspend,
        fid::CPU_OFF => Call::CpuOff,
        fid::CPU_ON_32 | fid::CPU_ON_64 => Call::CpuOn { target: arg(1), entry: arg(2), context: arg(3) },
        fid::AFFINITY_INFO_32 | fid::AFFINITY_INFO_64 => Call::AffinityInfo { target: arg(1), level: arg(2) },
        fid::MIGRATE_INFO_TYPE => Call::MigrateInfoType,
        fid::SYSTEM_OFF => Call::SystemOff,
        fid::SYSTEM_RESET => Call::SystemReset,
        fid::FEATURES => Call::Features { function: arg(1) as u32 },
        fid::SMCCC_VERSION => Call::SmcccVersion,
        function => Call::Unsupported { function },
    }
}

/// What `PSCI_FEATURES` returns for `function`: 0 if implemented.
pub fn features(function: u32) -> u64 {
    match decode([function as u64, 0, 0, 0]) {
        Call::Unsupported { .. } => NOT_SUPPORTED,
        _ => SUCCESS,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_on_64_and_32() {
        assert_eq!(
            decode([0xC400_0003, 0x101, 0x4008_0000, 7]),
            Call::CpuOn { target: 0x101, entry: 0x4008_0000, context: 7 }
        );
        // 32-bit calls ignore the upper halves.
        assert_eq!(
            decode([0x8400_0003, 0xffff_ffff_0000_0002, 0x1_4000_0000, 0]),
            Call::CpuOn { target: 2, entry: 0x4000_0000, context: 0 }
        );
    }

    #[test]
    fn power_calls() {
        assert_eq!(decode([0x8400_0008, 0, 0, 0]), Call::SystemOff);
        assert_eq!(decode([0x8400_0009, 0, 0, 0]), Call::SystemReset);
        assert_eq!(decode([0x8400_0002, 0, 0, 0]), Call::CpuOff);
        // The upper half of x0 is ignored: function IDs are 32 bits.
        assert_eq!(decode([0xdead_0000_8400_0000, 0, 0, 0]), Call::Version);
    }

    #[test]
    fn features_lists_what_is_implemented() {
        assert_eq!(features(0xC400_0003), SUCCESS);
        assert_eq!(features(0x8000_0000), SUCCESS);
        assert_eq!(features(0x8400_0005), NOT_SUPPORTED, "CPU_FREEZE");
        assert_eq!(decode([0x8600_0000, 0, 0, 0]), Call::Unsupported { function: 0x8600_0000 });
    }
}
