//! Raw bindings to the parts of Hypervisor.framework the backend uses, for Apple Silicon
//! (`<Hypervisor/hv.h>` and friends in the macOS SDK), plus the Mach clock.
//!
//! These are kept to exactly the declarations in Apple's headers; the safe wrapper is in
//! the parent module.

#![allow(non_camel_case_types, dead_code)]

use std::ffi::c_void;

/// `hv_return_t`: `HV_SUCCESS` or one of the errors below.
pub type hv_return_t = i32;
/// `hv_vcpu_t`: a vCPU handle.
pub type hv_vcpu_t = u64;
/// `hv_ipa_t`: a guest physical (intermediate physical) address.
pub type hv_ipa_t = u64;
/// `hv_memory_flags_t`.
pub type hv_memory_flags_t = u64;
/// `hv_allocate_flags_t`.
pub type hv_allocate_flags_t = u64;
/// `hv_reg_t`: general-purpose and special registers.
pub type hv_reg_t = u32;
/// `hv_sys_reg_t`: system registers, encoded as `op0:op1:CRn:CRm:op2`.
pub type hv_sys_reg_t = u16;
/// `hv_interrupt_type_t`.
pub type hv_interrupt_type_t = u32;
/// `hv_exit_reason_t`.
pub type hv_exit_reason_t = u32;
/// `hv_vm_config_t` and `hv_vcpu_config_t` are OS objects; NULL means the defaults.
pub type hv_config_t = *mut c_void;

pub const HV_SUCCESS: hv_return_t = 0;
pub const HV_ERROR: hv_return_t = 0xfae9_4001_u32 as i32;
pub const HV_BUSY: hv_return_t = 0xfae9_4002_u32 as i32;
pub const HV_BAD_ARGUMENT: hv_return_t = 0xfae9_4003_u32 as i32;
pub const HV_ILLEGAL_GUEST_STATE: hv_return_t = 0xfae9_4004_u32 as i32;
pub const HV_NO_RESOURCES: hv_return_t = 0xfae9_4005_u32 as i32;
pub const HV_NO_DEVICE: hv_return_t = 0xfae9_4006_u32 as i32;
pub const HV_DENIED: hv_return_t = 0xfae9_4007_u32 as i32;
pub const HV_UNSUPPORTED: hv_return_t = 0xfae9_400f_u32 as i32;

pub const HV_ALLOCATE_DEFAULT: hv_allocate_flags_t = 0;
pub const HV_MEMORY_READ: hv_memory_flags_t = 1 << 0;
pub const HV_MEMORY_WRITE: hv_memory_flags_t = 1 << 1;
pub const HV_MEMORY_EXEC: hv_memory_flags_t = 1 << 2;

pub const HV_REG_X0: hv_reg_t = 0;
pub const HV_REG_PC: hv_reg_t = 31;
pub const HV_REG_FPCR: hv_reg_t = 32;
pub const HV_REG_FPSR: hv_reg_t = 33;
pub const HV_REG_CPSR: hv_reg_t = 34;

pub const HV_INTERRUPT_TYPE_IRQ: hv_interrupt_type_t = 0;
pub const HV_INTERRUPT_TYPE_FIQ: hv_interrupt_type_t = 1;

pub const HV_EXIT_REASON_CANCELED: hv_exit_reason_t = 0;
pub const HV_EXIT_REASON_EXCEPTION: hv_exit_reason_t = 1;
pub const HV_EXIT_REASON_VTIMER_ACTIVATED: hv_exit_reason_t = 2;
pub const HV_EXIT_REASON_UNKNOWN: hv_exit_reason_t = 3;

/// `hv_vcpu_exit_exception_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct hv_vcpu_exit_exception_t {
    pub syndrome: u64,
    pub virtual_address: u64,
    pub physical_address: hv_ipa_t,
}

/// `hv_vcpu_exit_t`: written by the framework after each `hv_vcpu_run`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct hv_vcpu_exit_t {
    pub reason: hv_exit_reason_t,
    pub exception: hv_vcpu_exit_exception_t,
}

