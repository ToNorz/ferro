//! Run on Apple Silicon with `cargo test -p ferro-vmm --test ram_accounting -- --ignored --nocapture`.
//! Keep this in its own process so other tests can't affect the footprint measurements.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use ferro_vmm::hypervisor::hvf::Hvf;
use ferro_vmm::hypervisor::{Hypervisor, Reg, Vcpu};
use ferro_vmm::memory::{GuestMemory, page_size};

const MIB: u64 = 1 << 20;

fn footprint() -> u64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage_info_v0>::uninit();
    // SAFETY: the output buffer matches the requested version and is read only on success.
    unsafe {
        assert_eq!(libc::proc_pid_rusage(libc::getpid(), libc::RUSAGE_INFO_V0, usage.as_mut_ptr().cast()), 0);
        usage.assume_init().ri_phys_footprint
    }
}

#[test]
#[ignore = "needs a Mac with Hypervisor.framework available to the test process"]
fn guest_writes_to_host_populated_pages_are_counted_once() -> ferro_vmm::Result<()> {
    let hv = Hvf::new()?;
    let page = page_size();
    let size = 64 * MIB;
    let mem = GuestMemory::new(0x4000_0000, page + size)?;
    // The first page contains a loop that writes one word per host page.
    let code = [
        0xb900_0002, // str w2, [x0]
        0x8b03_0000, // add x0, x0, x3
        0xeb01_001f, // cmp x0, x1
        0x54ff_ffa3, // b.lo loop
        0xd400_0002, // hvc #0
    ];
    for (i, word) in code.into_iter().enumerate() {
        mem.write_u32(mem.base() + i as u64 * 4, word)?;
    }
    hv.map_ram(&mem)?;
    let mut cpu = hv.create_vcpu(0)?;
    cpu.set_reg(Reg::Cpsr, 0x3c5)?;
    cpu.set_reg(Reg::Pc, mem.base())?;
    cpu.set_reg(Reg::X(0), mem.base() + page)?;
    cpu.set_reg(Reg::X(1), mem.end())?;
    cpu.set_reg(Reg::X(2), 42)?;
    cpu.set_reg(Reg::X(3), page)?;
    let pages = (mem.base() + page..mem.end()).step_by(page as usize);
    let start = footprint();
    for addr in pages.clone() {
        mem.write_u32(addr, 1)?;
    }
    let host = footprint();
    cpu.run()?;
    let both = footprint();
    drop(cpu);
    hv.unmap_ram(&mem)?;
    for addr in pages {
        assert_eq!(mem.read_u32(addr)?, 42);
    }
    drop(mem);
    let released = footprint();
    eprintln!("footprint in bytes: initial {start}, host {host}, host + guest {both}, released {released}");
    // Allow for page tables and other small allocations by the framework.
    let tolerance = 8 * MIB;
    assert!(both.abs_diff(start + size) < tolerance, "expected one charge for 64 MiB of guest RAM");
    assert!(released < start + tolerance, "guest RAM stayed charged after deallocation");
    Ok(())
}
