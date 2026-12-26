//! Where RomStacker keeps its own files: the activity log and downloaded
//! databases/indexes (the "cache"). By default that's the system's usual place
//! for app data (on Windows `%LOCALAPPDATA%` / `%LOCALAPPDATA%\..\Cache` style
//! folders on drive C:). The user can pick another folder; the choice itself is
//! kept in a tiny settings file in the system's config folder, because RomStacker
//! has to find it before it knows where anything else is.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Location {
    /// Custom folder for log + downloads. `None` = system default.
    #[serde(default)]
    pub data_dir: Option<PathBuf>,
    /// Write the activity log to disk (default on).
    #[serde(default = "yes")]
    pub log_enabled: bool,
}

fn yes() -> bool {
    true
}

fn settings_file() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("RomStacker")
        .join("location.json")
}

/// The current choice (defaults when nothing was chosen or the file is unreadable).
pub fn location() -> Location {
    location_from(&settings_file())
}

fn location_from(file: &Path) -> Location {
    fs::read(file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Location {
            data_dir: None,
            log_enabled: true,
        })
}

fn save(file: &Path, loc: &Location) -> anyhow::Result<()> {
    if let Some(p) = file.parent() {
        fs::create_dir_all(p)?;
    }
    fs::write(file, serde_json::to_vec_pretty(loc)?)?;
    Ok(())
}

