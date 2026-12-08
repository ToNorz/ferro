//! Reads the headers of Windows programs (the PE format) so Ferro can tell what it has
//! been asked to run before handing it to Wine: its CPU architecture, whether it's a
//! windowed or console program, whether it needs .NET, and which graphics API it links.
//!
//! Only headers and the import table are read, never the whole file, so a multi-gigabyte
//! game installer costs a few small reads. Every offset comes from the file, so every read
//! is bounds-checked and a malformed file gives an error rather than a panic.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result, bail};

/// What kind of executable a file is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// A modern Windows program or DLL.
    Pe(PeInfo),
    /// A 16-bit Windows program (the NE format), from Windows 3.x.
    Win16,
    /// An MS-DOS program.
    Dos,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Machine {
    X86,
    X64,
    Arm64,
    Arm,
    Other(u16),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeInfo {
    pub machine: Machine,
    /// Opens windows rather than running in a console.
    pub gui: bool,
    /// A library, not something that can be run.
    pub dll: bool,
    /// Managed (.NET Framework) code.
    pub dotnet: bool,
    /// DLLs the program links against, lowercased.
    pub imports: Vec<String>,
}

/// Limits on what we read from the import table, so a hostile file can't make us loop.
const MAX_IMPORTS: usize = 1024;
const MAX_NAME: usize = 256;
const MAX_SECTIONS: usize = 96;

const IMAGE_FILE_DLL: u16 = 0x2000;
const SUBSYSTEM_WINDOWS_GUI: u16 = 2;
const DIR_IMPORT: usize = 1;
const DIR_CLR: usize = 14;

/// Inspect the file at `path`.
pub fn inspect(path: &Path) -> Result<Kind> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    inspect_reader(&mut BufReader::new(file)).with_context(|| format!("reading {}", path.display()))
}

