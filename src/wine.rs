//! The Wine engine: runs Windows programs directly on the Mac, without a VM.
//!
//! This is how CrossOver works. Wine implements the Windows API on top of macOS, so a
//! Windows program runs as an ordinary Mac process with no emulated PC around it. The
//! program's Intel code is translated to ARM by Rosetta 2, ahead of time and cached, and
//! its DirectX calls are translated to Metal: by Wine's own OpenGL-based renderer, by DXVK
//! over MoltenVK, or by D3DMetal on builds that include Apple's Game Porting Toolkit.
//! Wine itself is decades of C and isn't something to rewrite; Ferro finds or downloads
//! a build of it (see `wine_install.rs`) and drives it, as it drives QEMU.
//!
//! As with VMs, the app never runs programs itself: it launches `ferro --run-exe`, which
//! sets up the bottle's environment and runs Wine. The first of these in a bottle holds
//! the bottle's run lock and stays until every Windows program in it has exited (Wine's
//! `wineserver -w`), so a launcher that starts a game and quits still shows as running.
//! The app stops a bottle with the same signals it sends VMs.

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::bottle::{Bottle, Graphics};
use crate::pe;

fn status(msg: &str) {
    eprintln!("\x1b[2m[ferro]\x1b[0m {msg}");
}

/// A Wine installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runtime {
    /// The `wine` loader.
    pub wine: PathBuf,
    pub wineserver: PathBuf,
    /// Whether it's the copy Ferro downloaded and keeps up to date.
    pub managed: bool,
}

/// Windows programs that come with Wine, which a bottle's Tools can open.
pub const TOOLS: [(&str, &str); 5] = [
    ("winecfg", "Wine Configuration"),
    ("taskmgr", "Task Manager"),
    ("regedit", "Registry Editor"),
    ("cmd", "Command Prompt"),
    ("control", "Control Panel"),
];

/// Wine's own programs Ferro may run by name. Anything else must be a file's full path.
const BUILTINS: [&str; 7] = ["winecfg", "taskmgr", "regedit", "cmd", "control", "wineboot", "uninstaller"];

/// File types Ferro can start, for the file picker's hint and error messages.
pub const RUNNABLE: &str = ".exe, .msi, .bat or .lnk";

/// The Wine builds macOS users install, as `.app` bundles, by name.
const APP_NAMES: [&str; 5] = ["Wine Staging", "Wine Devel", "Wine Stable", "Wine Crossover", "Wine"];

/// Directories that may hold `wine`, in the order they're tried.
fn search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> =
        std::env::var_os("FERRO_WINE_DIR").map(PathBuf::from).filter(|d| d.is_absolute()).into_iter().collect();
    // Ferro's own copy first: it's the one Ferro knows works.
    dirs.extend(crate::wine_install::installed_bin());
    let home = std::env::var_os("HOME").map(PathBuf::from);
    for apps in [Some(PathBuf::from("/Applications")), home.map(|h| h.join("Applications"))].into_iter().flatten() {
        dirs.extend(APP_NAMES.iter().map(|n| apps.join(format!("{n}.app/Contents/Resources/wine/bin"))));
    }
    // Apple's Game Porting Toolkit, installed through an Intel Homebrew.
    dirs.push("/usr/local/opt/game-porting-toolkit/bin".into());
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"].map(PathBuf::from));
    if let Some(path) = std::env::var_os("PATH") {
        // Relative entries such as "." would run whatever is in the working directory.
        dirs.extend(std::env::split_paths(&path).filter(|d| d.is_absolute()));
    }
    dirs
}

/// A Wine installation in `dir`, if it has one. Older builds name the 64-bit loader
/// `wine64` and ship a 32-bit `wine` that current macOS can't run, so `wine64` comes first.
fn runtime_in(dir: &Path) -> Option<Runtime> {
    let wine = ["wine64", "wine"].iter().map(|n| dir.join(n)).find(|p| p.is_file())?;
    let wineserver = dir.join("wineserver");
    if !wineserver.is_file() {
        return None;
    }
    let managed = crate::wine_install::installed_bin().is_some_and(|b| b == dir);
    Some(Runtime { wine, wineserver, managed })
}