/// RomStacker was called RomCrate until December 2026. On each start, RomCrate's
/// own things in its default folders move to RomStacker's: the settings file,
/// romcrate-*.log logs, the kept folders (import history, replaced pictures, ...)
/// and the download folders. One item at a time and never replacing anything
/// (a different file already there stays where it is, and is listed). Nothing
/// else is touched: on Windows RomCrate's folder also holds the installed
/// program, which stays. Anything that can't move yet (open in the old app) is
/// tried again next time. A folder you chose yourself (Settings → Data) isn't
/// touched. Returns what happened, for the log.
pub fn migrate_from_romcrate() -> Vec<String> {
    let (Some(config), Some(local), Some(cache)) = (
        dirs::config_dir(),
        dirs::data_local_dir(),
        dirs::cache_dir(),
    ) else {
        return vec![];
    };
    // RomCrate's own USB tool may still be running (adb keeps a background
    // server): stop it, or Windows won't let its files move.
    let exe = if cfg!(windows) { "adb.exe" } else { "adb" };
    let old_adb = cache.join("RomCrate/tools/platform-tools").join(exe);
    if old_adb.is_file() {
        let _ = std::process::Command::new(&old_adb)
            .arg("kill-server")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    // Report each thing once, not on every start.
    let said = local.join("RomStacker").join(".romcrate-move-notes");
    let before = fs::read_to_string(&said).unwrap_or_default();
    // (A move that keeps failing is said every time, until it works.)
    let fresh: Vec<String> = migrate_in(&config, &local, &cache)
        .into_iter()
        .filter(|n| n.starts_with("Couldn't") || !before.lines().any(|l| l == n))
        .collect();
    let remember: Vec<&String> = fresh
        .iter()
        .filter(|n| !n.starts_with("Couldn't"))
        .collect();
    if !remember.is_empty() {
        let _ = fs::create_dir_all(local.join("RomStacker"));
        let lines: Vec<&str> = remember.iter().map(|s| s.as_str()).collect();
        let _ = fs::write(&said, format!("{before}{}\n", lines.join("\n")));
    }
    fresh
}

fn migrate_in(config: &Path, local: &Path, cache: &Path) -> Vec<String> {
    let mut notes = Vec::new();
    let old = |b: &Path| b.join("RomCrate");
    let new = |b: &Path| b.join("RomStacker");
    // A RomCrate folder that is a link (or junction) to somewhere else is left
    // alone: its contents would otherwise be pulled across to this drive.
    let linked = |b: &Path| fs::symlink_metadata(old(b)).is_ok_and(|m| m.file_type().is_symlink());
    for b in [config, local, cache] {
        if linked(b) {
            let n = format!(
                "Left {} as it is: it's a link to another place. Move its contents to {} yourself if you like",
                old(b).display(),
                new(b).display()
            );
            if !notes.contains(&n) {
                notes.push(n);
            }
        }
    }
    let (config_ok, local_ok, cache_ok) = (!linked(config), !linked(local), !linked(cache));
    let mut moved = 0;
    let mut left: Vec<PathBuf> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut go = |from: PathBuf, to: PathBuf| {
        // Real files and folders only (a link could point anywhere).
        let Ok(m) = fs::symlink_metadata(&from) else {
            return;
        };
        let r = if m.is_dir() {
            move_tree(&from, &to, &[]).map(|(n, l)| {
                moved += n;
                left.extend(l);
            })
        } else if m.is_file() {
            to.parent()
                .map(fs::create_dir_all)
                .transpose()
                .map_err(anyhow::Error::from)
                .and_then(|_| move_one(&from, &to, &mut moved, &mut left))
        } else {
            return;
        };
        if let Err(e) = r {
            failed.push(format!("{} ({e})", from.display()));
        }
    };
    if config_ok {
        go(
            old(config).join("location.json"),
            new(config).join("location.json"),
        );
    }
    let (ol, nl) = (old(local).join("logs"), new(local).join("logs"));
    if local_ok {
        for name in own_logs(&ol) {
            go(ol.join(&name), nl.join(&name));
        }
        for name in KEPT_FOLDERS {
            go(
                old(local).join("kept").join(name),
                new(local).join("kept").join(name),
            );
        }
    }
    if cache_ok {
        for name in OWN_DOWNLOAD_FOLDERS {
            go(old(cache).join(name), new(cache).join(name));
        }
    }
    if moved > 0 {
        notes.push(format!(
            "RomCrate is now RomStacker: moved {moved} of RomCrate's file(s) into RomStacker's folders"
        ));
    }
    for l in left {
        notes.push(format!(
            "Left {} where it was: a different file with that name is already in RomStacker's folder",
            l.display()
        ));
    }
    for f in failed {
        notes.push(format!(
            "Couldn't move {f} yet. If RomCrate is still open, close it; RomStacker tries again next time"
        ));
    }
    // Tidy RomCrate's folders that are empty now (never anything else).
    for d in [
        old(local).join("kept"),
        ol.clone(),
        old(config),
        old(local),
        old(cache),
    ] {
        // Never a link.
        if fs::symlink_metadata(&d).is_ok_and(|m| m.is_dir()) {
            let _ = fs::remove_dir(d);
        }
    }
    notes
}

pub fn default_log_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("RomStacker")
        .join("logs")
}

pub fn default_cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("RomStacker")
}

/// RomStacker's own kept files (pictures you replaced, pictures to compare):
/// next to the log, never in the downloads cache that "Clear cache" empties.
fn keep_dir_of(log: &Path) -> PathBuf {
    log.parent()
        .map(|p| p.join("kept"))
        .unwrap_or_else(|| log.join("kept"))
}

pub fn keep_dir() -> PathBuf {
    keep_dir_of(&log_dir())
}

fn dirs_for(loc: &Location) -> (PathBuf, PathBuf) {
    match &loc.data_dir {
        Some(d) => (d.join("logs"), d.join("downloads")),
        None => (default_log_dir(), default_cache_dir()),
    }
}

pub fn log_dir() -> PathBuf {
    dirs_for(&location()).0
}

pub fn cache_dir() -> PathBuf {
    dirs_for(&location()).1
}

/// Switch to a new folder (or back to the default with `None`), moving the
/// existing log and downloads across. Returns what was moved, for the log.
pub fn set_data_dir(new: Option<PathBuf>) -> anyhow::Result<Vec<String>> {
    set_data_dir_in(&settings_file(), new)
}