fn read_at<R: Read + Seek>(r: &mut R, offset: u64, buf: &mut [u8]) -> Result<()> {
    r.seek(SeekFrom::Start(offset))?;
    r.read_exact(buf).context("the file ends too early")?;
    Ok(())
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

struct Section {
    virtual_address: u32,
    size: u32,
    raw_offset: u32,
}

/// File offset of a relative virtual address (where the loader would map it).
fn rva_to_offset(sections: &[Section], rva: u32) -> Option<u64> {
    sections
        .iter()
        .find(|s| rva >= s.virtual_address && rva - s.virtual_address < s.size)
        .map(|s| u64::from(rva - s.virtual_address) + u64::from(s.raw_offset))
}

/// A NUL-terminated ASCII string at `offset`, at most `MAX_NAME` bytes.
fn c_string<R: Read + Seek>(r: &mut R, offset: u64) -> Result<String> {
    r.seek(SeekFrom::Start(offset))?;
    let mut buf = [0u8; MAX_NAME];
    let mut len = 0;
    while len < buf.len() && !buf[..len].contains(&0) {
        match r.read(&mut buf[len..])? {
            0 => break,
            n => len += n,
        }
    }
    let end = buf[..len].iter().position(|&b| b == 0).unwrap_or(len);
    Ok(String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase())
}

pub fn inspect_reader<R: Read + Seek>(r: &mut R) -> Result<Kind> {
    let mut dos = [0u8; 64];
    read_at(r, 0, &mut dos).context("not a Windows program")?;
    if &dos[..2] != b"MZ" {
        bail!("not a Windows program");
    }
    // A DOS program has no new-style header after its stub, or one we can't find.
    let new_header = u64::from(u32_at(&dos, 0x3c));
    let mut sig = [0u8; 4];
    if new_header < 64 || read_at(r, new_header, &mut sig).is_err() {
        return Ok(Kind::Dos);
    }
    if &sig[..2] == b"NE" {
        return Ok(Kind::Win16);
    }
    if sig != *b"PE\0\0" {
        return Ok(Kind::Dos);
    }

    let mut coff = [0u8; 20];
    read_at(r, new_header + 4, &mut coff)?;
    let machine = match u16_at(&coff, 0) {
        0x014c => Machine::X86,
        0x8664 => Machine::X64,
        0xaa64 => Machine::Arm64,
        0x01c0 | 0x01c4 => Machine::Arm,
        other => Machine::Other(other),
    };
    let section_count = usize::from(u16_at(&coff, 2)).min(MAX_SECTIONS);
    let optional_size = usize::from(u16_at(&coff, 16));
    let dll = u16_at(&coff, 18) & IMAGE_FILE_DLL != 0;

    let optional_at = new_header + 24;
    let mut optional = vec![0u8; optional_size];
    read_at(r, optional_at, &mut optional)?;
    if optional.len() < 72 {
        bail!("the program's header is too short");
    }
    // PE32 and PE32+ differ in where the data directories start.
    let (count_at, dirs_at) = match u16_at(&optional, 0) {
        0x10b => (92, 96),
        0x20b => (108, 112),
        magic => bail!("unknown optional header type {magic:#x}"),
    };
    let gui = u16_at(&optional, 68) == SUBSYSTEM_WINDOWS_GUI;
    let dir_count = if optional.len() >= count_at + 4 { u32_at(&optional, count_at) as usize } else { 0 };
    let directory = |index: usize| -> Option<(u32, u32)> {
        let at = dirs_at + index * 8;
        (index < dir_count && optional.len() >= at + 8).then(|| (u32_at(&optional, at), u32_at(&optional, at + 4)))
    };
    let dotnet = directory(DIR_CLR).is_some_and(|(rva, size)| rva != 0 && size != 0);

    let mut sections = Vec::with_capacity(section_count);
    let mut table = vec![0u8; section_count * 40];
    read_at(r, optional_at + optional_size as u64, &mut table)?;
    for s in table.as_chunks::<40>().0 {
        let (virtual_size, raw_size) = (u32_at(s, 8), u32_at(s, 16));
        sections.push(Section {
            virtual_address: u32_at(s, 12),
            size: virtual_size.max(raw_size),
            raw_offset: u32_at(s, 20),
        });
    }

    let mut imports = Vec::new();
    if let Some((rva, _)) = directory(DIR_IMPORT).filter(|(rva, _)| *rva != 0)
        && let Some(start) = rva_to_offset(&sections, rva)
    {
        let mut descriptor = [0u8; 20];
        for i in 0..MAX_IMPORTS as u64 {
            if read_at(r, start + i * 20, &mut descriptor).is_err() || descriptor.iter().all(|&b| b == 0) {
                break;
            }
            if let Some(name_at) = rva_to_offset(&sections, u32_at(&descriptor, 12))
                && let Ok(name) = c_string(r, name_at)
                && !name.is_empty()
                && !imports.contains(&name)
            {
                imports.push(name);
            }
        }
    }

    Ok(Kind::Pe(PeInfo { machine, gui, dll, dotnet, imports }))
}

impl PeInfo {
    fn imports(&self, dll: &str) -> bool {
        self.imports.iter().any(|i| i == dll)
    }

    /// The graphics API the program links against, if it links one directly. Many games
    /// load theirs at run time instead, so `None` doesn't mean it draws nothing.
    pub fn graphics(&self) -> Option<&'static str> {
        [
            ("d3d12.dll", "DirectX 12"),
            ("d3d11.dll", "DirectX 11"),
            ("d3d10_1.dll", "DirectX 10"),
            ("d3d10.dll", "DirectX 10"),
            ("d3d9.dll", "DirectX 9"),
            ("d3d8.dll", "DirectX 8"),
            ("ddraw.dll", "DirectDraw"),
            ("vulkan-1.dll", "Vulkan"),
            ("opengl32.dll", "OpenGL"),
        ]
        .into_iter()
        .find(|(dll, _)| self.imports(dll))
        .map(|(_, api)| api)
    }

    /// Whether DXVK (DirectX 9 to 11 over Vulkan and Metal) can translate its graphics.
    pub fn dxvk_capable(&self) -> bool {
        matches!(self.graphics(), Some("DirectX 9" | "DirectX 10" | "DirectX 11"))
    }
}

