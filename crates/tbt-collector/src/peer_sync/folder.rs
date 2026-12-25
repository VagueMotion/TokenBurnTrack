//! Exchanges days through a folder that something else keeps in sync. Each PC writes only
//! `<folder>/<its machine id>`.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Context, bail, ensure};
use jiff::civil::Date;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tbt_store::DayBundle;

use super::protocol::{MAX_LINE, PROTOCOL};
use super::{Local, check_bundle, check_peer, clean, fail_if_any, is_hash, is_machine_id};

const MACHINE_FILE: &str = "machine.json";
const MAX_MACHINE_FILE: u64 = 64 * 1024;
const TMP_PREFIX: &str = ".tbt-";
/// Older temporary files were left by a sync that was interrupted.
const TMP_MAX_AGE: Duration = Duration::from_secs(60 * 60);

#[derive(PartialEq, Serialize, Deserialize)]
struct MachineFile {
    protocol: u32,
    name: String,
}

struct DayFile {
    hash: String,
    path: PathBuf,
    modified: SystemTime,
}

pub(super) fn sync(local: &Local<'_>, folder: &Path) -> anyhow::Result<()> {
    // Not created here: a disk that is not mounted must not look like success.
    ensure!(
        folder.is_dir(),
        "folder {} does not exist; create it first, or mount the disk it is on",
        folder.display()
    );
    let mut failed = Vec::new();
    if let Err(e) = write_own(local, &folder.join(&local.machine_id)) {
        failed.push(format!("{e:#}"));
    }
    let mut peers = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str()
            && is_machine_id(name)
            && name != local.machine_id
            && entry.file_type()?.is_dir()
        {
            peers.push((name.to_owned(), entry.path()));
        }
    }
    peers.sort();
    for (machine_id, dir) in peers {
        read_peer(local, &machine_id, &dir, &mut failed)?;
    }
    fail_if_any(failed)
}

fn write_own(local: &Local<'_>, dir: &Path) -> anyhow::Result<()> {
    let cannot_write = || format!("cannot write to {}", dir.display());
    match fs::create_dir(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
            return Err(e).with_context(cannot_write);
        }
        _ => {}
    }
    ensure!(
        fs::symlink_metadata(dir)?.is_dir(),
        "{} is not a directory",
        dir.display()
    );
    write_machine_file(local, dir)?;

    let mut files = day_files(dir)?;
    let store = local.store()?;
    for (day, hash) in local.manifest()? {
        let old = files.remove(day).unwrap_or_default();
        let mut current = hash.clone();
        if !old.iter().any(|f| f.hash == current) {
            let bundle = local.export(&store, *day)?;
            write_json(dir, &format!("{day}.{}.json", bundle.hash), &bundle)
                .with_context(cannot_write)?;
            current = bundle.hash;
        }
        for file in old.iter().filter(|f| f.hash != current) {
            remove(&file.path)?;
        }
    }
    for file in files.values().flatten() {
        remove(&file.path)?;
    }
    remove_stale_tmp(dir)
}

fn write_machine_file(local: &Local<'_>, dir: &Path) -> anyhow::Result<()> {
    let path = dir.join(MACHINE_FILE);
    let own = MachineFile {
        protocol: PROTOCOL,
        name: local.name.clone(),
    };
    match read_json::<MachineFile>(&path, MAX_MACHINE_FILE) {
        Ok(found) if found == own => Ok(()),
        Ok(found) if found.name != own.name => bail!(
            "{} belongs to {:?}, which has the same machine id as this PC ({:?}). If one is a \
             clone of the other, give it a new machine id; if this PC was renamed, delete the file",
            path.display(),
            clean(&found.name),
            own.name
        ),
        _ => write_json(dir, MACHINE_FILE, &own)
            .with_context(|| format!("cannot write {}", path.display())),
    }
}

/// Imports the days of one peer. Damaged files are added to `failed`; an error means
/// that nothing can be imported at the moment.
fn read_peer(
    local: &Local<'_>,
    machine_id: &str,
    dir: &Path,
    failed: &mut Vec<String>,
) -> anyhow::Result<()> {
    let newest = match newest_days(local, machine_id, dir) {
        Ok(newest) => newest,
        Err(e) => {
            failed.push(format!("{e:#}"));
            return Ok(());
        }
    };
    let hashes = newest.iter().map(|(d, f)| (*d, f.hash.clone())).collect();
    for day in local.missing_days(machine_id, &hashes)? {
        let file = &newest[&day];
        let result = match read_day(machine_id, day, file) {
            Ok(Some(bundle)) => local.import(bundle)?.map_err(anyhow::Error::from),
            Ok(None) => Ok(()),
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            failed.push(format!("{}: {e:#}", file.path.display()));
        }
    }
    Ok(())
}