fn set_data_dir_in(file: &Path, new: Option<PathBuf>) -> anyhow::Result<Vec<String>> {
    anyhow::ensure!(
        !crate::importlog::any_running(&keep_dir().join("import-history")),
        "An import is running — wait for it to finish before moving RomStacker's folder"
    );
    let mut loc = location_from(file);
    let new = match new {
        Some(p) if p.as_os_str().is_empty() => None,
        Some(p) => Some(std::path::absolute(&p)?),
        None => None,
    };
    let (old_log, old_cache) = dirs_for(&loc);
    let target = Location {
        data_dir: new.clone(),
        ..loc.clone()
    };
    let (new_log, new_cache) = dirs_for(&target);
    // Mark the new downloads folder as RomStacker's only if RomStacker makes it:
    // an existing folder of that name could be your own Downloads.
    let cache_is_new = !new_cache.exists();
    if let Some(d) = &new {
        fs::create_dir_all(d).map_err(|e| anyhow::anyhow!("can't use {}: {e}", d.display()))?;
        // Writable?
        let probe = d.join(".romstacker-write-test");
        fs::write(&probe, b"ok")
            .map_err(|e| anyhow::anyhow!("can't write to {}: {e}", d.display()))?;
        let _ = fs::remove_file(probe);
    }
    let mut notes = Vec::new();
    let (old_keep, new_keep) = (keep_dir_of(&old_log), keep_dir_of(&new_log));
    // Only RomStacker's own things move, never a whole folder: if you once chose
    // your home folder, its "logs", "kept" or "downloads" could hold your files.
    let old_cache_ours = cache_is_ours(&old_cache);
    if !old_cache_ours && old_cache.exists() && old_cache != new_cache {
        notes.push(format!(
            "Left the downloads in {} (RomStacker didn't make that folder; it downloads again as needed)",
            old_cache.display()
        ));
    }
    let groups: [(&str, &PathBuf, &PathBuf, Vec<String>); 3] = [
        ("log", &old_log, &new_log, own_logs(&old_log)),
        (
            "kept",
            &old_keep,
            &new_keep,
            KEPT_FOLDERS.iter().map(|s| s.to_string()).collect(),
        ),
        (
            "downloads",
            &old_cache,
            &new_cache,
            if old_cache_ours {
                OWN_DOWNLOAD_FOLDERS.iter().map(|s| s.to_string()).collect()
            } else {
                vec![]
            },
        ),
    ];
    for (what, from, to, names) in groups {
        if from == to || !from.exists() {
            continue;
        }
        let mut n = 0;
        for name in names {
            let src = from.join(&name);
            // Real files and folders only (a link could point anywhere).
            let Ok(m) = fs::symlink_metadata(&src) else {
                continue;
            };
            if !(m.is_dir() || m.is_file()) {
                continue;
            }
            if to.starts_with(&src) {
                anyhow::bail!("the new folder can't be inside RomStacker's old {what} folder");
            }
            let dst = to.join(&name);
            if m.is_dir() {
                let (k, left) = move_tree(&src, &dst, &[])?;
                n += k;
                for l in left {
                    notes.push(format!(
                        "Left {} where it was: a different file with that name is already in the new folder",
                        l.display()
                    ));
                }
            } else {
                fs::create_dir_all(to)?;
                let mut k = 0;
                let mut left = Vec::new();
                move_one(&src, &dst, &mut k, &mut left)?;
                n += k;
                for l in left {
                    notes.push(format!(
                        "Left {} where it was (a different one is in the new folder)",
                        l.display()
                    ));
                }
            }
        }
        if n > 0 {
            notes.push(format!(
                "Moved {n} {what} file(s) from {} to {}",
                from.display(),
                to.display()
            ));
        }
        let _ = fs::remove_dir(from); // only if it's empty now
    }
    if loc_is_custom(&new) && cache_is_new {
        fs::create_dir_all(&new_cache)?;
        fs::write(
            new_cache.join(MARKER),
            "RomStacker's downloads folder (safe to clear).\n",
        )?;
    }
    loc.data_dir = new;
    save(file, &loc)?;
    Ok(notes)
}