impl Kind {
    /// One line for the UI, such as "64-bit · DirectX 11".
    pub fn summary(&self) -> String {
        match self {
            Kind::Win16 => "16-bit Windows program".into(),
            Kind::Dos => "MS-DOS program".into(),
            Kind::Pe(pe) => {
                let mut parts = vec![match pe.machine {
                    Machine::X64 => "64-bit".to_string(),
                    Machine::X86 => "32-bit".to_string(),
                    Machine::Arm64 => "ARM64".to_string(),
                    Machine::Arm => "ARM (32-bit)".to_string(),
                    Machine::Other(m) => format!("machine type {m:#06x}"),
                }];
                if pe.dll {
                    parts.push("DLL".into());
                } else if !pe.gui {
                    parts.push("console".into());
                }
                if pe.dotnet {
                    parts.push(".NET".into());
                }
                parts.extend(pe.graphics().map(String::from));
                parts.join(" · ")
            }
        }
    }

    /// Why Wine on this Mac can't run it, if it can't.
    pub fn problem(&self) -> Option<String> {
        match self {
            Kind::Win16 => Some(
                "It's a 16-bit Windows program. Wine on the Mac can't run those; use a Windows VM or DOSBox instead."
                    .into(),
            ),
            Kind::Dos => Some("It's an MS-DOS program. Run it in DOSBox instead.".into()),
            Kind::Pe(pe) if pe.dll => {
                Some("It's a DLL, a library other programs load, not a program you can run.".into())
            }
            Kind::Pe(pe) => match pe.machine {
                Machine::X86 | Machine::X64 => None,
                Machine::Arm64 | Machine::Arm => Some(
                    "It's built for ARM Windows. Wine on the Mac runs Intel (x86 and x64) programs; \
                     run it in a Windows 11 on ARM VM instead."
                        .into(),
                ),
                Machine::Other(m) => Some(format!("It's built for an unsupported CPU (machine type {m:#06x}).")),
            },
        }
    }

