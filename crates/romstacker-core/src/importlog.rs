//! A record of every Import & sort run, so it can be undone — and so a run that
//! was cut short (crash, power cut, closed app) can be cleaned up next time.
//!
//! One JSON-lines file per run in RomStacker's own folder. Before a game's files
//! are copied or moved, a `begin` line lists them; once they're all done and
//! checked, a `done` line records what happened to each (moved or copied, with
//! size and modified time). Appending a line per game stays cheap for huge
//! libraries, and the file is flushed to disk after each line.
//!
//! Undo never overwrites anything and never deletes a file that has changed
//! since the import: those are listed as kept, with the reason.

use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FileOp {
    pub from: PathBuf,
    pub to: PathBuf,
    /// Moved (the original is gone from `from`) or copied (it's still there).
    pub moved: bool,
    pub size: u64,
    /// Modified time of `to` right after the import (seconds), to spot later changes.
    pub mtime: u64,
    /// Unzipped from the zip `from` (which was kept). Older records: false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unzipped: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
enum Line {
    #[serde(rename_all = "camelCase")]
    Start {
        id: String,
        moving: bool,
        dest: PathBuf,
    },
    /// About to copy/move these (from, to) pairs for one game.
    #[serde(rename_all = "camelCase")]
    Begin {
        game: String,
        pairs: Vec<(PathBuf, PathBuf)>,
        /// Folders this game's import is about to create (undo removes only
        /// these, and only when empty). Older records: none.
        #[serde(default)]
        made: Vec<PathBuf>,
        /// For a zipped game: the size and checksum each unzipped file
        /// (`pairs[i].1`) must have. Older records and other games: none.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unzipped: Vec<(u64, u32)>,
    },
    #[serde(rename_all = "camelCase")]
    Done {
        game: String,
        files: Vec<FileOp>,
    },
    /// The game failed and was rolled back by the import itself.
    #[serde(rename_all = "camelCase")]
    Failed {
        game: String,
    },
    Finished,
    Undone,
}

pub fn mtime(p: &Path) -> u64 {
    fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Writes one run's record as it happens.
pub struct Recorder {
    file: fs::File,
    pub path: PathBuf,
    dest: PathBuf,
}

impl Recorder {
    pub fn start(dir: &Path, moving: bool, dest: &Path) -> anyhow::Result<Self> {
        fs::create_dir_all(dir)?;
        let id = chrono::Local::now()
            .format("%Y-%m-%d_%H%M%S%.3f")
            .to_string();
        let path = dir.join(format!("{id}.jsonl"));
        // Read access too: Windows only locks a file opened for reading/writing.
        let file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .append(true)
            .open(&path)?;
        // Held until this import ends (the system lets go if RomStacker crashes):
        // another RomStacker never recovers or undoes an import that is running.
        file.lock()?;
        let mut r = Recorder {
            file,
            path,
            dest: dest.to_path_buf(),
        };
        r.line(&Line::Start {
            id,
            moving,
            dest: dest.to_path_buf(),
        })?;
        Ok(r)
    }
    fn line(&mut self, l: &Line) -> anyhow::Result<()> {
        let mut s = serde_json::to_string(l)?;
        s.push('\n');
        self.file.write_all(s.as_bytes())?;
        self.file.sync_data()?;
        Ok(())
    }
    pub fn begin(&mut self, game: &str, pairs: &[(PathBuf, PathBuf)]) -> anyhow::Result<()> {
        self.begin_unzip(game, pairs, &[])
    }
    /// Like `begin`, for files unzipped from a zip: `checks` holds the size and
    /// checksum each one must have.
    pub fn begin_unzip(
        &mut self,
        game: &str,
        pairs: &[(PathBuf, PathBuf)],
        checks: &[(u64, u32)],
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            checks.is_empty() || checks.len() == pairs.len(),
            "internal: checks don't match"
        );
        let mut made: Vec<PathBuf> = Vec::new();
        for (_, to) in pairs {
            let mut d = to.parent();
            while let Some(x) = d {
                if x.exists() || !x.starts_with(&self.dest) || made.iter().any(|m| m == x) {
                    break;
                }
                made.push(x.to_path_buf());
                d = x.parent();
            }
        }
        self.line(&Line::Begin {
            game: game.into(),
            pairs: pairs.to_vec(),
            made,
            unzipped: checks.to_vec(),
        })
    }
    pub fn done(&mut self, game: &str, files: Vec<FileOp>) -> anyhow::Result<()> {
        self.line(&Line::Done {
            game: game.into(),
            files,
        })
    }
    pub fn failed(&mut self, game: &str) -> anyhow::Result<()> {
        self.line(&Line::Failed { game: game.into() })
    }
    pub fn finish(mut self) -> anyhow::Result<()> {
        self.line(&Line::Finished)
    }
}

/// One past run, as shown in "Earlier imports".
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub id: String,
    pub moving: bool,
    pub dest: PathBuf,
    pub games: usize,
    pub files: usize,
    pub finished: bool,
    pub undone: bool,
    /// A game was cut off midway (no "done" or "failed" line).
    pub interrupted: Option<String>,
}