/// Find Wine. Cheap enough to call on every refresh: it only looks at the file system.
pub fn find() -> Result<Runtime> {
    search_dirs().iter().find_map(|d| runtime_in(d)).ok_or_else(|| {
        anyhow!("Wine isn't installed. Press Download Wine, or set FERRO_WINE_DIR to the folder holding your wine")
    })
}

impl Runtime {
    /// The installation's root, holding `bin` and `lib`.
    fn root(&self) -> Option<&Path> {
        self.wine.parent()?.parent()
    }

    /// Whether this build carries D3DMetal, Apple's DirectX 11 and 12 to Metal translator.
    pub fn has_d3dmetal(&self) -> bool {
        self.root().is_some_and(|r| r.join("lib/external/D3DMetal.framework").exists())
    }

    /// Whether this build can run DXVK: it needs Wine's Vulkan, which MoltenVK provides.
    pub fn has_vulkan(&self) -> bool {
        self.root()
            .is_some_and(|r| ["lib/libMoltenVK.dylib", "lib64/libMoltenVK.dylib"].iter().any(|p| r.join(p).exists()))
    }

    /// The version Wine reports, like "wine-11.23 (Staging)". Starts a process.
    pub fn version(&self) -> Option<String> {
        if self.managed
            && let Some(v) = crate::wine_install::installed_version()
        {
            return Some(format!("Wine {v}"));
        }
        let out = Command::new(&self.wine).arg("--version").stdin(Stdio::null()).output().ok()?;
        let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (out.status.success() && !v.is_empty()).then(|| v.replacen("wine-", "Wine ", 1))
    }
}

/// Whether Rosetta 2, which runs Wine's Intel code, is installed.
pub fn rosetta_installed() -> bool {
    Path::new("/Library/Apple/usr/libexec/oah/libRosettaRuntime").exists()
}

/// DirectX DLLs DXVK replaces.
const DXVK_DLLS: [&str; 4] = ["d3d9.dll", "d3d10core.dll", "d3d11.dll", "dxgi.dll"];

/// Check that `dir` is a DXVK release: `x64/d3d11.dll` and `x64/dxgi.dll` at least.
pub fn validate_dxvk_dir(dir: &Path) -> Result<()> {
    for dll in ["d3d11.dll", "dxgi.dll"] {
        if !dir.join("x64").join(dll).is_file() {
            bail!("{} doesn't look like a DXVK release: it has no x64/{dll}", dir.display());
        }
    }
    Ok(())
}

/// Copy DXVK's DLLs into the prefix, 64-bit to system32 and 32-bit to syswow64, unless
/// they're already there. Wine loads them instead of its own because of the DLL
/// overrides `environment` sets; without those, Wine's own DLLs win again.
fn install_dxvk(prefix: &Path, dxvk: &Path) -> Result<()> {
    validate_dxvk_dir(dxvk)?;
    let windows = prefix.join("drive_c/windows");
    for (arch, target) in [("x64", "system32"), ("x32", "syswow64")] {
        let target = windows.join(target);
        if !target.is_dir() {
            continue;
        }
        for dll in DXVK_DLLS {
            let src = dxvk.join(arch).join(dll);
            let dst = target.join(dll);
            if !src.is_file() || fs::read(&src).ok() == fs::read(&dst).ok() {
                continue;
            }
            // Copy beside it and rename over, so a failed copy never leaves half a DLL.
            let tmp = target.join(format!("{dll}.ferro.tmp"));
            fs::copy(&src, &tmp).with_context(|| format!("copying {}", src.display()))?;
            fs::rename(&tmp, &dst)?;
        }
    }
    Ok(())
}

