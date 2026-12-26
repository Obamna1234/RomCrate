//! Import & sort: take any messy folder of games and put each game into
//! `<ROMs>/<console>/`, working out the console from the file's *contents*
//! first (cartridge headers, disc signatures), then its file type, then the
//! folder it was in, then the official game lists.
//!
//! Two phases, so nothing is touched until the user has seen the preview:
//! * [`plan`] only reads files and returns an [`ImportPlan`].
//! * [`execute`] copies (default) or moves the files, verifying every copy
//!   with a CRC32 read-back before it counts as done. Existing files are never
//!   overwritten.

use crate::identify::{self, Identifier};
use crate::paths::{join_safe, safe_component};
use crate::systems::{self, System};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Folder used for PC game discs (not a console; kept as-is for GameNative etc.).
pub const PC_ID: &str = "pc";
const PC_NAME: &str = "PC (Windows) discs";
/// Extra room kept free after importing.
const SPACE_MARGIN: u64 = 256 * 1024 * 1024;
const MAX_ITEMS: usize = 200_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Copy into the ROMs folder; the originals stay where they are.
    #[default]
    Copy,
    /// Move into the ROMs folder (a verified copy is made first when the
    /// destination is on another drive; the original is removed only after).
    Move,
}

#[derive(Debug, Clone, Default)]
pub struct ImportOptions {
    pub mode: Mode,
    /// Rename single-file games to their official name when identified by contents.
    pub rename: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Confidence {
    /// Read from inside the file (header, disc signature, serial).
    Sure,
    /// File type, folder name or an exact name in the official list.
    Likely,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case", tag = "kind", content = "detail")]
pub enum ItemState {
    Ready,
    /// The same file is already in the ROMs folder.
    AlreadyThere,
    /// A different file with the same name is already there; left alone.
    Conflict(String),
    /// Couldn't tell which console; needs the user to choose.
    NeedsSystem,
    /// Not imported (e.g. a BIOS file or an incomplete disc set).
    Skipped(String),
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportItem {
    pub id: usize,
    /// Name shown to the user (main file).
    pub name: String,
    /// Main file followed by its companion files (tracks, discs).
    pub files: Vec<PathBuf>,
    pub size: u64,
    pub system: Option<String>,
    pub system_name: Option<String>,
    pub confidence: Confidence,
    /// Why we think it's that console, in plain words.
    pub reason: String,
    /// File name the main file will get in the ROMs folder.
    pub dest_name: String,
    /// Folder it will go into (inside the ROMs folder).
    pub dest_folder: Option<String>,
    pub state: ItemState,
    pub warnings: Vec<String>,
    /// A zipped disc game: these files are unzipped into the library (the
    /// zip, `files[0]`, is kept). Main file first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unzip: Vec<crate::archive::ZipEntry>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemTotal {
    pub id: String,
    pub name: String,
    pub folder: String,
    pub games: usize,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportPlan {
    pub dest: PathBuf,
    pub mode: Mode,
    pub items: Vec<ImportItem>,
    pub systems: Vec<SystemTotal>,
    /// Bytes that will be written to the destination drive.
    pub needed_bytes: u64,
    pub free_bytes: Option<u64>,
    pub enough_space: bool,
    /// Files that were looked at but aren't games (text, images, installers…).
    pub ignored_files: usize,
    pub notes: Vec<String>,
}

// ---------------------------------------------------------------- detection

#[derive(Debug, Clone)]
struct Guess {
    system: &'static str,
    confidence: Confidence,
    reason: String,
}

fn sure(system: &'static str, reason: impl Into<String>) -> Option<Guess> {
    Some(Guess {
        system,
        confidence: Confidence::Sure,
        reason: reason.into(),
    })
}

fn read_head(path: &Path, n: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Ok(f) = File::open(path) {
        let _ = f.take(n as u64).read_to_end(&mut buf);
    }
    buf
}

fn read_at(path: &Path, off: u64, n: usize) -> Option<Vec<u8>> {
    let mut f = File::open(path).ok()?;
    f.seek(SeekFrom::Start(off)).ok()?;
    let mut b = vec![0u8; n];
    f.read_exact(&mut b).ok()?;
    Some(b)
}

fn be32(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(o..o + 4)?.try_into().ok()?))
}

/// Cartridge headers that identify a console with certainty. `rom` is the
/// first part of the file (at least 0x10200 bytes when available).
fn detect_cart(rom: &[u8], len: u64) -> Option<Guess> {
    let at = |o: usize, s: &[u8]| rom.get(o..o + s.len()) == Some(s);
    if at(0, b"NES\x1a") {
        return sure("nes", "NES cartridge header");
    }
    if at(0, b"FDS\x1a") {
        return sure("fds", "Famicom Disk System header");
    }
    if let Some(m) = be32(rom, 0) {
        if matches!(m, 0x8037_1240 | 0x3780_4012 | 0x4012_3780) {
            return sure("n64", "Nintendo 64 cartridge header");
        }
    }
    if at(0x100, b"NCSD") {
        return sure("3ds", "Nintendo 3DS cartridge header");
    }
    // Nintendo DS: header CRC16 at 0x15E over the first 0x15E bytes.
    if rom.len() >= 0x160 {
        let crc = crc16_modbus(&rom[..0x15E]);
        let stored = u16::from_le_bytes([rom[0x15E], rom[0x15F]]);
        if crc == stored
            && rom[0..12]
                .iter()
                .all(|c| c.is_ascii_graphic() || *c == b' ' || *c == 0)
        {
            return sure("nds", "Nintendo DS cartridge header");
        }
    }
    // Game Boy Advance: fixed byte + header complement check.
    if rom.len() >= 0xC0 && rom[0xB2] == 0x96 {
        let sum: u8 = rom[0xA0..=0xBC]
            .iter()
            .fold(0u8, |a, &b| a.wrapping_sub(b))
            .wrapping_sub(0x19);
        if sum == rom[0xBD] {
            return sure("gba", "Game Boy Advance cartridge header");
        }
    }
    // Game Boy / Color: header checksum over 0x134..=0x14C.
    if rom.len() >= 0x150 {
        let x = rom[0x134..=0x14C]
            .iter()
            .fold(0u8, |x, &b| x.wrapping_sub(b).wrapping_sub(1));
        if x == rom[0x14D] && rom[0x134..0x13F].iter().any(|c| c.is_ascii_uppercase()) {
            return if rom[0x143] & 0x80 != 0 {
                sure("gbc", "Game Boy Color cartridge header")
            } else {
                sure("gb", "Game Boy cartridge header")
            };
        }
    }
    // Mega Drive / 32X: "SEGA" at 0x100 (plain .bin/.md dumps).
    if at(0x100, b"SEGA 32X") {
        return sure("sega32x", "Sega 32X cartridge header");
    }
    if at(0x100, b"SEGA") {
        return sure("megadrive", "Mega Drive / Genesis cartridge header");
    }
    // Master System / Game Gear: "TMR SEGA".
    for o in [0x7FF0usize, 0x3FF0, 0x1FF0] {
        if at(o, b"TMR SEGA") {
            let region = rom.get(o + 0xF).map(|b| b >> 4).unwrap_or(0);
            return if (5..=7).contains(&region) {
                sure("gamegear", "Game Gear cartridge header")
            } else {
                sure("mastersystem", "Master System cartridge header")
            };
        }
    }
    if at(0, b"LYNX") {
        return sure("lynx", "Atari Lynx header");
    }
    if at(1, b"ATARI7800") {
        return sure("atari7800", "Atari 7800 header");
    }
    // SNES: internal header checksum + complement (LoROM / HiROM, with or without copier header).
    let skip = if len % 1024 == 512 { 512 } else { 0 };
    for base in [0x7FC0usize, 0xFFC0] {
        let o = base + skip;
        if let Some(h) = rom.get(o..o + 0x20) {
            let comp = u16::from_le_bytes([h[0x1C], h[0x1D]]);
            let sum = u16::from_le_bytes([h[0x1E], h[0x1F]]);
            let title_ok = h[..21].iter().all(|c| (0x20..0x7F).contains(c));
            if comp ^ sum == 0xFFFF && sum != 0 && sum != 0xFFFF && title_ok {
                return sure("snes", "Super Nintendo cartridge header");
            }
        }
    }
    None
}

fn crc16_modbus(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        crc ^= b as u16;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xA001
            } else {
                crc >> 1
            };
        }
    }
    crc
}

/// What kind of CD/DVD image a CHD holds (it's compressed, so the contents can't be read directly).
#[derive(Debug, PartialEq)]
enum ChdKind {
    Cd,
    Dvd,
    GdRom,
}

fn chd_kind(path: &Path) -> Option<ChdKind> {
    let head = read_head(path, 124);
    if head.get(0..8) != Some(b"MComprHD") {
        return None;
    }
    let version = be32(&head, 12)?;
    // Metadata offset: v5 at 0x30, v3/v4 at 0x24.
    let meta_off = match version {
        5 => u64::from_be_bytes(head.get(0x30..0x38)?.try_into().ok()?),
        3 | 4 => u64::from_be_bytes(head.get(0x24..0x2C)?.try_into().ok()?),
        _ => return None,
    };
    let mut off = meta_off;
    for _ in 0..64 {
        if off == 0 {
            break;
        }
        let e = read_at(path, off, 16)?;
        let tag = &e[0..4];
        match tag {
            b"CHGD" => return Some(ChdKind::GdRom),
            b"DVD " => return Some(ChdKind::Dvd),
            b"CHT2" | b"CHTR" | b"CHCD" => return Some(ChdKind::Cd),
            _ => {}
        }
        off = u64::from_be_bytes(e[8..16].try_into().ok()?);
    }
    None
}

/// The console of a disc image (`size` is its full size: `pf` may hold only its start).
fn disc_guess(pf: &Path, pext: &str, size: u64) -> Option<Guess> {
    let mut guess = detect_disc(pf, pext);
    if guess.is_none() && pext == "bin" {
        // A .bin can also be a cartridge dump (Mega Drive, Atari…).
        guess = detect_cart(
            &read_head(pf, 0x10200),
            pf.metadata().map(|m| m.len()).unwrap_or(0),
        );
    }
    if guess.is_none() && pext == "chd" {
        match chd_kind(pf) {
            Some(ChdKind::GdRom) => {
                guess = Some(Guess {
                    system: "dreamcast",
                    confidence: Confidence::Sure,
                    reason: "Dreamcast GD-ROM (CHD)".into(),
                })
            }
            Some(ChdKind::Dvd) if size > 1_900_000_000 => {
                guess = Some(Guess {
                    system: "ps2",
                    confidence: Confidence::Likely,
                    reason: "DVD-sized disc image (CHD) — PlayStation 2".into(),
                })
            }
            _ => {}
        }
    }
    guess
}

/// Disc image extensions that only ever mean a disc.
const STRONG_DISC_EXTS: &[&str] = &[
    "iso", "chd", "cue", "gdi", "ccd", "mds", "mdf", "cdi", "gcm", "cso", "zso", "pbp", "rvz",
    "wbfs", "gcz", "ciso", "wia", "m3u", "ecm",
];
/// Disc images that can be inside a zip (sheets and playlists aside).
const ZIPPED_IMAGE_EXTS: &[&str] = &[
    "iso", "bin", "img", "chd", "cso", "zso", "pbp", "rvz", "wbfs", "gcz", "ciso", "wia", "gcm",
    "cdi", "mdf", "ecm",
];
/// Sheets and playlists that name a disc's other files.
const DISC_SHEET_EXTS: &[&str] = &["cue", "gdi", "ccd", "mds", "m3u"];
/// Not part of the game, left in the zip (patches and the like).
const ZIP_EXTRA_EXTS: &[&str] = &["ppf", "xdelta", "aps"];
/// Files that belong with a disc image (tracks, subchannel data, sheets).
const DISC_COMPANION_EXTS: &[&str] = &[
    "sub", "sbi", "wav", "raw", "ape", "flac", "ogg", "mp3", "mdf",
];
/// How much of a zipped disc image is unpacked to look at it.
const ZIP_PROBE_BYTES: u64 = 16 << 20;

/// A zip that holds a disc game (PS1, PS2, PSP, GameCube, Wii, Saturn,
/// Dreamcast…). Disc emulators can't play zips, so it is unpacked while
/// importing; the zip itself is kept.
#[derive(Debug, Clone)]
struct ZippedDisc {
    /// Main file first (playlist, then sheet, then the biggest image).
    entries: Vec<crate::archive::ZipEntry>,
    guess: Option<Guess>,
}

fn is_disc_system(id: &str) -> bool {
    systems::by_id(id).is_some_and(|s| {
        ["iso", "chd", "cue", "rvz", "cso", "gdi"]
            .iter()
            .any(|e| s.extensions.contains(e))
    })
}

fn zipped_disc(zip: &Path) -> Option<ZippedDisc> {
    let all = crate::archive::entries(zip)?;
    let ext = |e: &crate::archive::ZipEntry| ext_of(Path::new(&e.name));
    let mut keep = Vec::new();
    for e in all {
        let x = ext(&e);
        if ZIPPED_IMAGE_EXTS.contains(&x.as_str())
            || DISC_SHEET_EXTS.contains(&x.as_str())
            || DISC_COMPANION_EXTS.contains(&x.as_str())
        {
            keep.push(e);
        } else if !NOT_GAME_EXTS.contains(&x.as_str()) && !ZIP_EXTRA_EXTS.contains(&x.as_str()) {
            return None; // something else (a cartridge, an arcade set…): stays zipped
        }
    }
    let images: Vec<&crate::archive::ZipEntry> = keep
        .iter()
        .filter(|e| ZIPPED_IMAGE_EXTS.contains(&ext(e).as_str()))
        .collect();
    let biggest = images.iter().max_by_key(|e| e.size).copied()?.clone();
    let strong = keep
        .iter()
        .any(|e| STRONG_DISC_EXTS.contains(&ext(e).as_str()));
    if !strong {
        // Only .bin/.img: a cartridge dump (Mega Drive, 32X, Atari…) stays
        // zipped. Its header is in the first few KB, read in memory.
        let head = crate::archive::head_bytes(zip, &biggest, 0x10200)?;
        // Disc markers only where a disc has them (cooked or raw sectors).
        let at = |off: usize, m: &[u8]| head.get(off..off + m.len()) == Some(m);
        let looks_like_disc = at(0, b"SEGADISCSYSTEM")
            || at(0x10, b"SEGADISCSYSTEM")
            || at(0x8001, b"CD001")
            || at(0x9311, b"CD001")
            || at(0x9319, b"CD001");
        if !looks_like_disc && detect_cart(&head, biggest.size).is_some() {
            return None;
        }
    }
    // The track to look at: the first one a sheet names (a later audio
    // track can be bigger), else the biggest image.
    let probe = keep
        .iter()
        .find(|e| matches!(ext(e).as_str(), "cue" | "gdi") && e.size < 1 << 20)
        .and_then(|sheet| {
            let text = crate::archive::head_bytes(zip, sheet, 1 << 20)?;
            let first = first_track_name(&String::from_utf8_lossy(&text))?;
            let dir = sheet.name.rsplit_once('/').map(|(d, _)| d);
            let want = match dir {
                Some(d) => format!("{d}/{first}"),
                None => first,
            };
            images
                .iter()
                .find(|e| e.name.eq_ignore_ascii_case(&want))
                .map(|e| (*e).clone())
        })
        .unwrap_or_else(|| biggest.clone());
    let bx = ext(&probe);
    let guess = crate::archive::head_to_temp(zip, &probe, ZIP_PROBE_BYTES)
        .and_then(|tmp| disc_guess(tmp.path(), &bx, probe.size))
        .filter(|g| is_disc_system(g.system));
    // A lone .bin/.img is only taken for a disc when it looks like one inside
    // (Mega Drive and other cartridge dumps are .bin too).
    if !strong && guess.is_none() {
        return None;
    }
    let rank = |e: &crate::archive::ZipEntry| match ext(e).as_str() {
        _ if *e == probe && !strong => 2,
        "m3u" => 0,
        "cue" | "gdi" | "ccd" | "mds" => 1,
        _ if *e == biggest => 2,
        _ => 3,
    };
    keep.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.name.cmp(&b.name)));
    let guess = guess.map(|mut g| {
        g.reason = format!("{} (inside the zip)", g.reason);
        g
    });
    Some(ZippedDisc {
        entries: keep,
        guess,
    })
}

