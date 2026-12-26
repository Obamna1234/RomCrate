//! Safe file naming: nothing from the network or from file names can make
//! RomStacker write outside the folder the user chose.

use std::path::{Component, Path, PathBuf};

const WINDOWS_RESERVED: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// Make a single path component that is valid on Windows, macOS and Linux.
pub fn safe_component(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    // No trailing dots/spaces (Windows), no leading dots (hidden / "..").
    while s.ends_with('.') || s.ends_with(' ') {
        s.pop();
    }
    while s.starts_with('.') {
        s.remove(0);
    }
    if s.is_empty() {
        s = "_".into();
    }
    let stem = s.split('.').next().unwrap_or("").to_lowercase();
    if WINDOWS_RESERVED.contains(&stem.as_str()) {
        s.insert(0, '_');
    }
    // Keep names a sane length (most filesystems allow 255 bytes).
    if s.len() > 200 {
        let mut cut = 200;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
    }
    s
}

/// Join `parts` under `root`, sanitising each part. The result is guaranteed
/// to be inside `root`.
pub fn join_safe(root: &Path, parts: &[&str]) -> PathBuf {
    let mut p = root.to_path_buf();
    for part in parts {
        // A part may intentionally contain sub-folders (e.g. "subdir/name"), so
        // split and sanitise each segment.
        for seg in part.split(['/', '\\']) {
            if seg.is_empty() || seg == "." || seg == ".." {
                continue;
            }
            p.push(safe_component(seg));
        }
    }
    debug_assert!(is_within(root, &p));
    p
}

/// Lexical check that `p` is inside `root`.
pub fn is_within(root: &Path, p: &Path) -> bool {
    let norm = |x: &Path| -> Vec<String> {
        let mut v: Vec<String> = Vec::new();
        for c in x.components() {
            match c {
                Component::ParentDir => {
                    v.pop();
                }
                Component::CurDir => {}
                other => v.push(other.as_os_str().to_string_lossy().to_string()),
            }
        }
        v
    };
    let r = norm(root);
    let q = norm(p);
    q.len() >= r.len() && q[..r.len()] == r[..]
}

/// Copy `src` to a new file `dst` (never overwriting), then check the copy
/// reads back the same.
pub fn copy_new_checked(src: &Path, dst: &Path) -> anyhow::Result<()> {
    let mut input = std::fs::File::open(src)?;
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)?;
    std::io::copy(&mut input, &mut out)?;
    out.sync_all()?;
    drop(out);
    if !same_contents(src, dst)? {
        let _ = std::fs::remove_file(dst);
        anyhow::bail!("the copy didn't match the original");
    }
    Ok(())
}

/// Rename a file, never replacing one that is already at `dst` (a plain
/// rename silently replaces it). Same drive: hard-link into place (refused if
/// anything is there), then drop the old name. Drives without hard links
/// (FAT32, exFAT) fall back to check-then-rename. Different drives: an error,
/// so the caller copies instead.
#[cfg(windows)]
pub fn rename_new(src: &Path, dst: &Path) -> std::io::Result<()> {
    // Windows has a rename that refuses to replace: use it (no links, so a
    // file can never end up with two names).
    use std::os::windows::ffi::OsStrExt;
    // Long paths (over 260 characters) need Windows' \\?\ form, as std uses.
    let w = |p: &Path| -> Vec<u16> {
        let s = p.to_string_lossy();
        let long = if s.len() < 248 || s.starts_with(r"\\?\") || !p.is_absolute() {
            s.into_owned()
        } else if let Some(unc) = s.strip_prefix(r"\\") {
            format!(r"\\?\UNC\{}", unc.replace('/', r"\"))
        } else {
            format!(r"\\?\{}", s.replace('/', r"\"))
        };
        std::ffi::OsStr::new(&long)
            .encode_wide()
            .chain([0])
            .collect()
    };
    let (s, d) = (w(src), w(dst));
    // SAFETY: both NUL-terminated; flags 0 = no replace, no copy across drives.
    let ok =
        unsafe { windows_sys::Win32::Storage::FileSystem::MoveFileExW(s.as_ptr(), d.as_ptr(), 0) };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(windows))]
pub fn rename_new(src: &Path, dst: &Path) -> std::io::Result<()> {
    match std::fs::hard_link(src, dst) {
        // Unix can always drop the old name (even of an open file).
        Ok(()) => {
            return match std::fs::remove_file(src) {
                Ok(()) => Ok(()),
                Err(e) => {
                    let _ = std::fs::remove_file(dst);
                    Err(e)
                }
            };
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err(e),
        Err(_) => {}
    }
    if std::fs::symlink_metadata(dst).is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} already exists", dst.display()),
        ));
    }
    std::fs::rename(src, dst)
}

/// Do two files hold exactly the same bytes?
pub fn same_contents(a: &Path, b: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    if std::fs::metadata(a)?.len() != std::fs::metadata(b)?.len() {
        return Ok(false);
    }
    let (mut fa, mut fb) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    let (mut ba, mut bb) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        let na = fa.read(&mut ba)?;
        if na == 0 {
            return Ok(true);
        }
        fb.read_exact(&mut bb[..na])?;
        if ba[..na] != bb[..na] {
            return Ok(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_new_never_replaces() {
        let t = tempfile::tempdir().unwrap();
        let (a, b, c) = (t.path().join("a"), t.path().join("b"), t.path().join("c"));
        std::fs::write(&a, b"mine").unwrap();
        std::fs::write(&b, b"already there").unwrap();
        assert!(rename_new(&a, &b).is_err());
        assert_eq!(std::fs::read(&b).unwrap(), b"already there");
        assert_eq!(std::fs::read(&a).unwrap(), b"mine");
        rename_new(&a, &c).unwrap();
        assert!(!a.exists());
        assert_eq!(std::fs::read(&c).unwrap(), b"mine");
    }

    #[test]
    fn sanitizes() {
        assert_eq!(safe_component("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(safe_component("Game: The Sequel?"), "Game_ The Sequel_");
        assert_eq!(safe_component("CON"), "_CON");
        assert_eq!(safe_component("..."), "_");
    }

    #[test]
    fn join_stays_inside() {
        let root = Path::new("/media/roms");
        let p = join_safe(root, &["../../etc", "x/../../y.png"]);
        assert!(is_within(root, &p));
        assert_eq!(p, Path::new("/media/roms/etc/x/y.png"));
    }
}
