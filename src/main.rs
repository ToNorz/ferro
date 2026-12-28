//! Ferro: a virtual machine manager for Apple Silicon Macs, built on Apple's
//! Virtualization.framework with a GPUI interface.
//!
//! Launched with no arguments it opens the app. The app re-runs this binary with
//! internal flags for work that needs its own process and AppKit run loop:
//!
//! - `--run <name> [--recovery] [--fresh] [--headless]` runs one VM in its own window
//! - `--install-macos <name> <ipsw|latest> <cpus> <memory-mib> <disk-bytes>`
//! - `--install-rosetta`
//! - `--run-exe <bottle> <program> [args…]` runs a Windows program in a bottle with Wine

mod bottle;
mod bundle;
mod config;
mod fullscreen;
mod gui;
mod kernel;
mod machine;
mod macos;
mod manager;
mod memory_watch;
mod network;
mod pe;
mod qemu;
mod runner;
mod scroll;
mod update;
mod util;
mod vmm_engine;
mod windows;
mod wine;
mod wine_install;

use anyhow::{Context, Result, anyhow, bail};

use crate::bundle::Bundle;
use crate::config::{GuestOs, VmConfig};
use crate::runner::RunOptions;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        // Finder may pass a `-psn_…` process serial number on older systems.
        None => {
            gui::run();
            Ok(())
        }
        Some(a) if a.starts_with("-psn") => {
            gui::run();
            Ok(())
        }
        Some("--run") => run_vm(&args[1..]),
        Some("--install-macos") => install_macos(&args[1..]),
        Some("--install-rosetta") => install_rosetta(),
        Some("--run-exe") => match &args[1..] {
            [bottle, program, rest @ ..] => wine::run(bottle, program, rest),
            _ => Err(anyhow!("usage: --run-exe <bottle> <program> [args…]")),
        },
        Some("--version") => {
            println!("ferro {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some(other) => Err(anyhow!("unknown argument {other:?}; run ferro without arguments to open the app")),
    };
    if let Err(e) = result {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run_vm(args: &[String]) -> Result<()> {
    let name = args.first().context("--run needs a VM name")?;
    let flag = |f: &str| args.iter().any(|a| a == f);
    let bundle = Bundle::open(name)?;
    runner::run(
        bundle,
        RunOptions { headless: flag("--headless"), recovery: flag("--recovery"), iso: None, fresh: flag("--fresh") },
    )
}

fn install_macos(args: &[String]) -> Result<()> {
    let [name, ipsw, cpus, memory_mib, disk] = args else {
        bail!("usage: --install-macos <name> <ipsw|latest> <cpus> <memory-mib> <disk-bytes>");
    };
    let cfg = VmConfig {
        name: name.clone(),
        os: GuestOs::Macos,
        cpus: cpus.parse()?,
        memory_mib: memory_mib.parse()?,
        mac_address: Some(machine::random_mac()),
        created_at: bundle::now_secs(),
        ..Default::default()
    };
    match macos::create(cfg, ipsw, disk.parse()?) {
        Ok(()) => println!("@done"),
        Err(e) => {
            println!("@error {}", format!("{e:#}").replace('\n', " "));
            std::process::exit(1);
        }
    }
    Ok(())
}

fn install_rosetta() -> Result<()> {
    use objc2_virtualization::VZLinuxRosettaDirectoryShare;
    if machine::rosetta_availability() != "not installed" {
        return Ok(());
    }
    util::wait_main(
        |done| {
            let block = block2::RcBlock::new(move |err| done(util::completion_result(err)));
            unsafe { VZLinuxRosettaDirectoryShare::installRosettaWithCompletionHandler(&block) };
        },
        || {},
    )
}