/// The environment Wine runs with in a bottle. This is where the speed settings live.
pub fn environment(bottle: &Bottle) -> Vec<(String, String)> {
    let c = &bottle.config;
    let mut env = vec![("WINEPREFIX".to_string(), bottle.prefix().to_string_lossy().into_owned())];
    // Wine's debug logging costs time in every API call that logs. Set FERRO_WINE_DEBUG
    // (to a WINEDEBUG value such as "err+all") to get it back for troubleshooting.
    let debug = std::env::var("FERRO_WINE_DEBUG").unwrap_or_else(|_| "-all".into());
    env.push(("WINEDEBUG".into(), debug));
    // winemenubuilder makes Linux desktop files and file associations: clutter on a Mac.
    let mut overrides = vec!["winemenubuilder.exe=d"];
    if c.graphics == Graphics::Dxvk && c.dxvk_dir.is_some() {
        // Native (DXVK's) first, Wine's builtin if a DLL is missing.
        overrides.push("dxgi,d3d9,d3d10core,d3d11=n,b");
        // DXVK otherwise writes a log beside every program it runs.
        env.push(("DXVK_LOG_LEVEL".into(), "none".into()));
    }
    env.push(("WINEDLLOVERRIDES".into(), overrides.join(";")));
    if c.msync {
        env.push(("WINEMSYNC".into(), "1".into()));
    }
    if c.avx {
        env.push(("ROSETTA_ADVERTISE_AVX".into(), "1".into()));
    }
    if c.metal_hud {
        env.push(("MTL_HUD_ENABLED".into(), "1".into()));
    }
    env
}

/// Variables from Ferro's own environment that would point Wine somewhere else.
const CLEARED_ENV: [&str; 5] = ["WINEARCH", "WINEDLLPATH", "WINELOADER", "WINESERVER", "WINEDEBUG"];

/// What to run in a bottle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A file on the Mac: a program, installer, batch file or Start menu shortcut.
    File(PathBuf),
    /// One of Wine's own programs, by name.
    Builtin(String),
}

impl Target {
    pub fn parse(program: &str) -> Result<Target> {
        let path = Path::new(program);
        if path.is_absolute() {
            if !path.is_file() {
                bail!("{program} not found");
            }
            return Ok(Target::File(path.to_owned()));
        }
        if BUILTINS.contains(&program) {
            return Ok(Target::Builtin(program.to_string()));
        }
        bail!("{program:?} isn't a full path to a program or one of Wine's tools")
    }

    /// The `wine` command line, given what Ferro found in the program's header.
    pub fn wine_args(&self, kind: Option<&pe::Kind>, args: &[String]) -> Result<Vec<String>> {
        let mut out: Vec<String> = Vec::new();
        match self {
            // A console program needs a window to type in, which `start` gives it.
            Target::Builtin(name) if name == "cmd" => out.extend(["start", "/wait", "cmd"].map(String::from)),
            Target::Builtin(name) => out.push(name.clone()),
            Target::File(path) => {
                let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
                let path = path.to_string_lossy().into_owned();
                match ext.as_str() {
                    "exe" | "com" => {
                        let console = matches!(kind, Some(pe::Kind::Pe(pe)) if !pe.gui);
                        if console {
                            out.extend(["start", "/wait", "/unix"].map(String::from));
                        }
                        out.push(path);
                    }
                    "msi" => out.extend(["msiexec".into(), "/i".into(), path]),
                    "bat" | "cmd" => out.extend(["start".into(), "/wait".into(), "cmd".into(), "/c".into(), path]),
                    "lnk" => out.extend(["start".into(), "/wait".into(), "/unix".into(), path]),
                    _ => bail!("Ferro can run {RUNNABLE} files with Wine, not .{ext} files"),
                }
            }
        }
        out.extend(args.iter().cloned());
        Ok(out)
    }

    /// The folder the program starts in: its own, as when it's opened in Explorer, since
    /// many programs load files from beside themselves.
    fn working_dir(&self) -> Option<PathBuf> {
        match self {
            Target::File(p) => p.parent().map(Path::to_owned),
            Target::Builtin(_) => None,
        }
    }
}

/// Check a program before running it: an error if Wine can't run it at all.
pub fn preflight(target: &Target) -> Result<Option<pe::Kind>> {
    let Target::File(path) = target else { return Ok(None) };
    let is_exe = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe") || e.eq_ignore_ascii_case("com"));
    if !is_exe {
        return Ok(None);
    }
    let kind = pe::inspect(path)?;
    if let Some(problem) = kind.problem() {
        bail!("{problem}");
    }
    Ok(Some(kind))
}

fn wine_command(runtime: &Runtime, program: &Path, bottle: &Bottle) -> Command {
    let mut cmd = Command::new(program);
    for var in CLEARED_ENV {
        cmd.env_remove(var);
    }
    cmd.envs(environment(bottle)).stdin(Stdio::null());
    // Wine looks for wineserver beside itself, but a symlinked `wine` (Homebrew's) may not
    // be beside it.
    cmd.env("WINESERVER", &runtime.wineserver);
    cmd
}

