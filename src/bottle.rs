//! Bottles: separate Windows environments for running Windows programs on the Mac
//! through Wine, without a VM.
//!
//! A bottle is a directory (`<name>.ferrobottle`) holding its settings (`bottle.json`),
//! a Wine prefix (`prefix/`, Wine's C: drive and registry), and the log of what ran in
//! it. Programs installed into one bottle can't see or break another's, so each app (or
//! family of apps) can have the Windows setup it needs, as in CrossOver.

use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::bundle::{self, RunLock};

pub const BOTTLE_EXT: &str = "ferrobottle";
pub const BOTTLE_CONFIG_VERSION: u32 = 1;

/// How DirectX graphics reach the Mac's GPU.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Graphics {
    /// What the Wine build provides: its own DirectX to OpenGL translation, or D3DMetal
    /// (DirectX 11 and 12 to Metal) on builds made with Apple's Game Porting Toolkit.
    #[default]
    Auto,
    /// DXVK: DirectX 9 to 11 to Vulkan, which MoltenVK runs on Metal. Usually the fastest
    /// for games of that era.
    Dxvk,
}

/// A program kept in a bottle's list so it can be started with one click.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Program {
    pub name: String,
    pub path: PathBuf,
    /// What Ferro found in its header, such as "64-bit · DirectX 11".
    #[serde(default)]
    pub summary: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct BottleConfig {
    pub version: u32,
    pub name: String,
    pub graphics: Graphics,
    /// A DXVK release folder, with `x64` and `x32` folders inside. Used with `Graphics::Dxvk`.
    pub dxvk_dir: Option<PathBuf>,
    /// Wine's Mach-semaphore thread synchronization, on builds that have it.
    pub msync: bool,
    /// Have Rosetta report AVX and AVX2, which some recent games require.
    pub avx: bool,
    /// Apple's Metal performance overlay: frame rate and GPU time.
    pub metal_hud: bool,
    pub programs: Vec<Program>,
    pub created_at: u64,
}

impl Default for BottleConfig {
    fn default() -> Self {
        BottleConfig {
            version: BOTTLE_CONFIG_VERSION,
            name: String::new(),
            graphics: Graphics::Auto,
            dxvk_dir: None,
            // Builds without MSync ignore it, so it costs nothing to leave on.
            msync: true,
            avx: false,
            metal_hud: false,
            programs: Vec::new(),
            created_at: 0,
        }
    }
}

/// A program a Windows installer put in the Start menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shortcut {
    pub name: String,
    /// The `.lnk` file. Wine's `start` follows it to the program.
    pub path: PathBuf,
}

pub struct Bottle {
    pub path: PathBuf,
    pub config: BottleConfig,
}

/// Where bottles live: beside the VMs folder, or in `$FERRO_HOME/Bottles`.
pub fn bottles_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("FERRO_HOME") {
        return PathBuf::from(dir).join("Bottles");
    }
    let home = std::env::var_os("HOME").expect("HOME is not set");
    PathBuf::from(home).join("Library/Application Support/Ferro/Bottles")
}

impl Bottle {
    pub fn path_for(name: &str) -> PathBuf {
        bottles_dir().join(format!("{name}.{BOTTLE_EXT}"))
    }

    pub fn exists(name: &str) -> bool {
        Self::path_for(name).join("bottle.json").exists()
    }

    pub fn open(name: &str) -> Result<Bottle> {
        bundle::validate_name(name)?;
        let path = Self::path_for(name);
        if !path.exists() {
            bail!("no bottle named {name:?} (looked in {})", bottles_dir().display());
        }
        Self::open_path(&path)
    }

    fn open_path(path: &Path) -> Result<Bottle> {
        let cfg_path = path.join("bottle.json");
        let data = fs::read_to_string(&cfg_path).with_context(|| format!("reading {}", cfg_path.display()))?;
        let config: BottleConfig =
            serde_json::from_str(&data).with_context(|| format!("parsing {}", cfg_path.display()))?;
        if config.version > BOTTLE_CONFIG_VERSION {
            bail!("{} was written by a newer version of ferro", cfg_path.display());
        }
        Ok(Bottle { path: path.to_owned(), config })
    }