#[link(name = "Hypervisor", kind = "framework")]
unsafe extern "C" {
    pub fn hv_vm_create(config: hv_config_t) -> hv_return_t;
    pub fn hv_vm_destroy() -> hv_return_t;
    pub fn hv_vm_allocate(addr: *mut *mut c_void, size: usize, flags: hv_allocate_flags_t) -> hv_return_t;
    pub fn hv_vm_deallocate(addr: *mut c_void, size: usize) -> hv_return_t;
    pub fn hv_vm_map(addr: *mut c_void, ipa: hv_ipa_t, size: usize, flags: hv_memory_flags_t) -> hv_return_t;
    pub fn hv_vm_unmap(ipa: hv_ipa_t, size: usize) -> hv_return_t;
    pub fn hv_vm_get_max_vcpu_count(max_vcpu_count: *mut u32) -> hv_return_t;

    pub fn hv_vcpu_create(vcpu: *mut hv_vcpu_t, exit: *mut *const hv_vcpu_exit_t, config: hv_config_t) -> hv_return_t;
    pub fn hv_vcpu_destroy(vcpu: hv_vcpu_t) -> hv_return_t;
    pub fn hv_vcpu_run(vcpu: hv_vcpu_t) -> hv_return_t;
    pub fn hv_vcpus_exit(vcpus: *const hv_vcpu_t, vcpu_count: u32) -> hv_return_t;
    pub fn hv_vcpu_get_reg(vcpu: hv_vcpu_t, reg: hv_reg_t, value: *mut u64) -> hv_return_t;
    pub fn hv_vcpu_set_reg(vcpu: hv_vcpu_t, reg: hv_reg_t, value: u64) -> hv_return_t;
    pub fn hv_vcpu_get_sys_reg(vcpu: hv_vcpu_t, reg: hv_sys_reg_t, value: *mut u64) -> hv_return_t;
    pub fn hv_vcpu_set_sys_reg(vcpu: hv_vcpu_t, reg: hv_sys_reg_t, value: u64) -> hv_return_t;
    pub fn hv_vcpu_get_simd_fp_reg(vcpu: hv_vcpu_t, reg: u32, value: *mut u128) -> hv_return_t;
    /// `hv_vcpu_set_simd_fp_reg`, with its 128-bit vector argument passed by pointer: see
    /// the shim below.
    pub fn ferro_hv_vcpu_set_simd_fp_reg(vcpu: hv_vcpu_t, reg: u32, value: *const u128) -> hv_return_t;
    pub fn hv_vcpu_set_pending_interrupt(vcpu: hv_vcpu_t, kind: hv_interrupt_type_t, pending: bool) -> hv_return_t;
    pub fn hv_vcpu_set_vtimer_mask(vcpu: hv_vcpu_t, vtimer_is_masked: bool) -> hv_return_t;
    pub fn hv_vcpu_set_vtimer_offset(vcpu: hv_vcpu_t, vtimer_offset: u64) -> hv_return_t;
}

/// `mach_timebase_info_data_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct mach_timebase_info {
    pub numer: u32,
    pub denom: u32,
}

unsafe extern "C" {
    /// The host's counter. On Apple Silicon this is the ARM generic timer's count, the same
    /// clock the guest's virtual counter runs on.
    pub fn mach_absolute_time() -> u64;
    pub fn mach_timebase_info(info: *mut mach_timebase_info) -> i32;
}

/// The name of an `hv_return_t`, for error messages.
pub fn return_name(ret: hv_return_t) -> String {
    match ret {
        HV_SUCCESS => "HV_SUCCESS".into(),
        HV_ERROR => "HV_ERROR".into(),
        HV_BUSY => "HV_BUSY".into(),
        HV_BAD_ARGUMENT => "HV_BAD_ARGUMENT".into(),
        HV_ILLEGAL_GUEST_STATE => "HV_ILLEGAL_GUEST_STATE".into(),
        HV_NO_RESOURCES => "HV_NO_RESOURCES".into(),
        HV_NO_DEVICE => "HV_NO_DEVICE".into(),
        HV_DENIED => "HV_DENIED (is the process signed with the com.apple.security.hypervisor entitlement?)".into(),
        HV_UNSUPPORTED => "HV_UNSUPPORTED".into(),
        other => format!("error {:#x}", other as u32),
    }
}

// `hv_vcpu_set_simd_fp_reg` takes its value as a 128-bit vector, which the AArch64 calling
// convention passes in `q0`, and stable Rust can't pass vector types through FFI. This shim
// takes a pointer to the value in `x2` instead, loads it into `q0`, and tail-calls the
// framework with `x0` (the vCPU) and `w1` (the register) untouched.
std::arch::global_asm!(
    ".globl _ferro_hv_vcpu_set_simd_fp_reg",
    ".p2align 2",
    "_ferro_hv_vcpu_set_simd_fp_reg:",
    "    ldr q0, [x2]",
    "    b _hv_vcpu_set_simd_fp_reg",
);