/// Run a Wine helper to completion.
fn wine_wait(runtime: &Runtime, bottle: &Bottle, args: &[&str]) -> Result<()> {
    let status = wine_command(runtime, &runtime.wine, bottle)
        .args(args)
        .status()
        .with_context(|| format!("running {}", runtime.wine.display()))?;
    if !status.success() {
        bail!("wine {} failed ({status})", args.join(" "));
    }
    Ok(())
}

/// Signals the bottle's owner turns into Wine commands.
struct Control {
    runtime: Runtime,
    bottle: Bottle,
    /// Set by any request to stop, so the exit it causes isn't reported as a failure.
    stop_requested: AtomicBool,
}

impl Control {
    /// End the Windows session: programs are asked to close (and can ask to save), then
    /// whatever is left is ended. A second request kills everything at once.
    fn shutdown(&self) {
        if self.stop_requested.swap(true, Ordering::SeqCst) {
            return self.force_stop();
        }
        status("asking the bottle's programs to quit (repeat to force)");
        if let Err(e) = wine_wait(&self.runtime, &self.bottle, &["wineboot", "--end-session", "--shutdown"]) {
            status(&format!("couldn't end the session: {e:#}"));
        }
    }

    fn force_stop(&self) {
        self.stop_requested.store(true, Ordering::SeqCst);
        status("stopping every program in the bottle");
        let _ = wine_command(&self.runtime, &self.runtime.wineserver, &self.bottle).arg("-k").status();
    }
}

fn start_signal_thread(control: Arc<Control>) -> Result<()> {
    use signal_hook::consts::{SIGINT, SIGTERM, SIGUSR1, SIGUSR2};
    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGUSR1, SIGUSR2])?;
    std::thread::spawn(move || {
        for sig in signals.forever() {
            let control = control.clone();
            std::thread::spawn(move || match sig {
                SIGINT | SIGTERM => control.shutdown(),
                SIGUSR2 => control.force_stop(),
                SIGUSR1 => status("Windows programs can't be suspended; quit them instead"),
                _ => {}
            });
        }
    });
    Ok(())
}

/// A non-zero exit this soon after starting means Wine couldn't start the program. Later
/// ones are the program's own business: plenty of games and installers exit with a code.
const QUICK_FAILURE: Duration = Duration::from_secs(3);

/// Run a program in a bottle until it, and anything else it started there, has exited.
/// This is `ferro --run-exe`.
pub fn run(name: &str, program: &str, args: &[String]) -> Result<()> {
    let bottle = Bottle::open(name)?;
    let target = Target::parse(program)?;
    let kind = preflight(&target)?;
    let wine_args = target.wine_args(kind.as_ref(), args)?;
    let runtime = find()?;

    // The first launch in a bottle owns it until it's empty again; later ones just run.
    let lock = bottle.try_lock()?;
    let owner = lock.is_some();
    let control = Arc::new(Control { runtime, bottle, stop_requested: AtomicBool::new(false) });
    let (runtime, bottle) = (&control.runtime, &control.bottle);
    if owner {
        // Before anything slow, so a stop during first-time setup reaches Wine too.
        start_signal_thread(control.clone())?;
        if !rosetta_installed() {
            status(
                "Rosetta 2 isn't installed; macOS will offer to install it, or run: softwareupdate --install-rosetta",
            );
        }
        if !bottle.is_initialized() {
            status(&format!("setting up the Windows environment in {name}; this takes a minute the first time"));
            wine_wait(runtime, bottle, &["wineboot", "--init"])?;
        }
        if bottle.config.graphics == Graphics::Dxvk
            && let Some(dxvk) = &bottle.config.dxvk_dir
        {
            install_dxvk(&bottle.prefix(), dxvk).context("installing DXVK into the bottle")?;
        }
    }

    if control.stop_requested.load(Ordering::SeqCst) {
        status("stopped before the program started");
        return Ok(());
    }
    status(&format!("running {} in {name} with {}", program, runtime.wine.display()));
    let started = Instant::now();
    let mut cmd = wine_command(runtime, &runtime.wine, bottle);
    if let Some(dir) = target.working_dir() {
        cmd.current_dir(dir);
    }
    let mut child: Child =
        cmd.args(&wine_args).spawn().with_context(|| format!("launching {}", runtime.wine.display()))?;

    let exit = child.wait()?;
    let quick = started.elapsed() < QUICK_FAILURE;

    if owner {
        // Launchers and installers often start the real program and exit. Stay until the
        // bottle's wineserver exits, which it does once no Windows program is left.
        status("waiting for the bottle's other programs to exit");
        let _ = wine_command(runtime, &runtime.wineserver, bottle).arg("-w").status();
    }
    drop(lock);
    match exit.code() {
        Some(0) | None => Ok(()),
        Some(code) if quick && !control.stop_requested.load(Ordering::SeqCst) => {
            bail!("Wine couldn't start {program} (exit status {code})")
        }
        Some(code) => {
            status(&format!("{program} exited with status {code}"));
            Ok(())
        }
    }
}