fn loc_is_custom(new: &Option<PathBuf>) -> bool {
    new.is_some()
}

pub fn set_log_enabled(on: bool) -> anyhow::Result<()> {
    let file = settings_file();
    let mut loc = location_from(&file);
    loc.log_enabled = on;
    save(&file, &loc)
}

/// Move a folder's contents (rename when possible, otherwise copy, check, delete).
/// `skip` = RomStacker's other folders that may sit inside `from`; they stay.
/// A file already at the destination is never overwritten: an identical one
/// means the old copy can go; a different one means the old file stays where
/// it is and is returned, so nothing is ever lost.
fn move_tree(from: &Path, to: &Path, skip: &[PathBuf]) -> anyhow::Result<(usize, Vec<PathBuf>)> {
    let nested = skip.iter().any(|s| s.starts_with(from) && s.exists());
    if !to.exists() && !nested {
        if let Some(p) = to.parent() {
            fs::create_dir_all(p)?;
        }
        if fs::rename(from, to).is_ok() {
            return Ok((count(to), vec![]));
        }
    }
    let (mut n, mut left) = (0, Vec::new());
    move_files(from, to, skip, &mut n, &mut left)?;
    Ok((n, left))
}

fn move_files(
    from: &Path,
    to: &Path,
    skip: &[PathBuf],
    n: &mut usize,
    left: &mut Vec<PathBuf>,
) -> anyhow::Result<()> {
    fs::create_dir_all(to)?;
    for e in fs::read_dir(from)?.flatten() {
        let p = e.path();
        if skip.contains(&p) {
            continue;
        }
        let ft = e.file_type()?;
        let dest = to.join(e.file_name());
        if ft.is_dir() {
            move_files(&p, &dest, skip, n, left)?;
        } else if ft.is_file() {
            move_one(&p, &dest, n, left)?;
        }
    }
    let _ = fs::remove_dir(from); // only goes if it's now empty
    Ok(())
}

/// The folders RomStacker itself makes in its downloads folder. "Clear cache"
/// removes these and nothing else: if the downloads folder is somewhere you
/// keep your own files too (say you chose your home folder, and it has a
/// "Downloads" folder), those are never touched.
pub const OWN_DOWNLOAD_FOLDERS: &[&str] = &["art", "db", "handheld", "index", "launchbox", "tools"];

/// Move one file, never replacing: an identical file already there means the
/// old one can go; a different one means the old one stays (and is listed).
fn move_one(p: &Path, dest: &Path, n: &mut usize, left: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    if dest.exists() {
        if crate::paths::same_contents(p, dest).unwrap_or(false) {
            fs::remove_file(p)?;
        } else {
            left.push(p.to_path_buf());
        }
        return Ok(());
    }
    if crate::paths::rename_new(p, dest).is_err() {
        crate::paths::copy_new_checked(p, dest)?;
        fs::remove_file(p)?;
    }
    *n += 1;
    Ok(())
}

/// RomStacker's folders inside "kept".
const KEPT_FOLDERS: &[&str] = &[
    "review",
    "replaced-artwork",
    "import-history",
    "device-photos",
];

/// RomStacker's own log files in a log folder.
fn own_logs(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .filter(|n| {
            (n.starts_with("romstacker-") || n.starts_with("romcrate-")) && n.ends_with(".log")
        })
        .collect()
}

/// Empty the downloads folder ("Clear cache") — only RomStacker's own folders in
/// it; never the log or kept folders, nor anything else.
pub fn clear_downloads() -> anyhow::Result<()> {
    let dir = cache_dir();
    // Only a folder RomStacker made: its default one, or one it marked when you
    // chose your own data folder (that folder could be anybody's "downloads").
    anyhow::ensure!(
        cache_is_ours(&dir),
        "{} also holds files that aren't RomStacker's, so RomStacker won't empty it. Choose a separate folder for RomStacker in Settings → Data.",
        dir.display()
    );
    clear_own(&dir)
}