/// The game a run was busy with: its name, (from, to) pairs and, for a
/// zipped game, what each unzipped file must be.
type OpenGame = (String, Vec<(PathBuf, PathBuf)>, Vec<(u64, u32)>);

struct Parsed {
    run: Run,
    done: Vec<FileOp>,
    open: Option<OpenGame>,
    /// Folders the import created.
    made: Vec<PathBuf>,
}

fn parse(path: &Path) -> Option<Parsed> {
    parse_text(&fs::read_to_string(path).ok()?)
}

/// Read a record through the handle that holds its lock (on Windows a locked
/// file can't be read through any other handle).
fn parse_file(f: &mut fs::File) -> Option<Parsed> {
    let mut text = String::new();
    f.seek(SeekFrom::Start(0)).ok()?;
    f.read_to_string(&mut text).ok()?;
    parse_text(&text)
}

fn parse_text(text: &str) -> Option<Parsed> {
    let mut run = Run {
        id: String::new(),
        moving: false,
        dest: PathBuf::new(),
        games: 0,
        files: 0,
        finished: false,
        undone: false,
        interrupted: None,
    };
    let mut done = Vec::new();
    let mut open = None;
    let mut made = Vec::new();
    // A torn last line (power cut while writing it) is ignored.
    for l in text
        .lines()
        .filter_map(|l| serde_json::from_str::<Line>(l).ok())
    {
        match l {
            Line::Start { id, moving, dest } => {
                run.id = id;
                run.moving = moving;
                run.dest = dest;
            }
            Line::Begin {
                game,
                pairs,
                made: m,
                unzipped,
            } => {
                made.extend(m);
                open = Some((game, pairs, unzipped));
            }
            Line::Done { files, .. } => {
                open = None;
                run.games += 1;
                run.files += files.len();
                done.extend(files);
            }
            Line::Failed { .. } => open = None,
            Line::Finished => run.finished = true,
            Line::Undone => run.undone = true,
        }
    }
    if run.id.is_empty() {
        return None;
    }
    run.interrupted = open.as_ref().map(|(g, _, _)| g.clone());
    Some(Parsed {
        run,
        done,
        open,
        made,
    })
}

/// Where RomStacker keeps these records (moves with the data folder).
pub fn default_dir() -> PathBuf {
    crate::datadir::keep_dir().join("import-history")
}

/// Past runs, newest first.
pub fn runs(dir: &Path) -> Vec<Run> {
    let mut v: Vec<Run> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
        .filter_map(|e| parse(&e.path()).map(|p| p.run))
        .collect();
    v.sort_by(|a, b| b.id.cmp(&a.id));
    v
}

fn run_path(dir: &Path, id: &str) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(
        !id.is_empty()
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
            && !id.contains(".."),
        "not a RomStacker import"
    );
    let p = dir.join(format!("{id}.jsonl"));
    anyhow::ensure!(
        p.is_file(),
        "that import isn't in RomStacker's history any more"
    );
    Ok(p)
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UndoResult {
    /// Moved back to where they were.
    pub moved_back: usize,
    /// Copies removed (the originals were never touched).
    pub copies_removed: usize,
    /// Left alone, with the reason.
    pub kept: Vec<String>,
}

fn unchanged(op: &FileOp) -> bool {
    fs::metadata(&op.to).is_ok_and(|m| m.len() == op.size) && mtime(&op.to) == op.mtime
}