/// The first file a .cue or .gdi names (`FILE "x.bin" BINARY`, or a .gdi
/// track line `1 0 4 2352 "Track 01.bin" 0`). Never panics on odd text.
fn first_track_name(sheet: &str) -> Option<String> {
    // A quoted name, or else the first word.
    let name_in = |rest: &str| -> Option<String> {
        let rest = rest.trim();
        let n = match rest.strip_prefix('"') {
            Some(r) => r.split('"').next()?,
            None => rest.split_whitespace().next()?,
        };
        (!n.is_empty()).then(|| n.replace('\\', "/"))
    };
    for line in sheet.trim_start_matches('\u{feff}').lines() {
        let l = line.trim().trim_start_matches('\u{feff}');
        if l.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("FILE ")) {
            return name_in(&l[5..]);
        }
        // .gdi: track number, start sector, type, sector size, then the name.
        let mut words = l.split_whitespace();
        let numbers = (0..4).all(|_| words.next().is_some_and(|w| w.parse::<u64>().is_ok()));
        if numbers {
            let mut rest = l;
            for _ in 0..4 {
                rest = rest.trim_start();
                rest = &rest[rest.find(char::is_whitespace).unwrap_or(rest.len())..];
            }
            if let Some(n) = name_in(rest) {
                return Some(n);
            }
        }
    }
    None
}

/// Turn a zipped disc game's item into "unzip while importing", if the
/// console it's for can use what comes out.
fn attach_unzip(it: &mut ImportItem, z: ZippedDisc) {
    let main = &z.entries[0];
    let main_ext = ext_of(Path::new(&main.name));
    if let Some(sys) = it.system.as_deref().and_then(systems::by_id) {
        if !sys.extensions.contains(&main_ext.as_str()) {
            it.warnings.push(format!(
                "This zip holds a .{main_ext} disc image on its own, which {} emulators can't start (they need the .cue that goes with it). Get the complete game (.cue + .bin, or .chd).",
                sys.name
            ));
            return;
        }
    }
    let file_name = main.name.rsplit('/').next().unwrap_or(&main.name);
    it.dest_name = safe_component(file_name);
    it.size = z.entries.iter().map(|e| e.size).sum();
    it.reason
        .push_str(" · zipped: it will be unzipped into your library (the zip is kept)");
    it.unzip = z.entries;
}

/// Disc images: GameCube/Wii headers, Sega boot sectors, PlayStation SYSTEM.CNF, PSP, PC.
fn detect_disc(path: &Path, ext: &str) -> Option<Guess> {
    // GameCube / Wii magic words (plain, WBFS, RVZ/WIA, CISO containers).
    let hdr_off = match ext {
        "wbfs" => 0x200,
        "rvz" | "wia" => 0x58,
        "ciso" => 0x8000,
        _ => 0,
    };
    if let Some(h) = read_at(path, hdr_off, 0x20) {
        if be32(&h, 0x18) == Some(0x5D1C_9EA3) {
            return sure(
                "wii",
                format!("Wii disc ({})", String::from_utf8_lossy(&h[..6])),
            );
        }
        if be32(&h, 0x1C) == Some(0xC233_9F3D) {
            return sure(
                "gc",
                format!("GameCube disc ({})", String::from_utf8_lossy(&h[..6])),
            );
        }
    }
    // Sega boot sector text, cooked (offset 0) or raw (offset 16 after sync).
    let head = read_head(path, 0x200);
    let has = |s: &[u8]| head.windows(s.len()).take(0x40).any(|w| w == s);
    if has(b"SEGA SEGASATURN") {
        return sure("saturn", "Sega Saturn disc");
    }
    if has(b"SEGADISCSYSTEM") || has(b"SEGABOOTDISC") {
        return sure("segacd", "Sega CD / Mega-CD disc");
    }
    if has(b"SEGA SEGAKATANA") {
        return sure("dreamcast", "Dreamcast disc");
    }
    // ISO-9660 contents.
    let probe = identify::iso_probe(path)?;
    if let Some(cnf) = &probe.system_cnf {
        let serial = identify::parse_system_cnf(cnf).unwrap_or_default();
        let up = cnf.to_uppercase();
        if up.contains("BOOT2") {
            return sure(
                "ps2",
                format!("PlayStation 2 disc {serial}")
                    .trim_end()
                    .to_string(),
            );
        }
        if up.contains("BOOT") {
            return sure(
                "psx",
                format!("PlayStation disc {serial}").trim_end().to_string(),
            );
        }
    }
    if probe
        .root
        .iter()
        .any(|n| n == "UMD_DATA.BIN" || n == "PSP_GAME")
    {
        return sure("psp", "PSP disc");
    }
    let pc_markers = probe.root.iter().any(|n| {
        n == "AUTORUN.INF"
            || n == "SETUP.EXE"
            || n.ends_with(".EXE")
            || n.ends_with(".CAB")
            || n.ends_with(".MSI")
    });
    if pc_markers {
        return Some(Guess {
            system: PC_ID,
            confidence: Confidence::Sure,
            reason: "PC disc (autorun/setup files, no console boot file)".into(),
        });
    }
    None
}

/// Extensions that belong to exactly one console and are safe to trust.
#[rustfmt::skip]
const CONFIDENT_EXTS: &[(&str, &str)] = &[
    ("nes", "nes"), ("unf", "nes"), ("unif", "nes"), ("fds", "fds"), ("sfc", "snes"),
    ("smc", "snes"), ("fig", "snes"), ("swc", "snes"), ("z64", "n64"), ("n64", "n64"),
    ("v64", "n64"), ("ndd", "n64dd"), ("gb", "gb"), ("gbc", "gbc"), ("gba", "gba"),
    ("nds", "nds"), ("dsi", "nds"), ("3ds", "3ds"), ("cia", "3ds"), ("cci", "3ds"),
    ("gcm", "gc"), ("wad", "wii"), ("wud", "wiiu"), ("wux", "wiiu"), ("vb", "vb"),
    ("vboy", "vb"), ("min", "pokemini"), ("sg", "sg1000"), ("sms", "mastersystem"), ("gg", "gamegear"),
    ("gen", "megadrive"), ("smd", "megadrive"), ("md", "megadrive"), ("32x", "sega32x"), ("gdi", "dreamcast"),
    ("cdi", "dreamcast"), ("zso", "ps2"), ("pce", "pcengine"), ("sgx", "supergrafx"), ("ngp", "ngp"),
    ("ngc", "ngpc"), ("ngpc", "ngpc"), ("a26", "atari2600"), ("a52", "atari5200"), ("a78", "atari7800"),
    ("lnx", "lynx"), ("j64", "jaguar"), ("jag", "jaguar"), ("ws", "wonderswan"), ("wsc", "wonderswancolor"),
    ("col", "colecovision"), ("vec", "vectrex"), ("adf", "amiga"), ("d64", "c64"), ("t64", "c64"),
    ("tzx", "zxspectrum"), ("cdt", "amstradcpc"), ("vpk", "psvita"), ("xex", "atari800"), ("atr", "atari800"),
];

/// Disc-ish extensions whose console can only be told from contents or context.
const DISC_EXTS: &[&str] = &[
    "iso", "bin", "img", "chd", "cue", "gdi", "ccd", "mds", "cso", "pbp", "rvz", "wbfs", "gcz",
    "ciso", "wia", "m3u", "ecm",
];

const ARCHIVE_EXTS: &[&str] = &["zip", "7z"];

/// Not games: never imported, just counted.
const NOT_GAME_EXTS: &[&str] = &[
    "txt", "nfo", "diz", "url", "html", "htm", "pdf", "jpg", "jpeg", "png", "gif", "bmp", "webp",
    "mp4", "mkv", "avi", "mp3", "flac", "ogg", "wav", "xml", "json", "ini", "cfg", "log", "md5",
    "sha1", "sfv", "torrent", "lnk", "db", "ds_store", "sub", "sbi", "srm", "sav", "state", "exe",
    "dll", "bat", "sh", "py", "rar", "cht", "cheat", "pnach", "ips", "bps", "ups",
];

/// Words that don't help name a console in a folder ("PS2 Games" → "PS2").
const FOLDER_NOISE: &[&str] = &[
    "games",
    "game",
    "roms",
    "rom",
    "isos",
    "iso",
    "collection",
    "set",
    "full",
    "complete",
    "usa",
    "eur",
    "europe",
    "pal",
    "ntsc",
    "my",
    "new",
    "backup",
    "backups",
    "dumps",
    "files",
];

fn folder_hint(path: &Path, source_root: &Path) -> Option<(&'static System, String)> {
    let mut dir = path.parent();
    while let Some(d) = dir {
        if !d.starts_with(source_root) {
            break;
        }
        if let Some(name) = d.file_name().and_then(|n| n.to_str()) {
            if let Some(s) = systems::detect_from_folder(name) {
                return Some((s, name.to_string()));
            }
            let cleaned: Vec<&str> = name
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty() && !FOLDER_NOISE.contains(&w.to_lowercase().as_str()))
                .collect();
            if !cleaned.is_empty() {
                if let Some(s) = systems::detect_from_folder(&cleaned.join(" ")) {
                    return Some((s, name.to_string()));
                }
            }
        }
        if d == source_root {
            break;
        }
        dir = d.parent();
    }
    None
}

/// Peek at the first ROM inside a zip: its extension and its first bytes.
fn zip_peek(path: &Path) -> Option<(String, Vec<u8>, u64, usize)> {
    let f = File::open(path).ok()?;
    let mut ar = zip::ZipArchive::new(f).ok()?;
    let count = ar.len();
    let mut best: Option<usize> = None;
    for i in 0..count.min(64) {
        let e = ar.by_index_raw(i).ok()?;
        if e.is_dir() {
            continue;
        }
        let name = e.enclosed_name()?;
        let ext = name
            .extension()
            .and_then(|x| x.to_str())
            .unwrap_or_default()
            .to_lowercase();
        if !NOT_GAME_EXTS.contains(&ext.as_str()) {
            best = Some(i);
            break;
        }
    }
    let i = best?;
    let mut e = ar.by_index(i).ok()?;
    let ext = e
        .enclosed_name()
        .and_then(|n| n.extension().map(|x| x.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    let size = e.size();
    let mut head = Vec::new();
    // Bounded read: a hostile zip can't make us inflate more than this.
    let _ = (&mut e).take(0x10200).read_to_end(&mut head);
    Some((ext, head, size, count))
}

fn ext_of(p: &Path) -> String {
    p.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_lowercase()
}

fn by_ext(ext: &str) -> Option<&'static str> {
    CONFIDENT_EXTS
        .iter()
        .find(|(e, _)| *e == ext)
        .map(|(_, s)| *s)
}

fn sys_name(id: &str) -> String {
    if id == PC_ID {
        return PC_NAME.into();
    }
    systems::by_id(id)
        .map(|s| s.name.to_string())
        .unwrap_or_else(|| id.to_string())
}

// ---------------------------------------------------------------- grouping

/// Files referenced by a .cue (same folder only).
fn cue_members(cue: &Path) -> (Vec<PathBuf>, Vec<String>) {
    let mut found = Vec::new();
    let mut missing = Vec::new();
    let Ok(text) = fs::read_to_string(cue) else {
        return (found, missing);
    };
    for line in text.lines() {
        let l = line.trim_start();
        if !l.to_uppercase().starts_with("FILE") {
            continue;
        }
        let name = l
            .split('"')
            .nth(1)
            .map(str::to_string)
            .or_else(|| l.split_whitespace().nth(1).map(str::to_string));
        let Some(name) = name else { continue };
        let Some(base) = Path::new(&name).file_name() else {
            continue;
        };
        let p = cue.with_file_name(base);
        if p.is_file() {
            if !found.contains(&p) {
                found.push(p);
            }
        } else {
            missing.push(base.to_string_lossy().into_owned());
        }
    }
    (found, missing)
}

/// Track files listed in a .gdi (same folder only).
fn gdi_members(gdi: &Path) -> (Vec<PathBuf>, Vec<String>) {
    let mut found = Vec::new();
    let mut missing = Vec::new();
    let Ok(text) = fs::read_to_string(gdi) else {
        return (found, missing);
    };
    for line in text.lines().skip(1) {
        let name = if let Some(q) = line.split('"').nth(1) {
            q.to_string()
        } else if let Some(n) = line.split_whitespace().nth(4) {
            n.to_string()
        } else {
            continue;
        };
        let Some(base) = Path::new(&name).file_name() else {
            continue;
        };
        let p = gdi.with_file_name(base);
        if p.is_file() {
            found.push(p);
        } else {
            missing.push(base.to_string_lossy().into_owned());
        }
    }
    (found, missing)
}

/// Discs listed in an .m3u (relative paths kept, but never outside its folder).
fn m3u_members(m3u: &Path) -> (Vec<PathBuf>, Vec<String>) {
    let mut found = Vec::new();
    let mut missing = Vec::new();
    let Ok(text) = fs::read_to_string(m3u) else {
        return (found, missing);
    };
    let base = m3u.parent().unwrap_or(Path::new("."));
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let rel = Path::new(l);
        if rel.is_absolute()
            || rel
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            missing.push(l.to_string());
            continue;
        }
        let p = base.join(rel);
        if p.is_file() {
            found.push(p);
        } else {
            missing.push(l.to_string());
        }
    }
    (found, missing)
}

// ---------------------------------------------------------------- walking

struct Found {
    root: PathBuf,
    files: Vec<PathBuf>,
}

fn walk(root: &Path, skip: &Path, out: &mut Vec<PathBuf>, ignored: &mut usize, depth: usize) {
    if depth > 12 || out.len() > MAX_ITEMS {
        return;
    }
    let Ok(rd) = fs::read_dir(root) else { return };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_lowercase();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_symlink() || name.starts_with('.') || name.starts_with("._") {
            continue;
        }
        if ft.is_dir() {
            // Never descend into the destination, or into media/save folders.
            if p == skip || crate::scan::is_skip_dir(&name) {
                continue;
            }
            walk(&p, skip, out, ignored, depth + 1);
        } else if ft.is_file() {
            let ext = ext_of(&p);
            if crate::scan::is_skip_file(&name)
                || NOT_GAME_EXTS.contains(&ext.as_str())
                || is_database_file(&p, &ext)
            {
                *ignored += 1;
                continue;
            }
            out.push(p);
        }
    }
}