    /// Advice that may help it run, shown alongside a launch.
    pub fn hint(&self) -> Option<&'static str> {
        let Kind::Pe(pe) = self else { return None };
        if pe.dotnet {
            Some("It needs the .NET Framework. If Wine offers to install Wine Mono, accept.")
        } else if pe.graphics() == Some("DirectX 12") {
            Some("DirectX 12 runs best on a Wine build that includes D3DMetal from Apple's Game Porting Toolkit.")
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A minimal PE file: headers, one section holding an import table naming `imports`.
    fn build(machine: u16, plus: bool, characteristics: u16, subsystem: u16, clr: bool, imports: &[&str]) -> Vec<u8> {
        let mut f = vec![0u8; 0x400];
        f[..2].copy_from_slice(b"MZ");
        f[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        f[0x80..0x84].copy_from_slice(b"PE\0\0");
        let coff = 0x84;
        let optional_size: u16 = if plus { 240 } else { 224 };
        f[coff..coff + 2].copy_from_slice(&machine.to_le_bytes());
        f[coff + 2..coff + 4].copy_from_slice(&1u16.to_le_bytes());
        f[coff + 16..coff + 18].copy_from_slice(&optional_size.to_le_bytes());
        f[coff + 18..coff + 20].copy_from_slice(&characteristics.to_le_bytes());
        let opt = coff + 20;
        f[opt..opt + 2].copy_from_slice(&(if plus { 0x20bu16 } else { 0x10b }).to_le_bytes());
        f[opt + 68..opt + 70].copy_from_slice(&subsystem.to_le_bytes());
        let (count_at, dirs_at) = if plus { (108, 112) } else { (92, 96) };
        f[opt + count_at..opt + count_at + 4].copy_from_slice(&16u32.to_le_bytes());
        // One section mapping RVA 0x1000.. to file offset 0x200.
        let sec = opt + optional_size as usize;
        f[sec..sec + 5].copy_from_slice(b".data");
        f[sec + 8..sec + 12].copy_from_slice(&0x200u32.to_le_bytes());
        f[sec + 12..sec + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        f[sec + 16..sec + 20].copy_from_slice(&0x200u32.to_le_bytes());
        f[sec + 20..sec + 24].copy_from_slice(&0x200u32.to_le_bytes());
        let dir = |i: usize| opt + dirs_at + i * 8;
        if !imports.is_empty() {
            f[dir(1)..dir(1) + 4].copy_from_slice(&0x1000u32.to_le_bytes());
            f[dir(1) + 4..dir(1) + 8].copy_from_slice(&(20 * (imports.len() as u32 + 1)).to_le_bytes());
        }
        if clr {
            f[dir(14)..dir(14) + 4].copy_from_slice(&0x1100u32.to_le_bytes());
            f[dir(14) + 4..dir(14) + 8].copy_from_slice(&72u32.to_le_bytes());
        }
        // Descriptors at 0x200, names from 0x300.
        let mut name_at = 0x300;
        for (i, name) in imports.iter().enumerate() {
            let d = 0x200 + i * 20;
            let rva = 0x1000 + (name_at - 0x200) as u32;
            f[d + 12..d + 16].copy_from_slice(&rva.to_le_bytes());
            f[name_at..name_at + name.len()].copy_from_slice(name.as_bytes());
            name_at += name.len() + 1;
        }
        f
    }

    fn inspect_bytes(bytes: Vec<u8>) -> Result<Kind> {
        inspect_reader(&mut Cursor::new(bytes))
    }

    #[test]
    fn reads_a_64_bit_directx_game() {
        let file = build(0x8664, true, 0x22, 2, false, &["KERNEL32.dll", "D3D11.dll", "dxgi.dll"]);
        let kind = inspect_bytes(file).unwrap();
        let Kind::Pe(pe) = &kind else { panic!("not PE: {kind:?}") };
        assert_eq!(pe.machine, Machine::X64);
        assert!(pe.gui && !pe.dll && !pe.dotnet);
        assert_eq!(pe.imports, ["kernel32.dll", "d3d11.dll", "dxgi.dll"]);
        assert_eq!(pe.graphics(), Some("DirectX 11"));
        assert!(pe.dxvk_capable());
        assert_eq!(kind.summary(), "64-bit · DirectX 11");
        assert!(kind.problem().is_none());
    }

    #[test]
    fn reads_32_bit_console_and_dotnet_programs() {
        let kind = inspect_bytes(build(0x14c, false, 0x102, 3, true, &["mscoree.dll"])).unwrap();
        assert_eq!(kind.summary(), "32-bit · console · .NET");
        assert!(kind.problem().is_none());
        assert!(kind.hint().unwrap().contains(".NET"));
    }

    #[test]
    fn flags_what_wine_cannot_run() {
        let arm = inspect_bytes(build(0xaa64, true, 0x22, 2, false, &[])).unwrap();
        assert!(arm.problem().unwrap().contains("ARM"));
        let dll = inspect_bytes(build(0x8664, true, 0x2022, 2, false, &[])).unwrap();
        assert!(dll.problem().unwrap().contains("DLL"));
        assert_eq!(dll.summary(), "64-bit · DLL");

        let mut ne = vec![0u8; 0x100];
        ne[..2].copy_from_slice(b"MZ");
        ne[0x3c] = 0x80;
        ne[0x80..0x82].copy_from_slice(b"NE");
        assert_eq!(inspect_bytes(ne).unwrap(), Kind::Win16);

        let mut dos = vec![0u8; 0x40];
        dos[..2].copy_from_slice(b"MZ");
        assert_eq!(inspect_bytes(dos).unwrap(), Kind::Dos);
    }

    #[test]
    fn rejects_junk_without_panicking() {
        assert!(inspect_bytes(b"#!/bin/sh\necho hi\n".to_vec()).is_err());
        assert!(inspect_bytes(Vec::new()).is_err());
        // Truncate a valid file at every length: errors are fine, panics are not.
        let file = build(0x8664, true, 0x22, 2, true, &["d3d9.dll"]);
        for len in 0..file.len() {
            let _ = inspect_bytes(file[..len].to_vec());
        }
        // An import table pointing outside the file ends the list instead of failing.
        let mut file = build(0x8664, true, 0x22, 2, false, &["d3d9.dll"]);
        file[0x200 + 12..0x200 + 16].copy_from_slice(&0xffff_0000u32.to_le_bytes());
        let Kind::Pe(pe) = inspect_bytes(file).unwrap() else { panic!() };
        assert!(pe.imports.is_empty());
    }
}