/// The latest file of each day. A day has two while its owner replaces one, or while the
/// removal of the old one has not arrived yet.
fn newest_days(
    local: &Local<'_>,
    machine_id: &str,
    dir: &Path,
) -> anyhow::Result<BTreeMap<Date, DayFile>> {
    let files = day_files(dir)?;
    if files.is_empty() {
        return Ok(BTreeMap::new());
    }
    let path = dir.join(MACHINE_FILE);
    let machine: MachineFile =
        read_json(&path, MAX_MACHINE_FILE).with_context(|| path.display().to_string())?;
    check_peer(local, machine.protocol, machine_id, &machine.name)?;
    Ok(files
        .into_iter()
        .filter_map(|(day, files)| {
            let newest = files
                .into_iter()
                .max_by(|a, b| (a.modified, &a.hash).cmp(&(b.modified, &b.hash)))?;
            Some((day, newest))
        })
        .collect())
}

/// `None` if the owner has replaced the file in the meantime.
fn read_day(machine_id: &str, day: Date, file: &DayFile) -> anyhow::Result<Option<DayBundle>> {
    let bundle: DayBundle = match read_json(&file.path, MAX_LINE) {
        Ok(bundle) => bundle,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    check_bundle(&bundle, machine_id)?;
    ensure!(
        bundle.day == day && bundle.hash == file.hash,
        "the content does not match the file name"
    );
    Ok(Some(bundle))
}

/// The `<day>.<hash>.json` files in a machine's directory. Anything else, such as the
/// conflict copies and temporary files of a sync tool, is ignored.
fn day_files(dir: &Path) -> anyhow::Result<BTreeMap<Date, Vec<DayFile>>> {
    let cannot_read = || format!("cannot read {}", dir.display());
    let mut days: BTreeMap<Date, Vec<DayFile>> = BTreeMap::new();
    for entry in fs::read_dir(dir).with_context(cannot_read)? {
        let entry = entry.with_context(cannot_read)?;
        let Some((day, hash)) = parse_name(&entry.file_name()) else {
            continue;
        };
        // Of the entry itself, so a symbolic link is ignored too.
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_file() {
            days.entry(day).or_default().push(DayFile {
                hash,
                path: entry.path(),
                modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            });
        }
    }
    Ok(days)
}

fn parse_name(name: &OsStr) -> Option<(Date, String)> {
    let (day, hash) = name.to_str()?.strip_suffix(".json")?.split_once('.')?;
    let date: Date = day.parse().ok()?;
    (date.to_string() == day && is_hash(hash)).then(|| (date, hash.to_owned()))
}

fn read_json<T: DeserializeOwned>(path: &Path, max: u64) -> io::Result<T> {
    let invalid = |what: String| Err(io::Error::new(io::ErrorKind::InvalidData, what));
    // A symbolic link could lead out of the folder.
    if !fs::symlink_metadata(path)?.is_file() {
        return invalid("not a regular file".into());
    }
    let mut data = Vec::new();
    File::open(path)?.take(max + 1).read_to_end(&mut data)?;
    if data.len() as u64 > max {
        return invalid(format!("larger than {max} bytes"));
    }
    Ok(serde_json::from_slice(&data)?)
}

/// Writes under a hidden name first, so that no reader sees half a file.
fn write_json(dir: &Path, name: &str, value: &impl Serialize) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let tmp = dir.join(format!(
        "{TMP_PREFIX}{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let write = || {
        let mut out = BufWriter::new(OpenOptions::new().write(true).create_new(true).open(&tmp)?);
        serde_json::to_writer(&mut out, value)?;
        out.flush()?;
        flush_to_disk(out.get_ref())?;
        drop(out);
        fs::rename(&tmp, dir.join(name))
    };
    write().inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// Some network shares cannot do this. A file cut short there is reported by its reader.
fn flush_to_disk(file: &File) -> io::Result<()> {
    // What F_FULLFSYNC returns there on macOS: EINVAL, ENOTTY, ENOTSUP and EOPNOTSUPP.
    let unsupported = |e: &io::Error| {
        e.kind() == io::ErrorKind::Unsupported
            || (cfg!(target_os = "macos") && matches!(e.raw_os_error(), Some(22 | 25 | 45 | 102)))
    };
    match file.sync_all() {
        Err(e) if !unsupported(&e) => Err(e),
        _ => Ok(()),
    }
}

fn remove(path: &Path) -> anyhow::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("cannot remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

fn remove_stale_tmp(dir: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let ours = entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(TMP_PREFIX));
        let stale = || {
            let age = entry.metadata().ok()?.modified().ok()?.elapsed().ok()?;
            Some(age > TMP_MAX_AGE)
        };
        if ours && stale() == Some(true) {
            remove(&entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_day_files_are_recognized() {
        let name = |n: &str| parse_name(OsStr::new(n)).map(|(day, hash)| format!("{day} {hash}"));
        assert_eq!(
            name("2026-12-01.00ff.json").as_deref(),
            Some("2026-12-01 00ff")
        );
        for other in [
            "machine.json",
            "2026-12-01.json",
            "2026-12-01..json",
            "2026-12-01.00ff.json.tmp",
            ".2026-12-01.00ff.json",
            "20261201.00ff.json",
            "2026-13-01.00ff.json",
            "2026-12-01.00ff.sync-conflict-20261202-101500-ABCDEFG.json",
            "2026-12-01.00ff (conflicted copy).json",
            "2026-12-01.../../x.json",
        ] {
            assert_eq!(name(other), None, "{other}");
        }
    }
}