// ---------------------------------------------------------------- plan

/// Look at everything under `sources` and decide where each game goes.
/// Reads files but writes nothing. `identifier` (optional) lets RomStacker use
/// the official game lists for files whose console can't be read from inside
/// (e.g. `.chd`) and to look up official names for renaming.
/// Game lists written by scrapers and ROM managers (Skraper's `Super_Famicom.dat`,
/// No-Intro/Redump `.dat` files): XML or clrmamepro text, not games.
fn is_database_file(p: &Path, ext: &str) -> bool {
    if !matches!(ext, "dat" | "xml") {
        return false;
    }
    let head = read_head(p, 512);
    let t = String::from_utf8_lossy(&head).to_lowercase();
    let t = t.trim_start_matches('\u{feff}').trim_start();
    t.starts_with("<?xml")
        || t.contains("<datafile")
        || t.starts_with("clrmamepro")
        || t.contains("<!doctype datafile")
}

pub async fn plan(
    sources: &[PathBuf],
    dest: &Path,
    opts: &ImportOptions,
    identifier: Option<&Identifier>,
) -> anyhow::Result<ImportPlan> {
    anyhow::ensure!(
        !sources.is_empty(),
        "choose at least one folder to import from"
    );
    // Work with full paths: a short name like "ROMs" must still find its drive
    // for the free-space check, and compare correctly with the sources.
    let dest_abs = std::path::absolute(dest).unwrap_or_else(|_| dest.to_path_buf());
    let dest = dest_abs.as_path();
    let sources: Vec<PathBuf> = sources
        .iter()
        .map(|s| std::path::absolute(s).unwrap_or_else(|_| s.clone()))
        .collect();
    let sources = sources.as_slice();
    for s in sources {
        anyhow::ensure!(s.is_dir(), "{} is not a folder", s.display());
        anyhow::ensure!(
            !s.starts_with(dest),
            "the folder to import from is inside your ROMs folder — choose a different one"
        );
    }
    let mut found: Vec<Found> = Vec::new();
    let mut ignored = 0usize;
    for s in sources {
        let mut files = Vec::new();
        walk(s, dest, &mut files, &mut ignored, 0);
        found.push(Found {
            root: s.clone(),
            files,
        });
    }

    let mut items: Vec<ImportItem> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut empty = 0usize;
    let mut db_cache: HashMap<&'static str, identify::GameDb> = HashMap::new();

    for fnd in &found {
        // Group sheets/playlists with the files they reference.
        let mut claimed: HashSet<PathBuf> = HashSet::new();
        let mut groups: Vec<(PathBuf, Vec<PathBuf>, Vec<String>)> = Vec::new();
        let mut order: Vec<&PathBuf> = fnd.files.iter().collect();
        // Playlists first so their discs (and those discs' tracks) join them.
        order.sort_by_key(|p| match ext_of(p).as_str() {
            "m3u" => 0,
            "cue" | "gdi" | "ccd" => 1,
            _ => 2,
        });
        for p in order {
            if claimed.contains(p) {
                continue;
            }
            let ext = ext_of(p);
            let (mut members, missing) = match ext.as_str() {
                "m3u" => m3u_members(p),
                "cue" => cue_members(p),
                "gdi" => gdi_members(p),
                "ccd" => {
                    let mut v = Vec::new();
                    for e in ["img", "sub"] {
                        let c = p.with_extension(e);
                        if c.is_file() {
                            v.push(c);
                        }
                    }
                    (v, vec![])
                }
                _ => (vec![], vec![]),
            };
            // A playlist's discs bring their own tracks along.
            if ext == "m3u" {
                let mut extra = Vec::new();
                for m in &members {
                    match ext_of(m).as_str() {
                        "cue" => extra.extend(cue_members(m).0),
                        "gdi" => extra.extend(gdi_members(m).0),
                        _ => {}
                    }
                }
                members.extend(extra);
            }
            members.retain(|m| m != p);
            let mut all = vec![p.clone()];
            for m in members {
                if !all.contains(&m) {
                    all.push(m);
                }
            }
            if all.iter().skip(1).any(|m| claimed.contains(m)) {
                // Already part of another set (e.g. a cue inside a playlist).
                continue;
            }
            for m in &all {
                claimed.insert(m.clone());
            }
            groups.push((p.clone(), all, missing));
        }

        for (main, files, missing) in groups {
            let size: u64 = files
                .iter()
                .filter_map(|f| f.metadata().ok())
                .map(|m| m.len())
                .sum();
            let file_name = main
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if size == 0 {
                empty += 1;
                continue;
            }
            let ext = ext_of(&main);
            let lname = file_name.to_lowercase();
            let mut warnings = Vec::new();
            if !missing.is_empty() {
                warnings.push(format!(
                    "Incomplete: {} is missing ({}).",
                    if missing.len() == 1 {
                        "a file it needs"
                    } else {
                        "files it needs"
                    },
                    missing.join(", ")
                ));
            }

            // BIOS files are not games: leave them alone and say so.
            if lname.starts_with("scph") || lname.contains("bios") {
                items.push(item(
                    items.len(),
                    &main,
                    files,
                    size,
                    None,
                    Confidence::Unknown,
                    "Looks like a BIOS file",
                    ItemState::Skipped(
                        "BIOS files go in your emulator's BIOS folder, not with games".into(),
                    ),
                    warnings,
                ));
                continue;
            }

            // Which file do we look inside? (A sheet's first track, a playlist's first disc.)
            let probe_file = match ext.as_str() {
                "m3u" => files.get(1).cloned(),
                "cue" | "gdi" | "ccd" => files
                    .iter()
                    .skip(1)
                    .find(|f| !matches!(ext_of(f).as_str(), "cue" | "sub" | "sbi"))
                    .cloned(),
                _ => Some(main.clone()),
            };
            let probe_file = probe_file.and_then(|f| {
                // For a playlist whose first entry is itself a sheet, look at that sheet's track.
                if matches!(ext_of(&f).as_str(), "cue") {
                    cue_members(&f).0.into_iter().next()
                } else {
                    Some(f)
                }
            });
            let pext = probe_file.as_deref().map(ext_of).unwrap_or_default();

            let mut guess: Option<Guess> = None;
            let mut zipped: Option<ZippedDisc> = None;
            if let Some(pf) = &probe_file {
                if ARCHIVE_EXTS.contains(&pext.as_str()) {
                    if pext == "zip" {
                        if let Some(z) = zipped_disc(pf) {
                            guess = z.guess.clone();
                            zipped = Some(z);
                        } else if let Some((inner_ext, head, inner_size, count)) = zip_peek(pf) {
                            guess = detect_cart(&head, inner_size).or_else(|| {
                                by_ext(&inner_ext).map(|s| Guess {
                                    system: s,
                                    confidence: Confidence::Likely,
                                    reason: format!("zip contains a .{inner_ext} file"),
                                })
                            });
                            if count > 1 && guess.is_some() {
                                if let Some(g) = &mut guess {
                                    g.reason.push_str(&format!(" ({count} files inside)"));
                                }
                            }
                        }
                    }
                } else if DISC_EXTS.contains(&pext.as_str()) {
                    guess = disc_guess(pf, &pext, size);
                } else {
                    let head = read_head(pf, 0x10200);
                    guess = detect_cart(&head, pf.metadata().map(|m| m.len()).unwrap_or(0));
                }
            }
            // File type next (cartridges).
            if guess.is_none() {
                let e = if ext == "zip" {
                    String::new()
                } else {
                    pext.clone()
                };
                if let Some(s) = by_ext(&e) {
                    guess = Some(Guess {
                        system: s,
                        confidence: Confidence::Likely,
                        reason: format!("file type .{e}"),
                    });
                }
            }
            // The folder it came from.
            let hint = folder_hint(&main, &fnd.root);
            if guess.is_none() {
                if let Some((s, folder)) = &hint {
                    let plausible = s.extensions.contains(&ext.as_str())
                        || ext == "m3u"
                        || ARCHIVE_EXTS.contains(&ext.as_str());
                    if plausible {
                        guess = Some(Guess {
                            system: s.id,
                            confidence: Confidence::Likely,
                            reason: format!("was in a folder called \"{folder}\""),
                        });
                    }
                }
            }
            // Finally the official lists: an exact name match for disc formats we can't look inside.
            if guess.is_none() && DISC_EXTS.contains(&ext.as_str()) {
                if let Some(idf) = identifier {
                    let stem = main
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let mut hits = Vec::new();
                    for cand in [
                        "psx",
                        "ps2",
                        "psp",
                        "saturn",
                        "segacd",
                        "dreamcast",
                        "pcenginecd",
                        "3do",
                        "neogeocd",
                    ] {
                        let Some(sys) = systems::by_id(cand) else {
                            continue;
                        };
                        if !sys.extensions.contains(&ext.as_str()) {
                            continue;
                        }
                        if !db_cache.contains_key(cand) {
                            let db = idf.load(sys).await.unwrap_or_default();
                            db_cache.insert(sys.id, db);
                        }
                        if db_cache
                            .get(cand)
                            .map(|d| d.has_name(&stem))
                            .unwrap_or(false)
                        {
                            hits.push(sys.id);
                        }
                    }
                    if hits.len() == 1 {
                        guess = Some(Guess {
                            system: hits[0],
                            confidence: Confidence::Likely,
                            reason: format!(
                                "name found in the official {} list",
                                sys_name(hits[0])
                            ),
                        });
                    }
                }
            }

            let (system, confidence, reason, state) = match guess {
                Some(g) => {
                    let mut reason = g.reason;
                    if let Some((s, folder)) = &hint {
                        if s.id != g.system && g.confidence == Confidence::Sure {
                            reason.push_str(&format!(" — even though it was in \"{folder}\""));
                        }
                    }
                    (
                        Some(g.system.to_string()),
                        g.confidence,
                        reason,
                        ItemState::Ready,
                    )
                }
                None => (
                    None,
                    Confidence::Unknown,
                    "Couldn't tell which console this is for".to_string(),
                    ItemState::NeedsSystem,
                ),
            };
            // "Check my files": problems that make a game unusable stop it here.
            let (mut state, mut reason, mut warnings) = (state, reason, warnings);
            for f in &files {
                for finding in crate::preflight::check_file(f) {
                    match finding.severity {
                        crate::preflight::Severity::Error => {
                            state = ItemState::Skipped(format!(
                                "{} — {}",
                                finding.title, finding.advice
                            ));
                        }
                        crate::preflight::Severity::Warn => {
                            warnings.push(format!("{} — {}", finding.title, finding.advice));
                        }
                        crate::preflight::Severity::Info => {
                            if finding.check == "n64-checksum" {
                                reason.push_str(" · checksum OK");
                            }
                        }
                    }
                }
            }
            let mut it = item(
                items.len(),
                &main,
                files,
                size,
                system,
                confidence,
                &reason,
                state,
                warnings,
            );
            if let Some(z) = zipped {
                attach_unzip(&mut it, z);
            }
            if ext == "7z" && !matches!(it.state, ItemState::Skipped(_)) {
                if let Some(sys) = it.system.as_deref().and_then(systems::by_id) {
                    if !sys.extensions.contains(&"7z") {
                        it.state = ItemState::Skipped(format!(
                            "{} emulators can't open .7z files, and RomStacker can only unzip .zip files. Unpack it first with 7-Zip (free, from 7-zip.org), then import what comes out.",
                            sys.name
                        ));
                    }
                }
            }
            if !missing.is_empty() && !matches!(it.state, ItemState::Skipped(_)) {
                it.state = ItemState::Skipped("incomplete — fix or re-download it first".into());
            }
            items.push(it);
            if items.len() > MAX_ITEMS {
                anyhow::bail!("too many files to import in one go (over {MAX_ITEMS})");
            }
        }
    }
    if empty > 0 {
        notes.push(format!(
            "{empty} empty file{} skipped (failed copies or downloads).",
            if empty == 1 { "" } else { "s" }
        ));
    }

    // Official names for renaming (single-file games identified by contents).
    if opts.rename {
        if let Some(idf) = identifier {
            for it in items.iter_mut() {
                if it.files.len() != 1 || !it.unzip.is_empty() || it.state != ItemState::Ready {
                    continue;
                }
                let Some(sys) = it.system.as_deref().and_then(systems::by_id) else {
                    continue;
                };
                if !Identifier::supports(sys) {
                    continue;
                }
                if !db_cache.contains_key(sys.id) {
                    let db = idf.load(sys).await.unwrap_or_default();
                    db_cache.insert(sys.id, db);
                }
                let db = &db_cache[sys.id];
                let path = it.files[0].clone();
                let game = crate::scan::Game::for_file(&path);
                let fp = identify::fingerprint(sys, &game);
                if let Some(canon) = identify::lookup(db, &fp) {
                    let ext = ext_of(&path);
                    let new = format!("{}.{ext}", safe_component(canon));
                    if new != it.dest_name {
                        it.reason.push_str(" · renamed to its official name");
                        it.dest_name = new;
                    }
                }
            }
        }
    }

    finish_plan(dest, opts.mode, items, ignored, notes)
}

#[allow(clippy::too_many_arguments)]
fn item(
    id: usize,
    main: &Path,
    files: Vec<PathBuf>,
    size: u64,
    system: Option<String>,
    confidence: Confidence,
    reason: &str,
    state: ItemState,
    warnings: Vec<String>,
) -> ImportItem {
    let name = main
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    ImportItem {
        id,
        dest_name: safe_component(&name),
        name,
        files,
        size,
        system_name: system.as_deref().map(sys_name),
        system,
        confidence,
        reason: reason.to_string(),
        dest_folder: None,
        state,
        warnings,
        unzip: Vec::new(),
    }
}

/// Existing system folders in the destination ("PS2", "Nintendo 64"…) are reused.
fn existing_folders(dest: &Path) -> HashMap<String, String> {
    let mut m = HashMap::new();
    if let Ok(rd) = fs::read_dir(dest) {
        for e in rd.flatten() {
            if !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            if name.eq_ignore_ascii_case(PC_ID) {
                m.insert(PC_ID.to_string(), name);
            } else if let Some(s) = systems::detect_from_folder(&name) {
                m.entry(s.id.to_string()).or_insert(name);
            }
        }
    }
    m
}