/// Put one file back. Never overwrites, never deletes a changed file.
fn put_back(op: &FileOp, r: &mut UndoResult) {
    if !op.to.exists() {
        r.kept.push(format!(
            "{}: not there any more — nothing to do",
            op.to.display()
        ));
        return;
    }
    if !unchanged(op) {
        r.kept.push(format!(
            "{}: changed since the import, so it was left as it is",
            op.to.display()
        ));
        return;
    }
    if op.moved {
        if op.from.exists() {
            r.kept.push(format!(
                "{}: there's already a file where it came from ({}), so it was left as it is",
                op.to.display(),
                op.from.display()
            ));
            return;
        }
        // The folder it came from is still there after any import (moves
        // never remove folders). Gone means its drive isn't connected, say:
        // never rebuild it (that could hide the file under the drive later).
        if op.from.parent().is_some_and(|d| !d.is_dir()) {
            r.kept.push(format!(
                "{}: the folder it came from ({}) isn't there — is that drive connected? Left where it is; undo again once it is",
                op.to.display(),
                op.from.parent().unwrap_or(Path::new("")).display()
            ));
            return;
        }
        let res = (|| -> anyhow::Result<()> {
            if crate::paths::rename_new(&op.to, &op.from).is_err() {
                // Another drive: copy, check, then remove.
                crate::paths::copy_new_checked(&op.to, &op.from)?;
                fs::remove_file(&op.to)?;
            }
            Ok(())
        })();
        match res {
            Ok(()) => r.moved_back += 1,
            Err(e) => r
                .kept
                .push(format!("{}: couldn't move it back ({e})", op.to.display())),
        }
    } else if op.unzipped {
        // Unzipped from a zip that was kept: removed only while the zip is
        // still there (otherwise this would be the only copy).
        if !op.from.exists() {
            r.kept.push(format!(
                "{}: the zip it was unzipped from ({}) is gone, so this is kept",
                op.to.display(),
                op.from.display()
            ));
            return;
        }
        match fs::remove_file(&op.to) {
            Ok(()) => r.copies_removed += 1,
            Err(e) => r
                .kept
                .push(format!("{}: couldn't remove it ({e})", op.to.display())),
        }
    } else {
        // A copy: removed only while the original is still there, the same.
        if op.from.exists() && !crate::paths::same_contents(&op.from, &op.to).unwrap_or(false) {
            r.kept.push(format!(
                "{}: the original ({}) has changed since, so this copy is kept",
                op.to.display(),
                op.from.display()
            ));
            return;
        }
        if !op.from.exists() {
            r.kept.push(format!(
                "{}: the original ({}) is gone, so this copy is kept",
                op.to.display(),
                op.from.display()
            ));
            return;
        }
        match fs::remove_file(&op.to) {
            Ok(()) => r.copies_removed += 1,
            Err(e) => r
                .kept
                .push(format!("{}: couldn't remove it ({e})", op.to.display())),
        }
    }
}

/// Remove folders the import created, if they're empty again. Folders that
/// were there before (even empty ones) stay.
fn tidy_dirs(dest: &Path, made: &[PathBuf]) {
    let mut dirs: Vec<&PathBuf> = made
        .iter()
        .filter(|d| d.starts_with(dest) && *d != dest)
        .collect();
    // Deepest first.
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    dirs.dedup();
    for d in dirs {
        let _ = fs::remove_dir(d); // only goes if empty
    }
}

/// Is this import still running (in this or another RomStacker)? While it is, its
/// record is locked; the returned handle keeps it locked for us instead.
fn claim(path: &Path) -> Option<fs::File> {
    let f = OpenOptions::new().read(true).append(true).open(path).ok()?;
    match f.try_lock() {
        Ok(()) => Some(f),
        Err(_) => None,
    }
}

/// Is any import running right now (in this or another RomStacker)?
pub fn any_running(dir: &Path) -> bool {
    fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
        e.path().extension().is_some_and(|x| x == "jsonl")
                // A record that can't be opened at all isn't a running import.
                && OpenOptions::new()
                    .read(true)
                    .append(true)
                    .open(e.path())
                    .is_ok_and(|f| matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock)))
    })
}