    /// Create the bottle's directory and settings. Wine fills in the prefix the first
    /// time something runs in it.
    pub fn create(config: BottleConfig) -> Result<Bottle> {
        bundle::validate_name(&config.name)?;
        let path = Self::path_for(&config.name);
        if path.exists() {
            bail!("a bottle named {:?} already exists", config.name);
        }
        // Private: the prefix holds whatever the Windows programs store, saved passwords included.
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)
            .with_context(|| format!("creating {}", path.display()))?;
        let bottle = Bottle { path, config };
        bottle.save()?;
        Ok(bottle)
    }

    pub fn list() -> Result<Vec<Bottle>> {
        let dir = bottles_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == BOTTLE_EXT) {
                match Self::open_path(&path) {
                    Ok(b) => out.push(b),
                    Err(e) => eprintln!("warning: skipping {}: {e:#}", path.display()),
                }
            }
        }
        out.sort_by(|a, b| a.config.name.cmp(&b.config.name));
        Ok(out)
    }

    pub fn save(&self) -> Result<()> {
        let tmp = self.path.join("bottle.json.tmp");
        let data = serde_json::to_string_pretty(&self.config)?;
        fs::write(&tmp, data + "\n")?;
        fs::rename(&tmp, self.path.join("bottle.json"))?;
        Ok(())
    }

    pub fn name(&self) -> &str {
        &self.config.name
    }

    /// The Wine prefix (`WINEPREFIX`).
    pub fn prefix(&self) -> PathBuf {
        self.path.join("prefix")
    }

    pub fn drive_c(&self) -> PathBuf {
        self.prefix().join("drive_c")
    }

    pub fn log_path(&self) -> PathBuf {
        self.path.join("run.log")
    }

    fn lock_path(&self) -> PathBuf {
        self.path.join("run.lock")
    }

    /// Whether Wine has set up the prefix yet.
    pub fn is_initialized(&self) -> bool {
        self.prefix().join("system.reg").exists()
    }

    /// PID of the `ferro --run-exe` process that owns the bottle's running programs.
    pub fn running_pid(&self) -> Option<i32> {
        bundle::lock_holder(&self.lock_path())
    }

    /// Become the process that owns the bottle's running programs, or `None` if another
    /// process already is.
    pub fn try_lock(&self) -> Result<Option<RunLock>> {
        bundle::try_lock(&self.lock_path())
    }

    pub fn ensure_stopped(&self) -> Result<()> {
        if let Some(pid) = self.running_pid() {
            bail!("programs are running in {:?} (pid {pid}); stop them first", self.name());
        }
        Ok(())
    }

    /// Programs installers added to the Start menu, by name. Uninstallers are left out.
    pub fn shortcuts(&self) -> Vec<Shortcut> {
        const START_MENU: &str = "Microsoft/Windows/Start Menu/Programs";
        let drive_c = self.drive_c();
        let mut roots = vec![drive_c.join("ProgramData").join(START_MENU)];
        if let Ok(users) = fs::read_dir(drive_c.join("users")) {
            for user in users.filter_map(|e| e.ok()) {
                roots.push(user.path().join("AppData/Roaming").join(START_MENU));
            }
        }
        let mut out: Vec<Shortcut> = Vec::new();
        for root in roots {
            collect_shortcuts(&root, 0, &mut out);
        }
        out.sort_by_key(|s| s.name.to_lowercase());
        // The same program is often in both the all-users and the user's Start menu.
        out.dedup_by(|a, b| a.name.eq_ignore_ascii_case(&b.name));
        out
    }
}

/// Collect `.lnk` files under `dir`. Symlinks aren't followed: Wine links some of a
/// prefix's folders to the Mac's own (Desktop, Documents and so on).
fn collect_shortcuts(dir: &Path, depth: usize, out: &mut Vec<Shortcut>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.filter_map(|e| e.ok()) {
        let Ok(kind) = entry.file_type() else { continue };
        let path = entry.path();
        if kind.is_dir() && depth < 4 {
            collect_shortcuts(&path, depth + 1, out);
        } else if kind.is_file() && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk")) {
            let name = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            if !name.is_empty() && !name.to_lowercase().contains("uninstall") {
                out.push(Shortcut { name, path });
            }
        }
    }
}

/// A name for a new bottle that doesn't collide with existing ones.
pub fn unique_name(base: &str) -> String {
    if !Bottle::exists(base) {
        return base.to_string();
    }
    (2..).map(|i| format!("{base}-{i}")).find(|n| !Bottle::exists(n)).unwrap()
}

/// A bottle name from a program's file name: "Setup_MyGame-1.2.exe" gives "MyGame-1.2".
pub fn name_for_program(path: &Path) -> String {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mut name: String =
        stem.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '-' }).collect();
    for noise in ["setup_", "setup-", "install_", "install-", "_setup", "-setup", "_installer", "-installer"] {
        if let Some(i) = name.to_lowercase().find(noise) {
            name.replace_range(i..i + noise.len(), "");
        }
    }
    let name: String = name.trim_matches(|c| matches!(c, '-' | '_' | '.')).chars().take(48).collect();
    if name.is_empty() || name.eq_ignore_ascii_case("setup") { "windows-apps".into() } else { name }
}