fn finish_plan(
    dest: &Path,
    mode: Mode,
    mut items: Vec<ImportItem>,
    ignored: usize,
    notes: Vec<String>,
) -> anyhow::Result<ImportPlan> {
    let folders = existing_folders(dest);
    let mut totals: BTreeMap<String, SystemTotal> = BTreeMap::new();
    let mut needed = 0u64;
    // Where earlier games in this import will land (lower-case: Windows and
    // macOS treat "Game.nes" and "game.nes" as the same file).
    let mut taken: HashMap<String, Src> = HashMap::new();
    // Only looked up when a game has a file over 4 GB.
    let mut limit: Option<Option<u64>> = None;
    for it in items.iter_mut() {
        let Some(sys) = it.system.clone() else {
            continue;
        };
        let folder = folders.get(&sys).cloned().unwrap_or_else(|| sys.clone());
        it.dest_folder = Some(folder.clone());
        if it.state == ItemState::Ready {
            check_destination(dest, it);
        }
        if it.state == ItemState::Ready {
            keep_apart(dest, it, &mut taken);
        }
        if it.state == ItemState::Ready
            && biggest_file(it) > FAT32_MAX
            && limit.get_or_insert_with(|| size_limit(dest)).is_some()
        {
            it.state = ItemState::Skipped(format!(
                    "Too big for this drive: it has a {} file, and this drive is FAT32 (like most USB sticks and many SD cards), which can't hold a file of 4 GB or more. Reformat the drive as exFAT, or compress the game to CHD first.",
                    crate::archive::human(biggest_file(it))
                ));
        }
        if it.state == ItemState::Ready {
            let same = mode == Mode::Move
                && it.unzip.is_empty()
                && it
                    .files
                    .first()
                    .map(|f| same_volume(f, dest))
                    .unwrap_or(false);
            if !same {
                needed += it.size;
            }
            let t = totals.entry(sys.clone()).or_insert_with(|| SystemTotal {
                id: sys.clone(),
                name: sys_name(&sys),
                folder,
                games: 0,
                bytes: 0,
            });
            t.games += 1;
            t.bytes += it.size;
        }
    }
    // Preview order: by console, then name; things needing attention last.
    items.sort_by_key(|i| {
        let rank = match i.state {
            ItemState::Ready => 0,
            ItemState::AlreadyThere => 1,
            ItemState::NeedsSystem => 2,
            ItemState::Conflict(_) => 3,
            ItemState::Skipped(_) => 4,
        };
        (
            rank,
            i.system_name.clone().unwrap_or_default(),
            i.name.to_lowercase(),
        )
    });
    for (n, i) in items.iter_mut().enumerate() {
        i.id = n;
    }
    let free = free_space(dest);
    let enough = free
        .map(|f| f >= needed.saturating_add(SPACE_MARGIN) || needed == 0)
        .unwrap_or(true);
    Ok(ImportPlan {
        dest: dest.to_path_buf(),
        mode,
        items,
        systems: totals.into_values().collect(),
        needed_bytes: needed,
        free_bytes: free,
        enough_space: enough,
        ignored_files: ignored,
        notes,
    })
}

/// Where each of an item's files will be written.
fn targets(dest: &Path, it: &ImportItem) -> Vec<PathBuf> {
    let folder = it.dest_folder.clone().unwrap_or_default();
    if !it.unzip.is_empty() {
        // Unzipped files keep their names inside the zip (sheets name their
        // tracks); only a single-file game's name can change.
        return it
            .unzip
            .iter()
            .enumerate()
            .map(|(i, e)| {
                if i == 0 && it.unzip.len() == 1 {
                    join_safe(dest, &[&folder, &it.dest_name])
                } else {
                    join_safe(dest, &[&folder, &e.name])
                }
            })
            .collect();
    }
    let main_dir = it.files[0]
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    it.files
        .iter()
        .enumerate()
        .map(|(i, f)| {
            if i == 0 {
                join_safe(dest, &[&folder, &it.dest_name])
            } else {
                // Companion files keep their place relative to the main file.
                let rel = f
                    .strip_prefix(&main_dir)
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| {
                        f.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    });
                join_safe(dest, &[&folder, &rel])
            }
        })
        .collect()
}

/// Is `dst` already the very file that the item's `i`-th file would become?
fn same_as_source(it: &ImportItem, i: usize, dst: &Path) -> bool {
    let Ok(m) = fs::metadata(dst) else {
        return false;
    };
    if let Some(e) = it.unzip.get(i) {
        return m.len() == e.size && file_crc(dst).ok() == Some(e.crc);
    }
    let Some(src) = it.files.get(i) else {
        return false;
    };
    m.len() == src.metadata().map(|s| s.len()).unwrap_or(u64::MAX)
        && file_crc(dst).ok() == file_crc(src).ok()
}

/// How many files an item writes.
fn file_count(it: &ImportItem) -> usize {
    if it.unzip.is_empty() {
        it.files.len()
    } else {
        it.unzip.len()
    }
}

fn check_destination(dest: &Path, it: &mut ImportItem) {
    let t = targets(dest, it);
    let mut all_same = true;
    for (i, dst) in t.iter().enumerate() {
        if it.unzip.is_empty() && it.files.get(i) == Some(dst) {
            continue;
        }
        match fs::metadata(dst) {
            Ok(_) => {
                if !same_as_source(it, i, dst) {
                    it.state = ItemState::Conflict(format!(
                        "a different file called \"{}\" is already there",
                        dst.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    ));
                    return;
                }
            }
            Err(_) => all_same = false,
        }
    }
    if all_same {
        it.state = ItemState::AlreadyThere;
    }
}

/// Two games in one import that would land on the same file: the same file
/// twice is imported once; two different files both survive — a single-file
/// game gets " (2)" added to its name, a game with several files (whose
/// sheet names its other files) is left out with the reason.
/// Where a game in this import gets its file from (for spotting the same
/// file twice). Checksums are only worked out when two games clash.
#[derive(Debug, Clone)]
enum Src {
    File(PathBuf),
    Zipped(u64, u32),
    Several,
}

fn src_of(it: &ImportItem) -> Src {
    match (file_count(it), it.unzip.first()) {
        (1, Some(e)) => Src::Zipped(e.size, e.crc),
        (1, None) => Src::File(it.files[0].clone()),
        _ => Src::Several,
    }
}

fn identity(s: &Src) -> Option<(u64, u32)> {
    match s {
        Src::Zipped(len, crc) => Some((*len, *crc)),
        Src::File(p) => Some((fs::metadata(p).ok()?.len(), file_crc(p).ok()?)),
        Src::Several => None,
    }
}

fn keep_apart(dest: &Path, it: &mut ImportItem, taken: &mut HashMap<String, Src>) {
    let key = |p: &Path| p.to_string_lossy().to_lowercase();
    let clash = |t: &[PathBuf], taken: &HashMap<String, Src>| {
        t.iter().find_map(|p| taken.get(&key(p)).cloned())
    };
    let t = targets(dest, it);
    if let Some(first) = clash(&t, taken) {
        // `first`: what an earlier game in this import puts there.
        let mine = identity(&src_of(it));
        let same = mine.is_some() && mine == identity(&first);
        if same {
            it.state = ItemState::AlreadyThere;
            it.warnings
                .push("The same file is also elsewhere in this import — imported once".into());
            return;
        }
        if file_count(it) > 1 {
            it.state = ItemState::Conflict(
                "another game in this import has the same name — import it on its own".into(),
            );
            return;
        }
        let (stem, ext) = match it.dest_name.rsplit_once('.') {
            Some((a, b)) => (a.to_string(), format!(".{b}")),
            None => (it.dest_name.clone(), String::new()),
        };
        let original = it.dest_name.clone();
        for n in 2..1000 {
            it.dest_name = format!("{stem} ({n}){ext}");
            let t2 = targets(dest, it);
            if clash(&t2, taken).is_none() && !t2[0].exists() {
                break;
            }
        }
        it.warnings.push(format!(
            "Another file in this import is also called \"{original}\" — this one becomes \"{}\" so both are kept",
            it.dest_name
        ));
        check_destination(dest, it);
    }
    if it.state == ItemState::Ready {
        let src = src_of(it);
        for p in targets(dest, it) {
            taken.insert(key(&p), src.clone());
        }
    }
}

/// The biggest file FAT32 (most USB sticks and many SD cards) can hold.
const FAT32_MAX: u64 = (1 << 32) - 1;

fn biggest_file(it: &ImportItem) -> u64 {
    if !it.unzip.is_empty() {
        return it.unzip.iter().map(|e| e.size).max().unwrap_or(0);
    }
    it.files
        .iter()
        .filter_map(|f| fs::metadata(f).ok())
        .map(|m| m.len())
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
thread_local! {
    static TEST_LIMIT: std::cell::Cell<Option<Option<u64>>> = const { std::cell::Cell::new(None) };
}

/// The largest file the drive holding `dest` can store, if it has a limit
/// (FAT32: just under 4 GB). Asks the system which format the drive has;
/// nothing is written.
fn size_limit(dest: &Path) -> Option<u64> {
    #[cfg(test)]
    if let Some(l) = TEST_LIMIT.with(|c| c.get()) {
        return l;
    }
    let dir = dest.ancestors().find(|p| p.is_dir())?;
    is_fat(dir).then_some(FAT32_MAX)
}

/// Is this folder on a FAT drive (FAT32 / FAT16)? exFAT and everything else: no.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn is_fat(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: c is a valid NUL-terminated path and st a writable statfs.
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return false;
    }
    st.f_type as i64 == 0x4d44 // MSDOS_SUPER_MAGIC (vfat)
}

#[cfg(target_os = "macos")]
fn is_fat(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: c is a valid NUL-terminated path and st a writable statfs.
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return false;
    }
    // SAFETY: the kernel fills f_fstypename with a NUL-terminated name.
    let name = unsafe { std::ffi::CStr::from_ptr(st.f_fstypename.as_ptr()) };
    name.to_bytes() == b"msdos"
}

#[cfg(windows)]
fn is_fat(dir: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut root = [0u16; 1024];
    let mut fs_name = [0u16; 64];
    // SAFETY: NUL-terminated input; output buffers with their lengths.
    unsafe {
        if GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) == 0 {
            return false;
        }
        if GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        ) == 0
        {
            return false;
        }
    }
    let n = fs_name
        .iter()
        .position(|c| *c == 0)
        .unwrap_or(fs_name.len());
    let name = String::from_utf16_lossy(&fs_name[..n]);
    name.eq_ignore_ascii_case("FAT32") || name.eq_ignore_ascii_case("FAT")
}

#[cfg(not(any(unix, windows)))]
fn is_fat(_dir: &Path) -> bool {
    false
}

fn free_space(dest: &Path) -> Option<u64> {
    let mut p = Some(dest);
    while let Some(d) = p {
        if d.exists() {
            return fs4::available_space(d).ok();
        }
        p = d.parent();
    }
    None
}