/// Undo a past run.
pub fn undo(dir: &Path, id: &str) -> anyhow::Result<UndoResult> {
    let path = run_path(dir, id)?;
    let mut f = claim(&path).ok_or_else(|| {
        anyhow::anyhow!("that import is still running — wait for it to finish, then undo it")
    })?;
    let p =
        parse_file(&mut f).ok_or_else(|| anyhow::anyhow!("that import's record can't be read"))?;
    anyhow::ensure!(!p.run.undone, "this import was already undone");
    let mut r = UndoResult::default();
    if p.open.is_some() {
        recover_one(&mut f, &mut r)?;
    }
    for op in p.done.iter().rev() {
        put_back(op, &mut r);
    }
    tidy_dirs(&p.run.dest, &p.made);
    append(&mut f, &Line::Undone)?;
    Ok(r)
}

/// Add a line to a finished record. A torn last line (power cut while it was
/// written) is closed first, so the new line can always be read.
fn append(f: &mut fs::File, l: &Line) -> anyhow::Result<()> {
    let len = f.metadata()?.len();
    let mut last = *b"\n";
    if len > 0 {
        f.seek(SeekFrom::Start(len - 1))?;
        f.read_exact(&mut last)?;
    }
    let ends_clean = last[0] == b'\n';
    if !ends_clean {
        f.write_all(b"\n")?;
    }
    writeln!(f, "{}", serde_json::to_string(l)?)?;
    f.sync_data()?;
    Ok(())
}

/// Roll back the game that was cut off in a run: remove half-written `.part`
/// files, move back files that were already moved, remove verified copies.
fn recover_one(f: &mut fs::File, r: &mut UndoResult) -> anyhow::Result<Option<String>> {
    let Some(p) = parse_file(f) else {
        return Ok(None);
    };
    let Some((game, pairs, unzipped)) = p.open else {
        return Ok(None);
    };
    for (n, (from, to)) in pairs.iter().enumerate() {
        let mut part = to.as_os_str().to_owned();
        part.push(".part");
        let part = PathBuf::from(part);
        if part.is_file() && fs::remove_file(&part).is_ok() {
            r.copies_removed += 1;
        }
        if !to.exists() {
            continue;
        }
        let size = fs::metadata(to).map(|m| m.len()).unwrap_or(0);
        if let Some(&(want_size, want_crc)) = unzipped.get(n) {
            // Unzipped before the cut-off (it wasn't there before): remove it
            // if it's exactly what the zip holds.
            let ours =
                size == want_size && crate::import::file_crc(to).is_ok_and(|c| c == want_crc);
            if ours {
                put_back(
                    &FileOp {
                        from: from.clone(),
                        to: to.clone(),
                        moved: false,
                        size,
                        mtime: mtime(to),
                        unzipped: true,
                    },
                    r,
                );
            }
            continue;
        }
        if p.run.moving && !from.exists() {
            // Moved before the cut-off: put it back.
            let op = FileOp {
                from: from.clone(),
                to: to.clone(),
                moved: true,
                size,
                mtime: mtime(to),
                unzipped: false,
            };
            put_back(&op, r);
        } else if from.exists()
            && fs::metadata(from).is_ok_and(|m| m.len() == size)
            && crate::paths::same_contents(from, to).unwrap_or(false)
        {
            // A finished copy of a game that didn't finish: remove it.
            let op = FileOp {
                from: from.clone(),
                to: to.clone(),
                moved: false,
                size,
                mtime: mtime(to),
                unzipped: false,
            };
            put_back(&op, r);
        }
    }
    append(f, &Line::Failed { game: game.clone() })?;
    Ok(Some(game))
}

/// After a crash or power cut: roll back any game that was cut off midway, in
/// every run. Returns what was done, for the log and a message.
pub fn recover(dir: &Path) -> Vec<(String, UndoResult)> {
    let mut out = Vec::new();
    for run in runs(dir)
        .into_iter()
        .filter(|r| r.interrupted.is_some() && !r.undone)
    {
        let Ok(path) = run_path(dir, &run.id) else {
            continue;
        };
        // Still running somewhere: not cut off, leave it alone. (Windows lets
        // go of a killed program's lock a moment later, so give it 3 s.)
        let mut f = None;
        for _ in 0..15 {
            f = claim(&path);
            if f.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        let Some(mut f) = f else {
            continue;
        };
        let mut r = UndoResult::default();
        if let Ok(Some(game)) = recover_one(&mut f, &mut r) {
            out.push((game, r));
        }
    }
    out
}
