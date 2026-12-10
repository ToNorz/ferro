//! Hypervisor.framework's in-kernel GICv3 and EL2 configuration (macOS 15), looked up at run
//! time.
//!
//! Ferro runs on macOS 14 too, where these functions don't exist; linking them directly
//! would stop the binary loading there. So they're found with `dlsym` in the already
//! loaded framework, and anything that needs them reports that the Mac is too old.

#![allow(non_camel_case_types)]

use std::ffi::{CStr, c_void};
use std::sync::OnceLock;

use super::ffi::{hv_ipa_t, hv_return_t, hv_vcpu_t};
use super::{check, return_name};
use crate::devices::irq::IrqSink;
use crate::hypervisor::KernelGic;
use crate::{Error, Result};

/// OS objects (`hv_vm_config_t`, `hv_gic_config_t`, `hv_gic_state_t`), released with
/// `os_release`.
type os_object = *mut c_void;

/// The macOS 15 functions, if this macOS has them.
pub(super) struct Api {
    pub vm_config_create: unsafe extern "C" fn() -> os_object,
    pub vm_config_get_el2_supported: unsafe extern "C" fn(*mut bool) -> hv_return_t,
    pub vm_config_set_el2_enabled: unsafe extern "C" fn(os_object, bool) -> hv_return_t,
    gic_config_create: unsafe extern "C" fn() -> os_object,
    gic_config_set_distributor_base: unsafe extern "C" fn(os_object, hv_ipa_t) -> hv_return_t,
    gic_config_set_redistributor_base: unsafe extern "C" fn(os_object, hv_ipa_t) -> hv_return_t,
    gic_create: unsafe extern "C" fn(os_object) -> hv_return_t,
    gic_set_spi: unsafe extern "C" fn(u32, bool) -> hv_return_t,
    gic_state_create: unsafe extern "C" fn() -> os_object,
    gic_state_get_size: unsafe extern "C" fn(os_object, *mut usize) -> hv_return_t,
    gic_state_get_data: unsafe extern "C" fn(os_object, *mut c_void) -> hv_return_t,
    gic_set_state: unsafe extern "C" fn(*const c_void, usize) -> hv_return_t,
    gic_get_icc_reg: unsafe extern "C" fn(hv_vcpu_t, u16, *mut u64) -> hv_return_t,
    gic_set_icc_reg: unsafe extern "C" fn(hv_vcpu_t, u16, u64) -> hv_return_t,
}

unsafe extern "C" {
    fn os_release(object: *mut c_void);
}

/// Release an OS object made by one of the `*_create` functions.
pub(super) fn release(object: os_object) {
    if !object.is_null() {
        // SAFETY: `object` is an OS object this module created and owns.
        unsafe { os_release(object) };
    }
}

/// Look up function `name` in the loaded images, as a function pointer of type `F`.
///
/// # Safety
///
/// `F` must be an `extern "C"` function pointer type matching the function's C signature.
unsafe fn function<F: Copy>(name: &CStr) -> Option<F> {
    assert_eq!(size_of::<F>(), size_of::<*mut c_void>(), "not a function pointer type");
    // SAFETY: `dlsym` with RTLD_DEFAULT searches the images already loaded, which include
    // Hypervisor.framework (the crate links it).
    let p = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    // SAFETY: `p` is the function's address, and the caller vouches for its type.
    (!p.is_null()).then(|| unsafe { std::mem::transmute_copy::<*mut c_void, F>(&p) })
}

impl Api {
    /// The functions, or `None` before macOS 15.
    pub(super) fn get() -> Option<&'static Api> {
        static API: OnceLock<Option<Api>> = OnceLock::new();
        API.get_or_init(|| {
            macro_rules! f {
                ($name:literal) => {
                    // SAFETY: each field's type copies the C signature of the framework's
                    // function of that name from Apple's headers.
                    unsafe { function($name)? }
                };
            }
            Some(Api {
                vm_config_create: f!(c"hv_vm_config_create"),
                vm_config_get_el2_supported: f!(c"hv_vm_config_get_el2_supported"),
                vm_config_set_el2_enabled: f!(c"hv_vm_config_set_el2_enabled"),
                gic_config_create: f!(c"hv_gic_config_create"),
                gic_config_set_distributor_base: f!(c"hv_gic_config_set_distributor_base"),
                gic_config_set_redistributor_base: f!(c"hv_gic_config_set_redistributor_base"),
                gic_create: f!(c"hv_gic_create"),
                gic_set_spi: f!(c"hv_gic_set_spi"),
                gic_state_create: f!(c"hv_gic_state_create"),
                gic_state_get_size: f!(c"hv_gic_state_get_size"),
                gic_state_get_data: f!(c"hv_gic_state_get_data"),
                gic_set_state: f!(c"hv_gic_set_state"),
                gic_get_icc_reg: f!(c"hv_gic_get_icc_reg"),
                gic_set_icc_reg: f!(c"hv_gic_set_icc_reg"),
            })
        })
        .as_ref()
    }

    /// The functions, or an error saying the Mac needs macOS 15.
    pub(super) fn require(what: &str) -> Result<&'static Api> {
        Api::get().ok_or_else(|| Error::Config(format!("{what} needs macOS 15 or later")))
    }
}