/// Delete a bottle and everything installed in it.
pub fn delete(name: &str) -> Result<()> {
    let b = Bottle::open(name)?;
    b.ensure_stopped()?;
    // remove_dir_all removes symlinks rather than following them, so the links Wine makes
    // from the prefix to the Mac's Desktop, Documents and / are removed, not their contents.
    fs::remove_dir_all(&b.path).with_context(|| format!("deleting {}", b.path.display()))
}

/// Load, modify and save a bottle's settings.
pub fn edit(name: &str, f: impl FnOnce(&mut BottleConfig)) -> Result<()> {
    let mut b = Bottle::open(name)?;
    f(&mut b.config);
    b.save()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_programs() {
        assert_eq!(name_for_program(Path::new("/x/Setup_MyGame-1.2.exe")), "MyGame-1.2");
        assert_eq!(name_for_program(Path::new("/x/Notepad++ Installer.exe")), "Notepad");
        assert_eq!(name_for_program(Path::new("/x/steam-setup.exe")), "steam");
        assert_eq!(name_for_program(Path::new("/x/setup.exe")), "windows-apps");
        assert_eq!(name_for_program(Path::new("/x/éé.msi")), "windows-apps");
        assert!(bundle::validate_name(&name_for_program(Path::new("/x/A really long name, with commas.exe"))).is_ok());
    }

    #[test]
    fn old_and_partial_configs_get_defaults() {
        let cfg: BottleConfig = serde_json::from_str(r#"{"name":"games"}"#).unwrap();
        assert_eq!(cfg.graphics, Graphics::Auto);
        assert!(cfg.msync && !cfg.avx && cfg.programs.is_empty());
        let json = serde_json::to_string(&BottleConfig { graphics: Graphics::Dxvk, ..cfg }).unwrap();
        assert!(json.contains(r#""graphics":"dxvk""#));
    }

    /// Bottles live under `FERRO_HOME`, which the manager tests also set: use one value.
    fn test_home() -> PathBuf {
        let home = std::env::temp_dir().join(format!("ferro-test-{}", std::process::id()));
        // SAFETY: every test that sets FERRO_HOME sets it to this same value.
        unsafe { std::env::set_var("FERRO_HOME", &home) };
        home
    }

    #[test]
    fn finds_start_menu_shortcuts_and_deletes_safely() {
        test_home();
        let b = Bottle::create(BottleConfig { name: "shortcuts".into(), ..Default::default() }).unwrap();
        assert!(Bottle::create(BottleConfig { name: "shortcuts".into(), ..Default::default() }).is_err());

        let all_users = b.drive_c().join("ProgramData/Microsoft/Windows/Start Menu/Programs/Game Co");
        let user = b.drive_c().join("users/me/AppData/Roaming/Microsoft/Windows/Start Menu/Programs");
        fs::create_dir_all(&all_users).unwrap();
        fs::create_dir_all(&user).unwrap();
        for f in ["Game.lnk", "Uninstall Game.lnk", "readme.txt"] {
            fs::write(all_users.join(f), "").unwrap();
        }
        fs::write(user.join("game.lnk"), "").unwrap();
        fs::write(user.join("Editor.LNK"), "").unwrap();

        // A folder outside the bottle, linked from inside it the way Wine links Documents.
        let outside = std::env::temp_dir().join(format!("ferro-outside-{}", std::process::id()));
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.lnk"), "").unwrap();
        std::os::unix::fs::symlink(&outside, user.join("Linked")).unwrap();

        let names: Vec<String> = b.shortcuts().into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["Editor", "Game"]);

        delete("shortcuts").unwrap();
        assert!(!b.path.exists());
        assert!(outside.join("keep.lnk").exists(), "deleting a bottle must not follow its symlinks");
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn lock_marks_the_bottle_running() {
        test_home();
        let b = Bottle::create(BottleConfig { name: "locking".into(), ..Default::default() }).unwrap();
        assert!(b.running_pid().is_none());
        let guard = b.try_lock().unwrap().expect("first lock succeeds");
        assert_eq!(b.running_pid(), Some(std::process::id() as i32));
        assert!(b.ensure_stopped().is_err());
        assert!(delete("locking").is_err());
        drop(guard);
        assert!(b.running_pid().is_none());
        delete("locking").unwrap();
    }
}