/// Is this downloads folder RomStacker's? Only its default one, or one it
/// created and marked itself. Anything else might be yours.
fn cache_is_ours(dir: &Path) -> bool {
    dir == default_cache_dir() || (dir.join(MARKER).is_file() || dir.join(OLD_MARKER).is_file())
}

/// Marks a downloads folder as RomStacker's own.
const MARKER: &str = ".romstacker-downloads";
/// The same mark from before the rename (RomCrate).
const OLD_MARKER: &str = ".romcrate-downloads";

fn clear_own(dir: &Path) -> anyhow::Result<()> {
    for name in OWN_DOWNLOAD_FOLDERS {
        let p = dir.join(name);
        // A real folder only (a link could point at anything).
        if fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
            fs::remove_dir_all(&p)?;
        }
    }
    Ok(())
}

fn count(p: &Path) -> usize {
    fs::read_dir(p)
        .map(|rd| {
            rd.flatten()
                .map(|e| {
                    if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        count(&e.path())
                    } else {
                        1
                    }
                })
                .sum()
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Windows' default layout: downloads, log and kept all in one folder.
    fn windows_like(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let cache = root.join("RomStacker");
        let (log, keep) = (cache.join("logs"), cache.join("kept"));
        for (p, t) in [
            (cache.join("index/snes.json"), "{}"),
            (cache.join("tools/adb"), "adb"),
            (log.join("romstacker-2026-11-19.log"), "log"),
            (keep.join("replaced-artwork/1/manifest.json"), "{}"),
            (keep.join("import-history/1.jsonl"), "{}"),
        ] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, t).unwrap();
        }
        (cache, log, keep)
    }

    #[cfg(unix)]
    #[test]
    fn a_romcrate_folder_that_is_a_link_is_left_alone() {
        let t = tempfile::tempdir().unwrap();
        let (config, local, other) = (t.path().join("c"), t.path().join("l"), t.path().join("D"));
        fs::create_dir_all(other.join("kept/import-history")).unwrap();
        fs::write(other.join("kept/import-history/1.jsonl"), "x").unwrap();
        fs::create_dir_all(&local).unwrap();
        std::os::unix::fs::symlink(&other, local.join("RomCrate")).unwrap();
        let notes = migrate_in(&config, &local, &local);
        assert!(
            other.join("kept/import-history/1.jsonl").exists(),
            "stays where you put it"
        );
        assert!(local.join("RomCrate").exists(), "the link stays");
        assert!(notes.iter().any(|n| n.contains("link")), "{notes:?}");
    }

    #[test]
    fn romcrate_things_move_one_by_one_never_replacing_and_programs_stay() {
        let t = tempfile::tempdir().unwrap();
        let (config, local) = (t.path().join("Roaming"), t.path().join("Local"));
        // Windows: data and cache are the same folder, and RomCrate's folder
        // also holds the installed program.
        let cache = local.clone();
        let w = |p: PathBuf, s: &str| {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, s).unwrap();
        };
        w(
            config.join("RomCrate/location.json"),
            "{\"logEnabled\":true}",
        );
        w(local.join("RomCrate/romcrate.exe"), "program");
        w(local.join("RomCrate/uninstall.exe"), "program");
        w(local.join("RomCrate/logs/romcrate-2026-12-01.log"), "log");
        w(
            local.join("RomCrate/kept/import-history/1.jsonl"),
            "undo record",
        );
        w(
            local.join("RomCrate/kept/replaced-artwork/b/manifest.json"),
            "{}",
        );
        w(cache.join("RomCrate/index/snes.json"), "{}");
        // The new installer already made RomStacker's folder, with its program.
        w(local.join("RomStacker/romstacker.exe"), "new program");
        // And a different file with the same name is already there.
        w(
            local.join("RomStacker/kept/replaced-artwork/b/manifest.json"),
            "different",
        );
        let notes = migrate_in(&config, &local, &cache);
        let r = |p: PathBuf| fs::read_to_string(p).unwrap();
        assert_eq!(
            r(config.join("RomStacker/location.json")),
            "{\"logEnabled\":true}"
        );
        assert_eq!(
            r(local.join("RomStacker/logs/romcrate-2026-12-01.log")),
            "log"
        );
        assert_eq!(
            r(local.join("RomStacker/kept/import-history/1.jsonl")),
            "undo record"
        );
        assert_eq!(r(local.join("RomStacker/index/snes.json")), "{}");
        // Never replaced, never lost.
        assert_eq!(
            r(local.join("RomStacker/kept/replaced-artwork/b/manifest.json")),
            "different"
        );
        assert_eq!(
            r(local.join("RomCrate/kept/replaced-artwork/b/manifest.json")),
            "{}"
        );
        // The old program stays where it is.
        assert!(
            local.join("RomCrate/romcrate.exe").exists()
                && local.join("RomCrate/uninstall.exe").exists()
        );
        assert!(!local.join("RomStacker/romcrate.exe").exists());
        assert!(
            notes
                .iter()
                .any(|n| n.starts_with("RomCrate is now RomStacker")),
            "{notes:?}"
        );
        assert!(notes.iter().any(|n| n.starts_with("Left")), "{notes:?}");
        assert!(
            !config.join("RomCrate").exists(),
            "empty old settings folder tidied"
        );
        // Next start: only the clash is left, nothing else happens.
        let again = migrate_in(&config, &local, &cache);
        assert!(again.iter().all(|n| n.starts_with("Left")), "{again:?}");
    }

    #[test]
    fn only_a_downloads_folder_romstacker_made_is_marked_for_clearing() {
        let t = tempfile::tempdir().unwrap();
        let settings = t.path().join("cfg/location.json");
        // You choose your home folder; it already has your own "downloads".
        let home = t.path().join("home");
        fs::create_dir_all(home.join("downloads/tools")).unwrap();
        fs::write(home.join("downloads/tools/my tool.exe"), "mine").unwrap();
        fs::create_dir_all(home.join("logs")).unwrap();
        fs::write(home.join("logs/my server.log"), "mine").unwrap();
        fs::create_dir_all(home.join("kept/letters")).unwrap();
        fs::write(home.join("kept/letters/a.txt"), "mine").unwrap();
        set_data_dir_in(&settings, Some(home.clone())).unwrap();
        assert!(
            !home.join("downloads").join(MARKER).exists(),
            "your folder isn't claimed"
        );
        // A fresh folder RomStacker makes is marked.
        let fresh = t.path().join("D/RomStacker data");
        set_data_dir_in(&settings, Some(fresh.clone())).unwrap();
        assert!(fresh.join("downloads").join(MARKER).is_file());
        assert!(home.join("downloads/tools/my tool.exe").exists());
        assert!(home.join("logs/my server.log").exists(), "your logs stay");
        assert!(
            home.join("kept/letters/a.txt").exists(),
            "your kept folder stays"
        );
        assert!(!fresh.join("logs/my server.log").exists());
    }

    #[test]
    fn clear_cache_never_touches_the_log_or_kept_pictures() {
        let t = tempfile::tempdir().unwrap();
        let (cache, log, keep) = windows_like(t.path());
        // Your own files in the same folder (it might be your Downloads).
        fs::write(cache.join("my holiday.jpg"), "mine").unwrap();
        fs::create_dir_all(cache.join("Setups")).unwrap();
        fs::write(cache.join("Setups/app.exe"), "mine").unwrap();
        clear_own(&cache).unwrap();
        assert!(
            cache.join("my holiday.jpg").exists() && cache.join("Setups/app.exe").exists(),
            "your files stay"
        );
        assert!(
            !cache.join("index").exists() && !cache.join("tools").exists(),
            "downloads cleared"
        );
        assert!(log.join("romstacker-2026-11-19.log").exists(), "log kept");
        assert!(
            keep.join("replaced-artwork/1/manifest.json").exists(),
            "your old pictures kept"
        );
        assert!(
            keep.join("import-history/1.jsonl").exists(),
            "import undo records kept"
        );
    }

    #[test]
    fn moving_downloads_leaves_our_other_folders_and_never_deletes_unmoved_files() {
        let t = tempfile::tempdir().unwrap();
        let (cache, log, keep) = windows_like(t.path());
        let to = t.path().join("D/downloads");
        // A different file with the same name is already there.
        fs::create_dir_all(to.join("index")).unwrap();
        fs::write(to.join("index/snes.json"), "something else").unwrap();
        let (n, left) = move_tree(&cache, &to, &[log.clone(), keep.clone()]).unwrap();
        assert_eq!(n, 1, "tools/adb moved");
        assert_eq!(
            left,
            vec![cache.join("index/snes.json")],
            "the clashing file stays"
        );
        assert_eq!(
            fs::read_to_string(cache.join("index/snes.json")).unwrap(),
            "{}",
            "not deleted"
        );
        assert_eq!(
            fs::read_to_string(to.join("index/snes.json")).unwrap(),
            "something else",
            "not overwritten"
        );
        assert!(
            keep.join("import-history/1.jsonl").exists() && log.exists(),
            "kept and log not swept along"
        );
        assert!(!to.join("kept").exists() && !to.join("logs").exists());
    }

    #[test]
    fn choosing_a_folder_moves_the_log_and_downloads() {
        let t = tempfile::tempdir().unwrap();
        let file = t.path().join("cfg/location.json");
        let a = t.path().join("A");
        // Start in A (saved directly: moving from the real default folder would
        // pick up this computer's own RomStacker files).
        save(
            &file,
            &Location {
                data_dir: Some(a.clone()),
                log_enabled: true,
            },
        )
        .unwrap();
        fs::create_dir_all(a.join("logs")).unwrap();
        fs::write(a.join("logs/romstacker-2026-11-16.log"), "hello").unwrap();
        fs::create_dir_all(a.join("downloads/index")).unwrap();
        fs::write(a.join("downloads/index/snes.json"), "{}").unwrap();
        fs::create_dir_all(a.join("kept/replaced-artwork")).unwrap();
        fs::write(a.join("kept/replaced-artwork/old.png"), "png").unwrap();
        // Move to B.
        let b = t.path().join("B");
        let notes = set_data_dir_in(&file, Some(b.clone())).unwrap();
        assert_eq!(notes.len(), 3, "{notes:?}"); // log, kept, downloads left
        assert!(
            b.join("kept/replaced-artwork/old.png").exists(),
            "kept pictures move too"
        );
        assert_eq!(
            fs::read_to_string(b.join("logs/romstacker-2026-11-16.log")).unwrap(),
            "hello"
        );
        // A's downloads folder wasn't marked (made by an older RomStacker), so it
        // isn't taken for RomStacker's: left where it is, downloaded again.
        assert!(a.join("downloads/index/snes.json").exists());
        assert!(b.join("downloads").join(MARKER).is_file());
        assert!(!a.join("logs").exists());
        assert_eq!(location_from(&file).data_dir.as_deref(), Some(b.as_path()));
        assert!(location_from(&file).log_enabled);
    }

    #[test]
    fn refuses_a_folder_it_cannot_use() {
        let t = tempfile::tempdir().unwrap();
        let file = t.path().join("location.json");
        let not_a_dir = t.path().join("file.txt");
        fs::write(&not_a_dir, "x").unwrap();
        assert!(set_data_dir_in(&file, Some(not_a_dir)).is_err());
        assert_eq!(
            location_from(&file).data_dir,
            None,
            "nothing saved on failure"
        );
    }
}