/// Start `program` in a bottle from the app, in its own `ferro --run-exe` process. Also
/// returns what Ferro found in the program's header, for advice to show.
pub fn launch(name: &str, program: &str) -> Result<(Child, Option<pe::Kind>)> {
    let bottle = Bottle::open(name)?;
    let target = Target::parse(program)?;
    let kind = preflight(&target)?;
    // Refuse file types Wine can't start here, where the app can say so.
    target.wine_args(kind.as_ref(), &[])?;
    find()?;
    // A launch into a running bottle adds to its log rather than replacing it.
    let running = bottle.running_pid().is_some();
    let log =
        fs::OpenOptions::new().create(true).write(true).append(running).truncate(!running).open(bottle.log_path())?;
    Command::new(std::env::current_exe()?)
        .args(["--run-exe", name, program])
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        // Keep Windows programs running even if the app quits, like VMs.
        .process_group(0)
        .spawn()
        .context("launching Wine")
        .map(|child| (child, kind))
}

/// Ask every program in a bottle to quit (a second request forces them), or with
/// `force`, stop them at once.
pub fn stop(name: &str, force: bool) -> Result<()> {
    let bottle = Bottle::open(name)?;
    let pid = bottle.running_pid().ok_or_else(|| anyhow!("nothing is running in {name}"))?;
    let sig = if force { libc::SIGUSR2 } else { libc::SIGTERM };
    if unsafe { libc::kill(pid, sig) } != 0 {
        bail!("couldn't signal pid {pid}: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bottle::BottleConfig;

    fn bottle(config: BottleConfig) -> Bottle {
        Bottle { path: "/b/games.ferrobottle".into(), config }
    }

    fn get<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    #[test]
    fn environment_follows_settings() {
        let env = environment(&bottle(BottleConfig { msync: false, ..Default::default() }));
        assert_eq!(get(&env, "WINEPREFIX"), Some("/b/games.ferrobottle/prefix"));
        assert_eq!(get(&env, "WINEDLLOVERRIDES"), Some("winemenubuilder.exe=d"));
        assert!(get(&env, "WINEMSYNC").is_none() && get(&env, "ROSETTA_ADVERTISE_AVX").is_none());

        let fast = BottleConfig {
            graphics: Graphics::Dxvk,
            dxvk_dir: Some("/dxvk".into()),
            avx: true,
            metal_hud: true,
            ..Default::default()
        };
        let env = environment(&bottle(fast));
        assert_eq!(get(&env, "WINEDLLOVERRIDES"), Some("winemenubuilder.exe=d;dxgi,d3d9,d3d10core,d3d11=n,b"));
        assert_eq!(get(&env, "WINEMSYNC"), Some("1"));
        assert_eq!(get(&env, "ROSETTA_ADVERTISE_AVX"), Some("1"));
        assert_eq!(get(&env, "MTL_HUD_ENABLED"), Some("1"));

        // DXVK without its files would override DirectX with nothing.
        let env = environment(&bottle(BottleConfig { graphics: Graphics::Dxvk, ..Default::default() }));
        assert_eq!(get(&env, "WINEDLLOVERRIDES"), Some("winemenubuilder.exe=d"));
    }

    #[test]
    fn command_lines_by_file_type() {
        let file = |p: &str| Target::File(p.into());
        let exe = |gui: bool| {
            pe::Kind::Pe(pe::PeInfo { machine: pe::Machine::X64, gui, dll: false, dotnet: false, imports: vec![] })
        };
        let (gui, console) = (exe(true), exe(false));
        let args = vec!["-windowed".to_string()];
        assert_eq!(file("/g/Game.EXE").wine_args(Some(&gui), &args).unwrap(), ["/g/Game.EXE", "-windowed"]);
        assert_eq!(
            file("/g/tool.exe").wine_args(Some(&console), &[]).unwrap(),
            ["start", "/wait", "/unix", "/g/tool.exe"]
        );
        assert_eq!(file("/d/App.msi").wine_args(None, &[]).unwrap(), ["msiexec", "/i", "/d/App.msi"]);
        assert_eq!(file("/d/run.bat").wine_args(None, &[]).unwrap(), ["start", "/wait", "cmd", "/c", "/d/run.bat"]);
        assert_eq!(file("/s/App.lnk").wine_args(None, &[]).unwrap(), ["start", "/wait", "/unix", "/s/App.lnk"]);
        assert!(file("/d/image.png").wine_args(None, &[]).is_err());
        assert_eq!(Target::Builtin("winecfg".into()).wine_args(None, &[]).unwrap(), ["winecfg"]);
        assert_eq!(Target::Builtin("cmd".into()).wine_args(None, &[]).unwrap(), ["start", "/wait", "cmd"]);
        assert_eq!(file("/g/Game.exe").working_dir(), Some(PathBuf::from("/g")));
    }

    #[test]
    fn only_full_paths_and_wine_tools_run() {
        assert_eq!(Target::parse("winecfg").unwrap(), Target::Builtin("winecfg".into()));
        assert!(Target::parse("notepad.exe").is_err());
        assert!(Target::parse("../evil.exe").is_err());
        assert!(Target::parse("/definitely/not/here.exe").is_err());
        let exe = std::env::current_exe().unwrap();
        assert_eq!(Target::parse(exe.to_str().unwrap()).unwrap(), Target::File(exe));
    }

    #[test]
    fn finds_wine_in_a_directory() {
        let dir = std::env::temp_dir().join(format!("ferro-wine-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert!(runtime_in(&dir).is_none());
        fs::write(dir.join("wine"), "").unwrap();
        assert!(runtime_in(&dir).is_none(), "wine without wineserver is incomplete");
        fs::write(dir.join("wineserver"), "").unwrap();
        assert_eq!(runtime_in(&dir).unwrap().wine, dir.join("wine"));
        fs::write(dir.join("wine64"), "").unwrap();
        let rt = runtime_in(&dir).unwrap();
        assert_eq!(rt.wine, dir.join("wine64"));
        assert!(!rt.managed && !rt.has_d3dmetal());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dxvk_files_go_into_the_prefix() {
        let root = std::env::temp_dir().join(format!("ferro-dxvk-{}", std::process::id()));
        let (dxvk, prefix) = (root.join("dxvk"), root.join("prefix"));
        for d in ["x64", "x32"] {
            fs::create_dir_all(dxvk.join(d)).unwrap();
            for dll in DXVK_DLLS {
                fs::write(dxvk.join(d).join(dll), format!("dxvk {d} {dll}")).unwrap();
            }
        }
        let system32 = prefix.join("drive_c/windows/system32");
        fs::create_dir_all(&system32).unwrap();
        fs::write(system32.join("d3d11.dll"), "wine's placeholder").unwrap();
        assert!(validate_dxvk_dir(&prefix).is_err());

        install_dxvk(&prefix, &dxvk).unwrap();
        assert_eq!(fs::read_to_string(system32.join("d3d11.dll")).unwrap(), "dxvk x64 d3d11.dll");
        assert_eq!(fs::read_to_string(system32.join("dxgi.dll")).unwrap(), "dxvk x64 dxgi.dll");
        // A prefix without syswow64 just gets the 64-bit DLLs.
        assert!(!prefix.join("drive_c/windows/syswow64").exists());
        let _ = fs::remove_dir_all(&root);
    }
}