#[cfg(unix)]
fn same_volume(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let existing = |p: &Path| {
        p.ancestors()
            .find(|x| x.exists())
            .and_then(|x| fs::metadata(x).ok())
    };
    match (existing(a), existing(b)) {
        (Some(x), Some(y)) => x.dev() == y.dev(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_volume(a: &Path, b: &Path) -> bool {
    let root = |p: &Path| {
        p.canonicalize()
            .ok()
            .or_else(|| {
                p.ancestors()
                    .find(|x| x.exists())
                    .and_then(|x| x.canonicalize().ok())
            })
            .and_then(|c| {
                c.components()
                    .next()
                    .map(|c| c.as_os_str().to_ascii_lowercase())
            })
    };
    matches!((root(a), root(b)), (Some(x), Some(y)) if x == y)
}

pub(crate) fn file_crc(p: &Path) -> std::io::Result<u32> {
    let mut f = File::open(p)?;
    let mut h = crc32fast::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize())
}

// ---------------------------------------------------------------- execute

#[derive(Debug, Clone, Serialize)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "type"
)]
pub enum ImportEvent {
    Started {
        games: usize,
        bytes: u64,
    },
    Progress {
        done_bytes: u64,
        total_bytes: u64,
        current: String,
    },
    ItemDone {
        id: usize,
        name: String,
        ok: bool,
        message: String,
    },
    Finished {
        summary: ImportSummary,
    },
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ImportSummary {
    pub imported: usize,
    pub already_there: usize,
    pub failed: usize,
    pub skipped: usize,
    pub bytes: u64,
    pub cancelled: bool,
    /// System folders that received games (for scraping straight after).
    pub folders: Vec<PathBuf>,
    pub errors: Vec<String>,
    /// This run's record, for "Undo this import" (None if it couldn't be kept).
    pub undo_id: Option<String>,
}

/// Copy or move the planned games. `assign` sets the console for items the
/// user chose manually (id → system id); `exclude` lists items the user unticked.
pub fn execute(
    plan: &ImportPlan,
    assign: &HashMap<usize, String>,
    exclude: &HashSet<usize>,
    cancel: &AtomicBool,
    progress: &dyn Fn(ImportEvent),
) -> ImportSummary {
    execute_logged(plan, assign, exclude, cancel, progress, None)
}

/// Like `execute`, keeping a record of the run in `log_dir` so it can be undone
/// (and cleaned up after a crash): see `importlog.rs`.
pub fn execute_logged(
    plan: &ImportPlan,
    assign: &HashMap<usize, String>,
    exclude: &HashSet<usize>,
    cancel: &AtomicBool,
    progress: &dyn Fn(ImportEvent),
    log_dir: Option<&Path>,
) -> ImportSummary {
    let folders = existing_folders(&plan.dest);
    let mut work: Vec<ImportItem> = Vec::new();
    let mut sum = ImportSummary::default();
    for it in &plan.items {
        if exclude.contains(&it.id) {
            sum.skipped += 1;
            continue;
        }
        let mut it = it.clone();
        if let Some(s) = assign.get(&it.id) {
            if s == PC_ID || systems::by_id(s).is_some() {
                it.system = Some(s.clone());
                it.dest_folder = Some(folders.get(s).cloned().unwrap_or_else(|| s.clone()));
                let was_unknown = it.state == ItemState::NeedsSystem;
                if was_unknown {
                    it.state = ItemState::Ready;
                    check_destination(&plan.dest, &mut it);
                }
                if was_unknown || !it.unzip.is_empty() {
                    // Checks the preview could only make once the console was known.
                    let main_ext = it
                        .unzip
                        .first()
                        .map(|e| ext_of(Path::new(&e.name)))
                        .unwrap_or_default();
                    if let Some(sys) = systems::by_id(s) {
                        if !main_ext.is_empty()
                            && !sys.extensions.contains(&main_ext.as_str())
                            && it.state == ItemState::Ready
                        {
                            it.state = ItemState::Skipped(format!(
                                "this zip holds a .{main_ext} disc image, which {} can't use",
                                sys.name
                            ));
                        }
                    }
                    if it.state == ItemState::Ready
                        && biggest_file(&it) > FAT32_MAX
                        && size_limit(&plan.dest).is_some()
                    {
                        it.state = ItemState::Skipped(
                            "too big for this FAT32 drive (a file of 4 GB or more)".into(),
                        );
                    }
                }
            }
        }
        match it.state {
            ItemState::Ready => work.push(it),
            ItemState::AlreadyThere => sum.already_there += 1,
            _ => sum.skipped += 1,
        }
    }
    let total: u64 = work.iter().map(|i| i.size).sum();
    progress(ImportEvent::Started {
        games: work.len(),
        bytes: total,
    });

    // Re-check space right before writing (things may have changed since the preview).
    let needed: u64 = work
        .iter()
        .filter(|i| {
            !(plan.mode == Mode::Move && i.unzip.is_empty() && same_volume(&i.files[0], &plan.dest))
        })
        .map(|i| i.size)
        .sum();
    if let Some(free) = free_space(&plan.dest) {
        if needed > 0 && free < needed.saturating_add(SPACE_MARGIN) {
            sum.errors.push(format!(
                "Not enough space: needs {}, only {} free. Nothing was changed.",
                crate::archive::human(needed + SPACE_MARGIN),
                crate::archive::human(free)
            ));
            sum.failed = work.len();
            progress(ImportEvent::Finished {
                summary: sum.clone(),
            });
            return sum;
        }
    }

    let mut rec = match log_dir.filter(|_| !work.is_empty()) {
        Some(d) => {
            match crate::importlog::Recorder::start(d, plan.mode == Mode::Move, &plan.dest) {
                Ok(r) => Some(r),
                Err(e) => {
                    sum.errors.push(format!(
                        "Couldn't keep a record of this import, so it can't be undone later ({e})"
                    ));
                    None
                }
            }
        }
        None => None,
    };
    sum.undo_id = rec
        .as_ref()
        .and_then(|r| r.path.file_stem().map(|s| s.to_string_lossy().into_owned()));
    let mut done_bytes = 0u64;
    let mut folders_used: Vec<PathBuf> = Vec::new();
    for it in &work {
        if cancel.load(Ordering::Relaxed) {
            sum.cancelled = true;
            break;
        }
        let t = targets(&plan.dest, it);
        if let Some(r) = rec.as_mut() {
            let began = if it.unzip.is_empty() {
                r.begin(&it.name, &begin_pairs(&it.files, &t))
            } else {
                // Unzipped files: what each must be, so a cut-off import can
                // remove exactly those (they weren't there before).
                let (pairs, checks): (Vec<_>, Vec<_>) = it
                    .unzip
                    .iter()
                    .zip(&t)
                    .filter(|(_, to)| !to.exists())
                    .map(|(e, to)| ((it.files[0].clone(), to.clone()), (e.size, e.crc)))
                    .unzip();
                r.begin_unzip(&it.name, &pairs, &checks)
            };
            if let Err(e) = began {
                sum.errors.push(format!(
                    "Stopped: couldn't write the import record ({e}). Nothing more was changed."
                ));
                break;
            }
        }
        let res = transfer_item(it, &t, plan.mode, cancel, &mut |n| {
            done_bytes += n;
            progress(ImportEvent::Progress {
                done_bytes,
                total_bytes: total,
                current: it.name.clone(),
            });
        });
        if let Some(r) = rec.as_mut() {
            let _ = match &res {
                Ok(ops) => r.done(&it.name, ops.clone()),
                Err(_) => r.failed(&it.name),
            };
        }
        match res {
            Ok(_) => {
                sum.imported += 1;
                sum.bytes += it.size;
                if let Some(dir) = t[0].parent() {
                    if !folders_used.iter().any(|f| f == dir) {
                        folders_used.push(dir.to_path_buf());
                    }
                }
                progress(ImportEvent::ItemDone {
                    id: it.id,
                    name: it.name.clone(),
                    ok: true,
                    message: format!(
                        "{} → {}/{}",
                        if !it.unzip.is_empty() {
                            "Unzipped (the zip is kept)"
                        } else if plan.mode == Mode::Move {
                            "Moved"
                        } else {
                            "Copied"
                        },
                        it.dest_folder.clone().unwrap_or_default(),
                        it.dest_name
                    ),
                });
            }
            Err(e) => {
                sum.failed += 1;
                let msg = format!("{}: {e}", it.name);
                sum.errors.push(msg.clone());
                progress(ImportEvent::ItemDone {
                    id: it.id,
                    name: it.name.clone(),
                    ok: false,
                    message: msg,
                });
            }
        }
    }
    sum.folders = folders_used;
    if let Some(r) = rec {
        let _ = r.finish();
    }
    progress(ImportEvent::Finished {
        summary: sum.clone(),
    });
    sum
}

/// Copy/move every file of one game. All-or-nothing: if any file fails, the
/// copies already made for this game are removed and the originals are kept.
/// The files a game is about to write, for the import record. One already in
/// the library is left as it is by the import, so it's left out here and a
/// recovery after a crash can never touch it.
fn begin_pairs(files: &[PathBuf], targets: &[PathBuf]) -> Vec<(PathBuf, PathBuf)> {
    files
        .iter()
        .cloned()
        .zip(targets.iter().cloned())
        .filter(|(a, b)| a != b && !b.exists())
        .collect()
}

fn transfer_item(
    it: &ImportItem,
    targets: &[PathBuf],
    mode: Mode,
    cancel: &AtomicBool,
    on_bytes: &mut dyn FnMut(u64),
) -> anyhow::Result<Vec<crate::importlog::FileOp>> {
    if !it.unzip.is_empty() {
        // A zipped disc game: unpacked, never moved — the zip stays as it is.
        let zip = &it.files[0];
        let written = crate::archive::unpack_entries(zip, &it.unzip, targets, cancel, on_bytes)?;
        return Ok(written
            .into_iter()
            .map(|to| crate::importlog::FileOp {
                from: zip.clone(),
                size: fs::metadata(&to).map(|m| m.len()).unwrap_or(0),
                mtime: crate::importlog::mtime(&to),
                to,
                moved: false,
                unzipped: true,
            })
            .collect());
    }
    let mut written: Vec<PathBuf> = Vec::new();
    let mut renamed: Vec<(PathBuf, PathBuf)> = Vec::new();
    let result = (|| -> anyhow::Result<()> {
        for (src, dst) in it.files.iter().zip(targets) {
            if src == dst {
                continue;
            }
            if dst.exists() {
                // Identical file already there (checked in the plan) → nothing to do.
                if fs::metadata(dst)?.len() == fs::metadata(src)?.len()
                    && file_crc(dst)? == file_crc(src)?
                {
                    continue;
                }
                anyhow::bail!("{} already exists — not overwritten", dst.display());
            }
            if let Some(d) = dst.parent() {
                fs::create_dir_all(d)?;
            }
            if mode == Mode::Move && crate::paths::rename_new(src, dst).is_ok() {
                // Same drive: an instant, safe rename.
                renamed.push((src.clone(), dst.clone()));
                on_bytes(fs::metadata(dst).map(|m| m.len()).unwrap_or(0));
                continue;
            }
            copy_verified(src, dst, cancel, on_bytes)?;
            written.push(dst.clone());
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            let mut ops = Vec::new();
            for (src, dst) in it.files.iter().zip(targets) {
                let was_renamed = renamed.iter().any(|(_, d)| d == dst);
                let was_written = written.contains(dst);
                if !was_renamed && !was_written {
                    continue; // already there, untouched
                }
                // Originals are removed only once every copy is verified, and
                // only while that copy is still there, whole.
                let copy_ok = || {
                    fs::metadata(dst)
                        .is_ok_and(|d| fs::metadata(src).is_ok_and(|s| s.len() == d.len()))
                };
                let moved = was_renamed
                    || (mode == Mode::Move && copy_ok() && fs::remove_file(src).is_ok());
                ops.push(crate::importlog::FileOp {
                    from: src.clone(),
                    to: dst.clone(),
                    moved,
                    size: fs::metadata(dst).map(|m| m.len()).unwrap_or(0),
                    mtime: crate::importlog::mtime(dst),
                    unzipped: false,
                });
            }
            Ok(ops)
        }
        Err(e) => {
            for w in &written {
                let _ = fs::remove_file(w);
            }
            for (src, dst) in renamed.iter().rev() {
                let _ = crate::paths::rename_new(dst, src);
            }
            Err(e)
        }
    }
}

/// Stream-copy to `<dst>.part`, flush to disk, read it back and compare CRCs,
/// then rename into place. A half-written file never appears under the real name.
fn copy_verified(
    src: &Path,
    dst: &Path,
    cancel: &AtomicBool,
    on_bytes: &mut dyn FnMut(u64),
) -> anyhow::Result<()> {
    let part = {
        let mut s = dst.as_os_str().to_owned();
        s.push(".part");
        PathBuf::from(s)
    };
    let mut input = File::open(src)?;
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)?;
    let mut h = crc32fast::Hasher::new();
    let mut buf = vec![0u8; 4 << 20];
    let res = (|| -> anyhow::Result<u32> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                anyhow::bail!("cancelled");
            }
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
            out.write_all(&buf[..n])?;
            on_bytes(n as u64);
        }
        out.sync_all()?;
        Ok(h.clone().finalize())
    })();
    drop(out);
    let src_crc = match res {
        Ok(c) => c,
        Err(e) => {
            let _ = fs::remove_file(&part);
            return Err(e);
        }
    };
    let copy_crc = file_crc(&part)?;
    if copy_crc != src_crc {
        let _ = fs::remove_file(&part);
        anyhow::bail!("the copy didn't match the original (drive or cable problem?) — removed");
    }
    if let Err(e) = crate::paths::rename_new(&part, dst) {
        let _ = fs::remove_file(&part);
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            anyhow::bail!("{} appeared while copying — not overwritten", dst.display());
        }
        return Err(e.into());
    }
    Ok(())
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn gba_rom() -> Vec<u8> {
        let mut r = vec![0u8; 0x200];
        r[0xA0..0xAC].copy_from_slice(b"TESTGAME\0\0\0\0");
        r[0xAC..0xB0].copy_from_slice(b"ATST");
        r[0xB0..0xB2].copy_from_slice(b"01");
        r[0xB2] = 0x96;
        let c = r[0xA0..=0xBC]
            .iter()
            .fold(0u8, |a, &b| a.wrapping_sub(b))
            .wrapping_sub(0x19);
        r[0xBD] = c;
        r
    }

    fn gb_rom(color: bool) -> Vec<u8> {
        let mut r = vec![0u8; 0x8000];
        r[0x134..0x13C].copy_from_slice(b"TESTGAME");
        if color {
            r[0x143] = 0x80;
        }
        let x = r[0x134..=0x14C]
            .iter()
            .fold(0u8, |x, &b| x.wrapping_sub(b).wrapping_sub(1));
        r[0x14D] = x;
        r
    }

    fn snes_rom(copier: bool) -> Vec<u8> {
        let mut r = vec![0u8; 0x8000 * 4];
        let h = 0x7FC0;
        r[h..h + 21].copy_from_slice(b"TEST GAME            ");
        let sum: u16 = 0x1234;
        r[h + 0x1C..h + 0x1E].copy_from_slice(&(!sum).to_le_bytes());
        r[h + 0x1E..h + 0x20].copy_from_slice(&sum.to_le_bytes());
        if copier {
            let mut v = vec![0u8; 512];
            v.extend(r);
            v
        } else {
            r
        }
    }

    fn nds_rom() -> Vec<u8> {
        let mut r = vec![0u8; 0x200];
        r[0..9].copy_from_slice(b"TESTGAME\0");
        r[0x0C..0x10].copy_from_slice(b"ATSE");
        let crc = crc16_modbus(&r[..0x15E]);
        r[0x15E..0x160].copy_from_slice(&crc.to_le_bytes());
        r
    }

    #[test]
    fn events_use_the_names_the_app_expects() {
        let e = ImportEvent::Progress {
            done_bytes: 1,
            total_bytes: 2,
            current: "x".into(),
        };
        let j = serde_json::to_value(&e).unwrap();
        assert_eq!(j["type"], "progress");
        assert_eq!(j["doneBytes"], 1);
        let st = serde_json::to_value(ItemState::NeedsSystem).unwrap();
        assert_eq!(st["kind"], "needs-system");
        let c = serde_json::to_value(ItemState::Conflict("a".into())).unwrap();
        assert_eq!(c["detail"], "a");
    }

    #[test]
    fn cartridge_headers() {
        let d = |r: &[u8]| detect_cart(r, r.len() as u64).map(|g| g.system);
        assert_eq!(d(b"NES\x1a\x02\x01rest-of-rom"), Some("nes"));
        assert_eq!(d(&[0x80, 0x37, 0x12, 0x40, 0, 0]), Some("n64"));
        assert_eq!(d(&[0x37, 0x80, 0x40, 0x12, 0, 0]), Some("n64"));
        assert_eq!(d(&gba_rom()), Some("gba"));
        assert_eq!(d(&gb_rom(false)), Some("gb"));
        assert_eq!(d(&gb_rom(true)), Some("gbc"));
        assert_eq!(d(&snes_rom(false)), Some("snes"));
        assert_eq!(d(&snes_rom(true)), Some("snes"));
        assert_eq!(d(&nds_rom()), Some("nds"));
        let mut md = vec![0u8; 0x200];
        md[0x100..0x110].copy_from_slice(b"SEGA MEGA DRIVE ");
        assert_eq!(d(&md), Some("megadrive"));
        // Random bytes are not claimed by anything.
        let junk: Vec<u8> = (0..0x10200u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        assert_eq!(d(&junk), None);
    }

    fn write(p: &Path, b: &[u8]) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, b).unwrap();
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn plans_a_messy_folder() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("Downloads");
        let dest = t.path().join("ROMs");
        fs::create_dir_all(dest.join("Nintendo 64")).unwrap(); // existing folder gets reused
        write(&src.join("random/mystery.bin"), &{
            let mut v = vec![0u8; 0x400];
            v[0x100..0x104].copy_from_slice(b"SEGA");
            v
        });
        write(&src.join("weird name.dat2"), b"x"); // unknown type → needs a console
        write(&src.join("Some Game (USA).sfc"), &snes_rom(false));
        write(&src.join("renamed.gba"), &gb_rom(false)); // header beats extension
        write(
            &src.join("Mario 64.z64"),
            &[0x80, 0x37, 0x12, 0x40, 1, 2, 3, 4],
        );
        write(&src.join("PS2 Games/Some Disc.chd"), b"MComprHD-not-really");
        write(
            &src.join("Game (Disc 1).cue"),
            b"FILE \"Game (Disc 1).bin\" BINARY\n",
        );
        write(&src.join("Game (Disc 1).bin"), b"track data");
        write(&src.join("Broken.cue"), b"FILE \"Broken.bin\" BINARY\n");
        write(&src.join("scph1001.bin"), b"bios");
        write(&src.join("readme.txt"), b"hi");
        write(&src.join("empty.gba"), b"");
        let p = rt()
            .block_on(plan(
                std::slice::from_ref(&src),
                &dest,
                &ImportOptions::default(),
                None,
            ))
            .unwrap();
        let get = |n: &str| {
            p.items
                .iter()
                .find(|i| i.name == n)
                .unwrap_or_else(|| panic!("{n} missing: {:#?}", p.items))
        };
        assert_eq!(get("mystery.bin").system.as_deref(), Some("megadrive"));
        assert_eq!(get("mystery.bin").confidence, Confidence::Sure);
        assert_eq!(get("Some Game (USA).sfc").system.as_deref(), Some("snes"));
        assert_eq!(get("renamed.gba").system.as_deref(), Some("gb"));
        assert_eq!(
            get("Mario 64.z64").dest_folder.as_deref(),
            Some("Nintendo 64")
        );
        assert_eq!(get("Some Disc.chd").system.as_deref(), Some("ps2"));
        assert!(get("Some Disc.chd").reason.contains("PS2 Games"));
        assert_eq!(get("weird name.dat2").state, ItemState::NeedsSystem);
        assert_eq!(
            get("Game (Disc 1).cue").files.len(),
            2,
            "cue + bin travel together"
        );
        assert!(!p.items.iter().any(|i| i.name == "Game (Disc 1).bin"));
        assert!(matches!(get("Broken.cue").state, ItemState::Skipped(_)));
        assert!(matches!(get("scph1001.bin").state, ItemState::Skipped(_)));
        assert!(!p
            .items
            .iter()
            .any(|i| i.name == "readme.txt" || i.name == "empty.gba"));
        assert_eq!(p.ignored_files, 1);
        assert!(p.notes.iter().any(|n| n.contains("empty")));
    }

    #[test]
    fn copies_verifies_and_never_overwrites() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("in");
        let dest = t.path().join("ROMs");
        write(&src.join("A.sfc"), &snes_rom(false));
        write(&src.join("B.gba"), &gba_rom());
        write(&src.join("C.nes"), b"NES\x1a original");
        write(&dest.join("nes/C.nes"), b"NES\x1a something else");
        let p = rt()
            .block_on(plan(
                std::slice::from_ref(&src),
                &dest,
                &ImportOptions::default(),
                None,
            ))
            .unwrap();
        assert!(matches!(
            p.items.iter().find(|i| i.name == "C.nes").unwrap().state,
            ItemState::Conflict(_)
        ));
        let s = execute(
            &p,
            &HashMap::new(),
            &HashSet::new(),
            &AtomicBool::new(false),
            &|_| {},
        );
        assert_eq!(s.imported, 2, "{s:?}");
        assert_eq!(fs::read(dest.join("snes/A.sfc")).unwrap(), snes_rom(false));
        assert_eq!(fs::read(dest.join("gba/B.gba")).unwrap(), gba_rom());
        assert_eq!(
            fs::read(dest.join("nes/C.nes")).unwrap(),
            b"NES\x1a something else"
        );
        assert!(src.join("A.sfc").exists(), "copy mode keeps originals");
        // Running again: everything is already there.
        let p2 = rt()
            .block_on(plan(
                std::slice::from_ref(&src),
                &dest,
                &ImportOptions::default(),
                None,
            ))
            .unwrap();
        assert!(p2
            .items
            .iter()
            .filter(|i| i.name != "C.nes")
            .all(|i| i.state == ItemState::AlreadyThere));
        // No leftovers.
        let parts: Vec<_> = walkdir_all(&dest)
            .into_iter()
            .filter(|p| p.to_string_lossy().ends_with(".part"))
            .collect();
        assert!(parts.is_empty());
    }

    fn plan_of(src: &Path, dest: &Path, mode: Mode) -> ImportPlan {
        let opts = ImportOptions {
            mode,
            ..ImportOptions::default()
        };
        rt().block_on(plan(
            std::slice::from_ref(&src.to_path_buf()),
            dest,
            &opts,
            None,
        ))
        .unwrap()
    }

    fn snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut v: Vec<_> = walkdir_all(root)
            .into_iter()
            .filter(|p| p.is_file())
            .map(|p| {
                (
                    p.strip_prefix(root).unwrap().to_path_buf(),
                    fs::read(&p).unwrap(),
                )
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn undo_a_move_puts_everything_back_exactly() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest, log) = (
            t.path().join("in"),
            t.path().join("ROMs"),
            t.path().join("log"),
        );
        write(&src.join("A.sfc"), &snes_rom(false));
        write(&src.join("sub/B.gba"), &gba_rom());
        write(&src.join("ünïcødé 🎮 game.nes"), b"NES\x1a unicode");
        let before = snapshot(&src);
        let p = plan_of(&src, &dest, Mode::Move);
        let s = execute_logged(
            &p,
            &HashMap::new(),
            &HashSet::new(),
            &AtomicBool::new(false),
            &|_| {},
            Some(&log),
        );
        assert_eq!(s.imported, 3, "{s:?}");
        assert!(!src.join("A.sfc").exists(), "moved");
        let id = s.undo_id.clone().unwrap();
        let runs = crate::importlog::runs(&log);
        assert_eq!(
            (
                runs[0].games,
                runs[0].files,
                runs[0].finished,
                runs[0].moving
            ),
            (3, 3, true, true)
        );

        let r = crate::importlog::undo(&log, &id).unwrap();
        assert_eq!((r.moved_back, r.kept.len()), (3, 0), "{r:?}");
        assert_eq!(snapshot(&src), before, "every file back, byte for byte");
        assert!(
            snapshot(&dest).is_empty(),
            "nothing left in the ROMs folder"
        );
        assert!(
            !dest.join("snes").exists(),
            "folders the import made are tidied away"
        );
        assert!(
            crate::importlog::undo(&log, &id).is_err(),
            "can't undo twice"
        );
        assert!(crate::importlog::runs(&log)[0].undone);
    }

    #[test]
    fn undo_keeps_your_folders_copies_of_changed_originals_and_unplugged_sources() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest, log) = (
            t.path().join("in"),
            t.path().join("ROMs"),
            t.path().join("log"),
        );
        let run = |mode| {
            let p = plan_of(&src, &dest, mode);
            execute_logged(
                &p,
                &HashMap::new(),
                &HashSet::new(),
                &AtomicBool::new(false),
                &|_| {},
                Some(&log),
            )
        };
        // Your own empty console folder (ES-DE makes these) is already there.
        fs::create_dir_all(dest.join("nes")).unwrap();
        write(&src.join("A.nes"), b"NES\x1a a");
        write(&src.join("B.gba"), &gba_rom());
        let s = run(Mode::Copy);
        assert_eq!(s.imported, 2, "{s:?}");
        // You patch an original afterwards (same size): its copy is the only
        // copy of the old version now, so undo keeps it.
        fs::write(src.join("A.nes"), b"NES\x1a b").unwrap();
        let r = crate::importlog::undo(&log, &s.undo_id.unwrap()).unwrap();
        assert!(dest.join("nes/A.nes").exists(), "{r:?}");
        assert!(
            !dest.join("gba").exists(),
            "the folder RomStacker made is tidied"
        );
        assert!(dest.join("nes").is_dir(), "your own folder stays");

        // A move from a drive that's unplugged when you undo.
        let usb = t.path().join("usb");
        write(&usb.join("games/C.nes"), b"NES\x1a c");
        let p = plan_of(&usb, &dest, Mode::Move);
        let s = execute_logged(
            &p,
            &HashMap::new(),
            &HashSet::new(),
            &AtomicBool::new(false),
            &|_| {},
            Some(&log),
        );
        assert_eq!(s.imported, 1);
        fs::rename(&usb, t.path().join("usb-unplugged")).unwrap();
        let r = crate::importlog::undo(&log, &s.undo_id.unwrap()).unwrap();
        assert!(dest.join("nes/C.nes").exists(), "left in the library");
        assert!(!usb.exists(), "the drive's folder isn't rebuilt");
        assert!(r.kept.iter().any(|k| k.contains("connected")), "{r:?}");
    }

    #[test]
    fn undo_a_copy_removes_only_unchanged_copies_and_never_overwrites() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest, log) = (
            t.path().join("in"),
            t.path().join("ROMs"),
            t.path().join("log"),
        );
        write(&src.join("A.sfc"), &snes_rom(false));
        write(&src.join("B.gba"), &gba_rom());
        write(&src.join("C.nes"), b"NES\x1a c");
        write(
            &dest.join("snes/Keep me.sfc"),
            b"already in the ROMs folder",
        );
        let p = plan_of(&src, &dest, Mode::Copy);
        let s = execute_logged(
            &p,
            &HashMap::new(),
            &HashSet::new(),
            &AtomicBool::new(false),
            &|_| {},
            Some(&log),
        );
        assert_eq!(s.imported, 3);
        // You edit one copy afterwards (e.g. patch it): undo keeps it.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(dest.join("gba/B.gba"), b"patched by you").unwrap();
        // You delete one original: its copy is kept.
        fs::remove_file(src.join("C.nes")).unwrap();
        let r = crate::importlog::undo(&log, &s.undo_id.unwrap()).unwrap();
        assert_eq!(r.copies_removed, 1, "{r:?}");
        assert!(!dest.join("snes/A.sfc").exists());
        assert_eq!(fs::read(dest.join("gba/B.gba")).unwrap(), b"patched by you");
        assert!(dest.join("nes/C.nes").exists(), "only copy left of C: kept");
        assert_eq!(r.kept.len(), 2, "{r:?}");
        assert!(r
            .kept
            .iter()
            .any(|k| k.contains("changed since the import")));
        assert!(r
            .kept
            .iter()
            .any(|k| k.contains("original") && k.contains("gone")));
        assert_eq!(
            fs::read(dest.join("snes/Keep me.sfc")).unwrap(),
            b"already in the ROMs folder"
        );
        assert!(
            src.join("A.sfc").exists() && src.join("B.gba").exists(),
            "originals untouched"
        );
    }

    #[test]
    fn undo_never_overwrites_a_file_back_at_the_original_place() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest, log) = (
            t.path().join("in"),
            t.path().join("ROMs"),
            t.path().join("log"),
        );
        write(&src.join("A.sfc"), &snes_rom(false));
        let p = plan_of(&src, &dest, Mode::Move);
        let s = execute_logged(
            &p,
            &HashMap::new(),
            &HashSet::new(),
            &AtomicBool::new(false),
            &|_| {},
            Some(&log),
        );
        write(&src.join("A.sfc"), b"a new file with the same name");
        let r = crate::importlog::undo(&log, &s.undo_id.unwrap()).unwrap();
        assert_eq!(r.moved_back, 0);
        assert_eq!(
            fs::read(src.join("A.sfc")).unwrap(),
            b"a new file with the same name"
        );
        assert_eq!(
            fs::read(dest.join("snes/A.sfc")).unwrap(),
            snes_rom(false),
            "both survive"
        );
    }

    #[test]
    fn an_import_that_is_still_running_is_never_recovered_or_undone() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest, log) = (
            t.path().join("in"),
            t.path().join("ROMs"),
            t.path().join("log"),
        );
        write(&src.join("Game.cue"), b"FILE \"Game.bin\" BINARY\n");
        let cue_to = dest.join("psx/Game.cue");
        let mut rec = crate::importlog::Recorder::start(&log, true, &dest).unwrap();
        rec.begin("Game.cue", &[(src.join("Game.cue"), cue_to.clone())])
            .unwrap();
        // The copy is finished; the original is about to be removed.
        write(&cue_to, b"FILE \"Game.bin\" BINARY\n");
        // A second RomStacker starts now: it must leave this import alone.
        assert!(crate::importlog::recover(&log).is_empty());
        assert!(cue_to.exists(), "the running import's copy is untouched");
        let id = crate::importlog::runs(&log)
            .first()
            .map(|r| r.id.clone())
            .unwrap_or_else(|| {
                // (Windows can't read a locked record: take the id from the name.)
                rec.path.file_stem().unwrap().to_string_lossy().into_owned()
            });
        let e = crate::importlog::undo(&log, &id).unwrap_err().to_string();
        assert!(e.contains("still running"), "{e}");
        // It crashes (the lock goes with it): now it is rolled back.
        drop(rec);
        assert_eq!(crate::importlog::recover(&log).len(), 1);
        assert!(!cue_to.exists() && src.join("Game.cue").exists());
    }

    #[test]
    fn recovery_never_removes_a_file_that_was_already_in_the_library() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest, log) = (
            t.path().join("in"),
            t.path().join("ROMs"),
            t.path().join("log"),
        );
        // A disc game whose .bin is already in the library (identical), copied
        // from a folder that's kept: the crash hits while the .cue is copying.
        let bin = vec![7u8; 300_000];
        write(&src.join("Game.cue"), b"FILE \"Game.bin\" BINARY\n");
        write(&src.join("Game.bin"), &bin);
        let (cue_to, bin_to) = (dest.join("psx/Game.cue"), dest.join("psx/Game.bin"));
        write(&bin_to, &bin);
        let mut rec = crate::importlog::Recorder::start(&log, false, &dest).unwrap();
        let pairs = begin_pairs(
            &[src.join("Game.cue"), src.join("Game.bin")],
            &[cue_to.clone(), bin_to.clone()],
        );
        assert_eq!(pairs, vec![(src.join("Game.cue"), cue_to.clone())]);
        rec.begin("Game.cue", &pairs).unwrap();
        fs::copy(src.join("Game.cue"), &cue_to).unwrap();
        drop(rec); // power cut
        crate::importlog::recover(&log);
        assert!(!cue_to.exists(), "the half-imported file is rolled back");
        assert_eq!(
            fs::read(&bin_to).unwrap(),
            bin,
            "the library's own file stays"
        );
        assert!(src.join("Game.cue").exists() && src.join("Game.bin").exists());
    }

    #[test]
    fn a_crash_midway_is_rolled_back_next_time() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest, log) = (
            t.path().join("in"),
            t.path().join("ROMs"),
            t.path().join("log"),
        );
        // A disc game: two files. The crash hits after the first was moved and
        // while the second was half-copied (cross-drive copy).
        write(
            &src.join("Game.cue"),
            b"FILE \"Game.bin\" BINARY\n  TRACK 01 MODE2/2352\n    INDEX 01 00:00:00\n",
        );
        write(&src.join("Game.bin"), &vec![7u8; 300_000]);
        write(&src.join("A.sfc"), &snes_rom(false));
        let before = snapshot(&src);
        let mut rec = crate::importlog::Recorder::start(&log, true, &dest).unwrap();
        // A finished game first.
        let a_to = dest.join("snes/A.sfc");
        fs::create_dir_all(a_to.parent().unwrap()).unwrap();
        fs::rename(src.join("A.sfc"), &a_to).unwrap();
        rec.done(
            "A.sfc",
            vec![crate::importlog::FileOp {
                from: src.join("A.sfc"),
                to: a_to.clone(),
                moved: true,
                size: fs::metadata(&a_to).unwrap().len(),
                mtime: crate::importlog::mtime(&a_to),
                unzipped: false,
            }],
        )
        .unwrap();
        // Then the cut-off one.
        let (cue_to, bin_to) = (dest.join("psx/Game.cue"), dest.join("psx/Game.bin"));
        rec.begin(
            "Game.cue",
            &[
                (src.join("Game.cue"), cue_to.clone()),
                (src.join("Game.bin"), bin_to.clone()),
            ],
        )
        .unwrap();
        fs::create_dir_all(dest.join("psx")).unwrap();
        fs::rename(src.join("Game.cue"), &cue_to).unwrap();
        fs::write(dest.join("psx/Game.bin.part"), vec![7u8; 1000]).unwrap();
        drop(rec); // power cut: no "done", no "finished"; plus a torn half line
        let path = fs::read_dir(&log).unwrap().next().unwrap().unwrap().path();
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"op\":\"do")
            .unwrap();

        let runs = crate::importlog::runs(&log);
        assert_eq!(runs[0].interrupted.as_deref(), Some("Game.cue"));
        let fixed = crate::importlog::recover(&log);
        assert_eq!(fixed.len(), 1);
        assert_eq!(fixed[0].0, "Game.cue");
        assert!(
            src.join("Game.cue").exists() && src.join("Game.bin").exists(),
            "the cut-off game is whole where it was"
        );
        assert!(
            !dest.join("psx/Game.bin.part").exists() && !cue_to.exists(),
            "no half-written leftovers"
        );
        assert!(a_to.exists(), "the finished game stays imported");
        assert!(
            crate::importlog::recover(&log).is_empty(),
            "nothing left to recover"
        );
        // And the whole run can still be undone.
        let id = runs[0].id.clone();
        crate::importlog::undo(&log, &id).unwrap();
        assert_eq!(snapshot(&src), before);
    }

    #[test]
    fn a_game_too_big_for_a_fat32_drive_is_flagged_in_the_preview() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest) = (t.path().join("in"), t.path().join("ROMs"));
        write(&src.join("Small.nes"), b"NES\x1a small");
        write(&src.join("Huge.nes"), b"NES\x1a huge");
        // Over 4 GB without writing it: a sparse file.
        fs::OpenOptions::new()
            .write(true)
            .open(src.join("Huge.nes"))
            .unwrap()
            .set_len(FAT32_MAX + 2)
            .unwrap();
        let state =
            |p: &ImportPlan, n: &str| p.items.iter().find(|i| i.name == n).unwrap().state.clone();
        TEST_LIMIT.with(|c| c.set(Some(Some(FAT32_MAX))));
        let p = plan_of(&src, &dest, Mode::Copy);
        TEST_LIMIT.with(|c| c.set(None));
        assert_eq!(state(&p, "Small.nes"), ItemState::Ready);
        match state(&p, "Huge.nes") {
            ItemState::Skipped(why) => {
                assert!(why.contains("FAT32") && why.contains("exFAT"), "{why}")
            }
            s => panic!("{s:?}"),
        }
        assert!(p.needed_bytes < 1 << 20, "the huge game isn't counted");
        // A drive without the limit takes it.
        TEST_LIMIT.with(|c| c.set(Some(None)));
        let p = plan_of(&src, &dest, Mode::Copy);
        TEST_LIMIT.with(|c| c.set(None));
        assert_eq!(state(&p, "Huge.nes"), ItemState::Ready);
    }

    #[test]
    fn an_ordinary_drive_is_not_taken_for_fat32() {
        let t = tempfile::tempdir().unwrap();
        assert!(!is_fat(t.path()));
        assert_eq!(size_limit(&t.path().join("not/made/yet")), None);
    }

    #[test]
    fn same_names_both_survive_and_true_duplicates_import_once() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest) = (t.path().join("in"), t.path().join("ROMs"));
        write(&src.join("a/Same Name.nes"), b"NES\x1a first");
        write(&src.join("b/Same Name.nes"), b"NES\x1a second, different");
        write(
            &src.join("c/same name.NES"),
            b"NES\x1a third, different again",
        );
        write(&src.join("d/Twice.nes"), b"NES\x1a twice");
        write(&src.join("e/Twice.nes"), b"NES\x1a twice");
        let p = plan_of(&src, &dest, Mode::Copy);
        let names: HashSet<String> = p
            .items
            .iter()
            .filter(|i| i.state == ItemState::Ready)
            .map(|i| i.dest_name.to_lowercase())
            .collect();
        assert!(
            names.contains("same name.nes")
                && names.contains("same name (2).nes")
                && names.contains("same name (3).nes"),
            "{names:?}"
        );
        let twice: Vec<_> = p.items.iter().filter(|i| i.name == "Twice.nes").collect();
        assert_eq!(
            twice.iter().filter(|i| i.state == ItemState::Ready).count(),
            1
        );
        assert_eq!(
            twice
                .iter()
                .filter(|i| i.state == ItemState::AlreadyThere)
                .count(),
            1
        );
        let s = execute(
            &p,
            &HashMap::new(),
            &HashSet::new(),
            &AtomicBool::new(false),
            &|_| {},
        );
        assert_eq!((s.imported, s.failed), (4, 0), "{s:?}");
        let mut got: Vec<Vec<u8>> = walkdir_all(&dest.join("nes"))
            .into_iter()
            .filter(|p| p.is_file())
            .map(|p| fs::read(p).unwrap())
            .collect();
        got.sort();
        assert_eq!(
            got.len(),
            4,
            "three different files + one copy of the duplicate"
        );
    }

    #[test]
    fn move_mode_and_manual_assignment() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("in");
        let dest = t.path().join("ROMs");
        write(&src.join("Game.cue"), b"FILE \"Game.bin\" BINARY\n");
        write(&src.join("Game.bin"), b"some disc data");
        write(&src.join("mystery.xyz"), b"???");
        let p = rt()
            .block_on(plan(
                std::slice::from_ref(&src),
                &dest,
                &ImportOptions {
                    mode: Mode::Move,
                    rename: false,
                },
                None,
            ))
            .unwrap();
        let cue = p.items.iter().find(|i| i.name == "Game.cue").unwrap();
        assert_eq!(cue.state, ItemState::NeedsSystem);
        let unk = p.items.iter().find(|i| i.name == "mystery.xyz").unwrap();
        let mut assign = HashMap::new();
        assign.insert(cue.id, "psx".to_string());
        let mut exclude = HashSet::new();
        exclude.insert(unk.id);
        let s = execute(&p, &assign, &exclude, &AtomicBool::new(false), &|_| {});
        assert_eq!(s.imported, 1, "{s:?}");
        assert!(dest.join("psx/Game.cue").exists() && dest.join("psx/Game.bin").exists());
        assert!(!src.join("Game.bin").exists(), "moved");
        assert!(src.join("mystery.xyz").exists(), "unticked item untouched");
        assert_eq!(s.folders, vec![dest.join("psx")]);
    }

    #[test]
    fn hostile_names_and_links_stay_inside() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("in");
        let dest = t.path().join("ROMs");
        write(
            &src.join("x.m3u"),
            b"../../../etc/passwd\n/abs/path.chd\nok.chd\n",
        );
        write(&src.join("ok.chd"), b"MComprHD");
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc", src.join("link")).unwrap();
        let p = rt()
            .block_on(plan(
                std::slice::from_ref(&src),
                &dest,
                &ImportOptions::default(),
                None,
            ))
            .unwrap();
        let m3u = p.items.iter().find(|i| i.name == "x.m3u").unwrap();
        assert!(m3u.files.iter().all(|f| f.starts_with(&src)));
        assert!(matches!(
            m3u.state,
            ItemState::Skipped(_) | ItemState::NeedsSystem
        ));
        assert!(p
            .items
            .iter()
            .all(|i| i.files.iter().all(|f| f.starts_with(&src))));
    }

    #[test]
    fn destination_inside_source_is_not_rescanned() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("stuff");
        let dest = src.join("ROMs");
        write(&src.join("A.sfc"), &snes_rom(false));
        write(&dest.join("snes/Old.sfc"), &snes_rom(true));
        let p = rt()
            .block_on(plan(
                std::slice::from_ref(&src),
                &dest,
                &ImportOptions::default(),
                None,
            ))
            .unwrap();
        assert_eq!(p.items.len(), 1);
    }

    #[test]
    fn cheats_and_game_lists_are_not_games() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("in");
        write(&src.join("Game.cht"), b";@@@@@ Game Title: x\n");
        write(
            &src.join("Super_Famicom.dat"),
            b"<?xml version=\"1.0\"?>\n<!DOCTYPE datafile PUBLIC \"x\">\n<datafile></datafile>",
        );
        write(&src.join("snes.dat"), b"clrmamepro (\n\tname \"x\"\n)\n");
        write(&src.join("A.sfc"), &snes_rom(false));
        let p = rt()
            .block_on(plan(
                std::slice::from_ref(&src),
                &t.path().join("ROMs"),
                &ImportOptions::default(),
                None,
            ))
            .unwrap();
        assert_eq!(p.items.len(), 1, "{:#?}", p.items);
        assert_eq!(p.ignored_files, 3);
    }

    #[test]
    fn relative_destination_still_gets_a_space_check() {
        let p = std::path::absolute(Path::new("ROMs-relative-test")).unwrap();
        assert!(p.is_absolute());
        assert!(
            free_space(&p).is_some(),
            "free space found via the parent folder"
        );
    }

    #[test]
    fn not_enough_space_changes_nothing() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("in");
        let dest = t.path().join("ROMs");
        write(&src.join("A.sfc"), &snes_rom(false));
        let mut p = rt()
            .block_on(plan(
                std::slice::from_ref(&src),
                &dest,
                &ImportOptions::default(),
                None,
            ))
            .unwrap();
        p.items[0].size = u64::MAX / 4; // pretend it's enormous
        let s = execute(
            &p,
            &HashMap::new(),
            &HashSet::new(),
            &AtomicBool::new(false),
            &|_| {},
        );
        assert_eq!(s.imported, 0);
        assert!(s.errors[0].contains("Not enough space"));
        assert!(!dest.join("snes").exists());
    }

    fn walkdir_all(p: &Path) -> Vec<PathBuf> {
        let mut v = Vec::new();
        if let Ok(rd) = fs::read_dir(p) {
            for e in rd.flatten() {
                if e.path().is_dir() {
                    v.extend(walkdir_all(&e.path()));
                } else {
                    v.push(e.path());
                }
            }
        }
        v
    }
    /// A made-up PS2 disc image (no real game): PVD, root folder, SYSTEM.CNF,
    /// then `pad` bytes of filler so it is bigger than the part we peek at.
    fn fake_ps2_iso(pad: usize) -> Vec<u8> {
        let mut iso = vec![0u8; 2048 * 20];
        let pvd = 16 * 2048;
        iso[pvd] = 1;
        iso[pvd + 1..pvd + 6].copy_from_slice(b"CD001");
        let root = pvd + 156;
        iso[root] = 34;
        iso[root + 2..root + 6].copy_from_slice(&18u32.to_le_bytes());
        iso[root + 10..root + 14].copy_from_slice(&2048u32.to_le_bytes());
        let d = 18 * 2048;
        let name = b"SYSTEM.CNF;1";
        iso[d] = (33 + name.len()) as u8;
        iso[d + 2..d + 6].copy_from_slice(&19u32.to_le_bytes());
        let content = b"BOOT2 = cdrom0:\\SLUS_999.99;1\nVER = 1.00\n";
        iso[d + 10..d + 14].copy_from_slice(&(content.len() as u32).to_le_bytes());
        iso[d + 32] = name.len() as u8;
        iso[d + 33..d + 33 + name.len()].copy_from_slice(name);
        iso[19 * 2048..19 * 2048 + content.len()].copy_from_slice(content);
        iso.extend((0..pad).map(|i| (i * 7 % 251) as u8));
        iso
    }

    fn make_zip(p: &Path, files: &[(&str, &[u8])]) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let mut w = zip::ZipWriter::new(File::create(p).unwrap());
        for (name, data) in files {
            w.start_file(
                *name,
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated),
            )
            .unwrap();
            w.write_all(data).unwrap();
        }
        w.finish().unwrap();
    }

    #[test]
    fn a_zipped_ps2_game_is_unzipped_into_the_library_and_the_zip_is_kept() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest, log) = (
            t.path().join("in"),
            t.path().join("ROMs"),
            t.path().join("log"),
        );
        // Bigger than the 16 MB we peek at, so the check really only sees the start.
        let iso = fake_ps2_iso(20 << 20);
        make_zip(
            &src.join("downloads/some-game-slus-99999.zip"),
            &[("Some Game (USA).iso", &iso), ("readme.txt", b"hi")],
        );
        let before = snapshot(&src);
        // Even in Move mode the zip is left where it is.
        let p = plan_of(&src, &dest, Mode::Move);
        let it = &p.items[0];
        assert_eq!(it.system.as_deref(), Some("ps2"), "{it:?}");
        assert_eq!(it.dest_name, "Some Game (USA).iso");
        assert_eq!(it.size, iso.len() as u64, "sizes count what comes out");
        assert_eq!(it.unzip.len(), 1, "the readme stays in the zip");
        assert!(it.reason.contains("unzipped"), "{}", it.reason);
        assert_eq!(p.needed_bytes, iso.len() as u64);
        let s = execute_logged(
            &p,
            &HashMap::new(),
            &HashSet::new(),
            &AtomicBool::new(false),
            &|_| {},
            Some(&log),
        );
        assert_eq!((s.imported, s.failed), (1, 0), "{s:?}");
        let out = dest.join("ps2/Some Game (USA).iso");
        assert_eq!(fs::read(&out).unwrap(), iso, "unzipped byte for byte");
        assert_eq!(snapshot(&src), before, "the zip is untouched");
        assert!(!dest.join("ps2/readme.txt").exists());

        // Importing again: it's already there, nothing is written.
        let again = plan_of(&src, &dest, Mode::Copy);
        assert_eq!(again.items[0].state, ItemState::AlreadyThere);

        // Undo removes the unzipped file and leaves the zip.
        let r = crate::importlog::undo(&log, &s.undo_id.unwrap()).unwrap();
        assert_eq!((r.copies_removed, r.kept.len()), (1, 0), "{r:?}");
        assert!(snapshot(&dest).is_empty());
        assert_eq!(snapshot(&src), before);
    }

    #[test]
    fn a_zipped_cue_and_bin_game_keeps_its_file_names() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest) = (t.path().join("in"), t.path().join("ROMs"));
        let cue = b"FILE \"Game (Track 1).bin\" BINARY\n  TRACK 01 MODE2/2352\n    INDEX 01 00:00:00\nFILE \"Game (Track 2).bin\" BINARY\n  TRACK 02 AUDIO\n    INDEX 01 00:00:00\n";
        make_zip(
            &src.join("PS1/Game.zip"),
            &[
                ("Game (Track 1).bin", &vec![1u8; 70_000]),
                ("Game.cue", cue),
                ("Game (Track 2).bin", &vec![2u8; 50_000]),
            ],
        );
        let p = plan_of(&src, &dest, Mode::Copy);
        let it = &p.items[0];
        assert_eq!(it.system.as_deref(), Some("psx"), "from the folder: {it:?}");
        assert_eq!(it.unzip[0].name, "Game.cue", "the sheet comes first");
        assert_eq!(it.unzip.len(), 3);
        let s = execute(
            &p,
            &HashMap::new(),
            &HashSet::new(),
            &AtomicBool::new(false),
            &|_| {},
        );
        assert_eq!(s.imported, 1, "{s:?}");
        let dir = dest.join(it.dest_folder.as_deref().unwrap());
        assert_eq!(fs::read(dir.join("Game.cue")).unwrap(), cue);
        assert_eq!(
            fs::read(dir.join("Game (Track 2).bin")).unwrap(),
            vec![2u8; 50_000]
        );
        assert!(src.join("PS1/Game.zip").exists());
    }

    #[test]
    fn cartridge_and_arcade_zips_stay_zipped() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest) = (t.path().join("in"), t.path().join("ROMs"));
        // A Mega Drive dump is a .bin too.
        let mut md = vec![0u8; 0x400];
        md[0x100..0x10F].copy_from_slice(b"SEGA MEGA DRIVE");
        make_zip(&src.join("Sonic.zip"), &[("Sonic.bin", &md)]);
        make_zip(&src.join("Mario.zip"), &[("Mario.sfc", &snes_rom(false))]);
        // An arcade set: lots of chip dumps, some called .bin.
        make_zip(
            &src.join("arcade/pacman.zip"),
            &[
                ("pacman.6e", b"x"),
                ("82s123.7f", b"y"),
                ("sound.bin", b"z"),
            ],
        );
        let p = plan_of(&src, &dest, Mode::Copy);
        assert_eq!(p.items.len(), 3);
        for it in &p.items {
            assert!(it.unzip.is_empty(), "{it:?}");
            assert!(it.dest_name.ends_with(".zip"), "{it:?}");
        }
    }

    #[test]
    fn a_damaged_or_changed_zip_writes_nothing() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest) = (t.path().join("in"), t.path().join("ROMs"));
        let zip = src.join("ps2/Game.zip");
        make_zip(&zip, &[("Game.iso", &fake_ps2_iso(100_000))]);
        let p = plan_of(&src, &dest, Mode::Copy);
        assert_eq!(p.items[0].unzip.len(), 1);
        // The zip is swapped for another one after the preview.
        make_zip(&zip, &[("Game.iso", &fake_ps2_iso(100_001))]);
        let s = execute(
            &p,
            &HashMap::new(),
            &HashSet::new(),
            &AtomicBool::new(false),
            &|_| {},
        );
        assert_eq!((s.imported, s.failed), (0, 1), "{s:?}");
        assert!(s.errors[0].contains("changed since the preview"), "{s:?}");
        assert!(
            snapshot(&dest).is_empty(),
            "no half files: {:?}",
            snapshot(&dest)
        );

        // A zip whose data is damaged (checksum doesn't match).
        make_zip(&zip, &[("Game.iso", &fake_ps2_iso(100_000))]);
        let p = plan_of(&src, &dest, Mode::Copy);
        let mut bytes = fs::read(&zip).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xFF;
        fs::write(&zip, &bytes).unwrap();
        let s = execute(
            &p,
            &HashMap::new(),
            &HashSet::new(),
            &AtomicBool::new(false),
            &|_| {},
        );
        assert_eq!(s.imported, 0, "{s:?}");
        assert!(
            snapshot(&dest).is_empty(),
            "nothing left behind: {:?}",
            snapshot(&dest)
        );
    }

    #[test]
    fn an_unzip_cut_off_by_a_crash_is_removed_next_time_but_nothing_else() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest, log) = (
            t.path().join("in"),
            t.path().join("ROMs"),
            t.path().join("log"),
        );
        let zip = src.join("Game.zip");
        let (a, b) = (vec![3u8; 9000], vec![4u8; 8000]);
        make_zip(
            &zip,
            &[
                ("Game.cue", b"FILE \"Game.bin\" BINARY\n"),
                ("Game.bin", &a),
            ],
        );
        let (cue_to, bin_to, other) = (
            dest.join("psx/Game.cue"),
            dest.join("psx/Game.bin"),
            dest.join("psx/Other.bin"),
        );
        let mut rec = crate::importlog::Recorder::start(&log, false, &dest).unwrap();
        rec.begin_unzip(
            "Game.zip",
            &[
                (zip.clone(), cue_to.clone()),
                (zip.clone(), bin_to.clone()),
                (zip.clone(), other.clone()),
            ],
            &[
                (23, crc32fast::hash(b"FILE \"Game.bin\" BINARY\n")),
                (a.len() as u64, crc32fast::hash(&a)),
                (b.len() as u64, crc32fast::hash(&b)),
            ],
        )
        .unwrap();
        write(&cue_to, b"FILE \"Game.bin\" BINARY\n"); // finished
        write(&dest.join("psx/Game.bin.part"), &a[..100]); // half-written
        write(&other, b"someone else's file"); // not what the zip holds
        drop(rec);
        let fixed = crate::importlog::recover(&log);
        assert_eq!(fixed.len(), 1);
        assert!(!cue_to.exists() && !dest.join("psx/Game.bin.part").exists());
        assert_eq!(fs::read(&other).unwrap(), b"someone else's file");
        assert!(zip.exists());
    }

    #[test]
    fn seven_zip_disc_games_get_a_clear_message() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest) = (t.path().join("in"), t.path().join("ROMs"));
        write(&src.join("PS2/Game.7z"), b"7z\xbc\xaf\x27\x1c not really");
        let p = plan_of(&src, &dest, Mode::Copy);
        match &p.items[0].state {
            ItemState::Skipped(why) => assert!(why.contains("7-Zip"), "{why}"),
            s => panic!("{s:?}"),
        }
    }
    #[test]
    fn other_disc_formats_are_unzipped_too() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest) = (t.path().join("in"), t.path().join("ROMs"));
        make_zip(&src.join("dreamcast/A.zip"), &[("A.cdi", b"made-up cdi")]);
        make_zip(
            &src.join("psx/B.zip"),
            &[
                ("B.mds", b"made-up mds"),
                ("B.mdf", b"made-up mdf"),
                ("B.ppf", b"patch"),
            ],
        );
        make_zip(&src.join("ps2/C.zip"), &[("C.zso", b"ZISO made-up")]);
        make_zip(&src.join("gc/D.zip"), &[("D.gcm", b"made-up gcm")]);
        let p = plan_of(&src, &dest, Mode::Copy);
        for n in ["A.zip", "B.zip", "C.zip", "D.zip"] {
            let it = p.items.iter().find(|i| i.name == n).unwrap();
            assert!(!it.unzip.is_empty(), "{it:?}");
            assert!(!it.unzip.iter().any(|e| e.name.ends_with(".ppf")));
        }
    }

    #[test]
    fn the_data_track_is_checked_even_when_an_audio_track_is_bigger() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest) = (t.path().join("in"), t.path().join("ROMs"));
        let cue = b"FILE \"G (Track 1).iso\" BINARY\n  TRACK 01 MODE1/2048\nFILE \"G (Track 2).bin\" BINARY\n  TRACK 02 AUDIO\n";
        make_zip(
            &src.join("misc/G.zip"),
            &[
                ("G.cue", cue),
                ("G (Track 1).iso", &fake_ps2_iso(0)),
                ("G (Track 2).bin", &vec![9u8; 200_000]),
            ],
        );
        let p = plan_of(&src, &dest, Mode::Copy);
        assert_eq!(
            p.items[0].system.as_deref(),
            Some("ps2"),
            "{:?}",
            p.items[0]
        );
        assert_eq!(
            first_track_name("FILE track01.bin BINARY"),
            Some("track01.bin".into())
        );
        assert_eq!(
            first_track_name("3\n1 0 4 2352 \"track01.bin\" 0\n"),
            Some("track01.bin".into())
        );
    }

    #[test]
    fn a_zipped_ps3_package_is_not_called_ps2_classics() {
        let t = tempfile::tempdir().unwrap();
        let z = t.path().join("game.zip");
        make_zip(&z, &[("Game.pkg", b"made-up pkg")]);
        assert!(!crate::preflight::check_file(&z)
            .iter()
            .any(|f| f.check == "store-package"));
        make_zip(&z, &[("PS3_GAME/USRDIR/ISO.BIN.ENC", b"made-up")]);
        assert!(crate::preflight::check_file(&z)
            .iter()
            .any(|f| f.check == "store-package"));
    }

    #[test]
    fn a_console_picked_later_is_checked_before_unzipping() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest) = (t.path().join("in"), t.path().join("ROMs"));
        make_zip(
            &src.join("Mystery.zip"),
            &[("Mystery.iso", b"nothing recognisable")],
        );
        let p = plan_of(&src, &dest, Mode::Copy);
        let it = &p.items[0];
        assert_eq!(it.state, ItemState::NeedsSystem);
        assert_eq!(it.unzip.len(), 1);
        let run = |sys: &str| {
            execute(
                &p,
                &HashMap::from([(it.id, sys.to_string())]),
                &HashSet::new(),
                &AtomicBool::new(false),
                &|_| {},
            )
        };
        let s = run("n64");
        assert_eq!((s.imported, s.skipped), (0, 1), "{s:?}");
        assert!(snapshot(&dest).is_empty());
        let s = run("ps2");
        assert_eq!(s.imported, 1, "{s:?}");
        assert!(dest.join("ps2/Mystery.iso").exists());
    }

    #[test]
    fn a_zipped_game_too_big_for_fat32_is_refused_by_its_unzipped_size() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest) = (t.path().join("in"), t.path().join("ROMs"));
        make_zip(&src.join("ps2/G.zip"), &[("G.iso", &fake_ps2_iso(0))]);
        let mut p = plan_of(&src, &dest, Mode::Copy);
        // Pretend the unzipped file is over 4 GB (the zip itself is tiny).
        p.items[0].unzip[0].size = FAT32_MAX + 1;
        assert!(biggest_file(&p.items[0]) > FAT32_MAX);
        p.items[0].state = ItemState::NeedsSystem;
        TEST_LIMIT.with(|c| c.set(Some(Some(FAT32_MAX))));
        let s = execute(
            &p,
            &HashMap::from([(p.items[0].id, "ps2".to_string())]),
            &HashSet::new(),
            &AtomicBool::new(false),
            &|_| {},
        );
        TEST_LIMIT.with(|c| c.set(None));
        assert_eq!((s.imported, s.skipped), (0, 1), "{s:?}");
    }

    #[test]
    fn hostile_zip_names_stay_inside_and_cancel_leaves_nothing() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest) = (t.path().join("in"), t.path().join("ROMs"));
        make_zip(
            &src.join("ps2/Evil.zip"),
            &[
                ("../../escape.iso", b"x"),
                ("Good.cue", b"FILE \"Good.bin\" BINARY\n"),
                ("Good.bin", b"y"),
            ],
        );
        let p = plan_of(&src, &dest, Mode::Copy);
        // "../../escape.iso" is refused by the zip reader: the zip isn't treated as a disc.
        assert!(p.items[0].unzip.is_empty(), "{:?}", p.items[0]);
        assert!(!t.path().join("escape.iso").exists());

        make_zip(
            &src.join("ps2/Big.zip"),
            &[("Big.iso", &fake_ps2_iso(9 << 20))],
        );
        let p = plan_of(&src, &dest, Mode::Copy);
        let cancel = AtomicBool::new(false);
        let s = execute(&p, &HashMap::new(), &HashSet::new(), &cancel, &|e| {
            if matches!(e, ImportEvent::Progress { .. }) {
                cancel.store(true, Ordering::Relaxed);
            }
        });
        assert_eq!(s.imported, 0, "{s:?}");
        assert!(
            !walkdir_all(&dest)
                .iter()
                .any(|p| p.is_file() && p.to_string_lossy().contains("Big")),
            "no half file"
        );
    }

    #[test]
    fn undo_keeps_unzipped_files_that_changed_or_whose_zip_is_gone() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest, log) = (
            t.path().join("in"),
            t.path().join("ROMs"),
            t.path().join("log"),
        );
        make_zip(&src.join("ps2/A.zip"), &[("A.iso", &fake_ps2_iso(1000))]);
        make_zip(&src.join("ps2/B.zip"), &[("B.iso", &fake_ps2_iso(2000))]);
        // Also the same game as a plain file: imported once, not twice.
        write(&src.join("ps2/again/A.iso"), &fake_ps2_iso(1000));
        let p = plan_of(&src, &dest, Mode::Copy);
        let s = execute_logged(
            &p,
            &HashMap::new(),
            &HashSet::new(),
            &AtomicBool::new(false),
            &|_| {},
            Some(&log),
        );
        assert_eq!(s.imported, 2, "{s:?}");
        let (a, b) = (dest.join("ps2/A.iso"), dest.join("ps2/B.iso"));
        fs::write(&a, b"changed by the user").unwrap();
        fs::remove_file(src.join("ps2/B.zip")).unwrap();
        let r = crate::importlog::undo(&log, &s.undo_id.unwrap()).unwrap();
        assert_eq!((r.copies_removed, r.kept.len()), (0, 2), "{r:?}");
        assert!(a.exists() && b.exists());
    }
    #[test]
    fn odd_sheets_never_break_the_preview() {
        assert_eq!(
            first_track_name("REM 日本語\nゲーム\nFILE \"ゲーム (Track 1).bin\" BINARY\n"),
            Some("ゲーム (Track 1).bin".into())
        );
        assert_eq!(
            first_track_name("\u{feff}FILE \"T1.bin\" BINARY\nFILE \"T2.bin\" BINARY\n"),
            Some("T1.bin".into())
        );
        assert_eq!(
            first_track_name("3\n1   0  4 2352 \"Track 01.bin\" 0\n"),
            Some("Track 01.bin".into())
        );
        assert_eq!(first_track_name("\u{fffd}\u{fffd}\u{fffd}\nFI"), None);
        assert_eq!(first_track_name("1 2 3 4"), None);
        // A zip whose sheet starts with Japanese text and lives in a subfolder.
        let t = tempfile::tempdir().unwrap();
        let (src, dest) = (t.path().join("in"), t.path().join("ROMs"));
        let cue = "REM 日本語のタイトル\nFILE \"G (Track 1).iso\" BINARY\n  TRACK 01 MODE1/2048\n";
        make_zip(
            &src.join("misc/G.zip"),
            &[
                ("G/G.cue", cue.as_bytes()),
                ("G/G (Track 1).iso", &fake_ps2_iso(0)),
                ("G/G (Track 2).bin", &vec![9u8; 200_000]),
            ],
        );
        let p = plan_of(&src, &dest, Mode::Copy);
        assert_eq!(
            p.items[0].system.as_deref(),
            Some("ps2"),
            "{:?}",
            p.items[0]
        );
    }

    #[test]
    fn a_lone_sega_cd_image_is_not_taken_for_a_cartridge() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest) = (t.path().join("in"), t.path().join("ROMs"));
        // A made-up 2048-byte-sector Sega CD image: "SEGADISCSYSTEM" at 0,
        // and "SEGA" at 0x100 like a Mega Drive header.
        let mut img = vec![0u8; 0x20000];
        img[..14].copy_from_slice(b"SEGADISCSYSTEM");
        img[0x100..0x10F].copy_from_slice(b"SEGA MEGA DRIVE");
        make_zip(&src.join("segacd/Game.zip"), &[("Game.bin", &img)]);
        let p = plan_of(&src, &dest, Mode::Copy);
        // Recognised as Sega CD (before, its "SEGA" made it a Mega Drive
        // cartridge). Sega CD emulators need a .cue next to a .bin, so a lone
        // .bin isn't unzipped into a folder where it wouldn't start.
        assert_eq!(
            p.items[0].system.as_deref(),
            Some("segacd"),
            "{:?}",
            p.items[0]
        );
        assert!(p.items[0].unzip.is_empty());
        assert!(
            p.items[0].warnings.iter().any(|w| w.contains(".cue")),
            "{:?}",
            p.items[0]
        );
    }

    #[test]
    fn switching_a_zipped_disc_to_a_console_that_cant_use_it_skips_it() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest) = (t.path().join("in"), t.path().join("ROMs"));
        make_zip(&src.join("ps2/G.zip"), &[("G.iso", &fake_ps2_iso(0))]);
        let p = plan_of(&src, &dest, Mode::Copy);
        assert_eq!(p.items[0].state, ItemState::Ready);
        let s = execute(
            &p,
            &HashMap::from([(p.items[0].id, "n64".to_string())]),
            &HashSet::new(),
            &AtomicBool::new(false),
            &|_| {},
        );
        assert_eq!((s.imported, s.skipped), (0, 1), "{s:?}");
        assert!(snapshot(&dest).is_empty());
    }
}