/// The CPU interface registers saved and restored with the in-kernel GIC
/// (`hv_gic_icc_reg_t`): PMR, BPR0, AP0R0, AP1R0, BPR1, CTLR, SRE, IGRPEN0, IGRPEN1.
/// The running priority (RPR) follows from the rest and isn't written.
pub(super) const ICC_REGS: [u16; 9] = [0xc230, 0xc643, 0xc644, 0xc648, 0xc663, 0xc664, 0xc665, 0xc666, 0xc667];

/// Hypervisor.framework's GICv3, created for this process's VM.
pub(super) struct HvGic {
    api: &'static Api,
}

impl HvGic {
    /// Create it with its distributor and redistributors at these addresses.
    pub(super) fn create(distributor: u64, redistributors: u64) -> Result<HvGic> {
        let api = Api::require("Hypervisor.framework's GIC")?;
        // SAFETY: creating a configuration object has no preconditions.
        let config = unsafe { (api.gic_config_create)() };
        if config.is_null() {
            return Err(Error::Hypervisor { call: "hv_gic_config_create", detail: "no configuration".into() });
        }
        // SAFETY: `config` is a live GIC configuration; the VM exists and has no vCPUs yet.
        let result = unsafe {
            check("hv_gic_config_set_distributor_base", (api.gic_config_set_distributor_base)(config, distributor))
                .and_then(|()| {
                    check(
                        "hv_gic_config_set_redistributor_base",
                        (api.gic_config_set_redistributor_base)(config, redistributors),
                    )
                })
                .and_then(|()| check("hv_gic_create", (api.gic_create)(config)))
        };
        release(config);
        result.map(|()| HvGic { api })
    }

    /// Read vCPU `vcpu`'s CPU interface registers. On its own thread.
    pub(super) fn cpu_regs(&self, vcpu: hv_vcpu_t) -> Result<Vec<(u16, u64)>> {
        ICC_REGS
            .iter()
            .map(|&reg| {
                let mut value = 0;
                // SAFETY: the calling thread owns `vcpu`; `value` is a valid out-pointer.
                check("hv_gic_get_icc_reg", unsafe { (self.api.gic_get_icc_reg)(vcpu, reg, &mut value) })?;
                Ok((reg, value))
            })
            .collect()
    }

    /// Write vCPU `vcpu`'s CPU interface registers. On its own thread.
    pub(super) fn set_cpu_regs(&self, vcpu: hv_vcpu_t, regs: &[(u16, u64)]) -> Result<()> {
        for &(reg, value) in regs.iter().filter(|(reg, _)| ICC_REGS.contains(reg)) {
            // SAFETY: the calling thread owns `vcpu`.
            check("hv_gic_set_icc_reg", unsafe { (self.api.gic_set_icc_reg)(vcpu, reg, value) })?;
        }
        Ok(())
    }
}

impl IrqSink for HvGic {
    fn set_irq_level(&self, intid: u32, level: bool) {
        // SAFETY: setting an SPI's level is VM-wide and allowed from any thread.
        let ret = unsafe { (self.api.gic_set_spi)(intid, level) };
        if ret != 0 {
            log::warn!("hv_gic_set_spi({intid}, {level}) failed: {}", return_name(ret));
        }
    }
}

impl KernelGic for HvGic {
    fn save(&self) -> Result<Vec<u8>> {
        // SAFETY: creating a state object snapshots the GIC; the vCPUs are stopped.
        let state = unsafe { (self.api.gic_state_create)() };
        if state.is_null() {
            return Err(Error::Hypervisor { call: "hv_gic_state_create", detail: "no state".into() });
        }
        let mut size = 0;
        // SAFETY: `state` is live; `size` is a valid out-pointer.
        let result = check("hv_gic_state_get_size", unsafe { (self.api.gic_state_get_size)(state, &mut size) })
            .and_then(|()| {
                let mut data = vec![0u8; size];
                // SAFETY: `data` holds the `size` bytes the state needs.
                check("hv_gic_state_get_data", unsafe {
                    (self.api.gic_state_get_data)(state, data.as_mut_ptr().cast())
                })
                .map(|()| data)
            });
        release(state);
        result
    }

    fn restore(&self, data: &[u8]) -> Result<()> {
        // SAFETY: `data` is a buffer of `data.len()` bytes; every vCPU exists and none runs.
        check("hv_gic_set_state", unsafe { (self.api.gic_set_state)(data.as_ptr().cast(), data.len()) })
    }
}
