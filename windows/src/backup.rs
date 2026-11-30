use anyhow::{anyhow, bail, Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::{ReplaceFileW, REPLACEFILE_IGNORE_MERGE_ERRORS};
use windows::Win32::System::SystemInformation::GetLocalTime;

use crate::config::{default_backup_dir, fallback_backup_dir};

static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct ResolvedBackupDir {
    pub path: PathBuf,
    pub used_fallback: bool,
    pub is_custom: bool,
}

pub fn probe_dir_writable(dir: &Path) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(".kbllm_write_probe_{}_{seq}", std::process::id()));
    let ok = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .and_then(|mut f| f.write_all(b"ok"))
        .is_ok();
    let _ = fs::remove_file(&probe);
    ok
}

pub fn resolve_backup_dir(configured: Option<&str>) -> ResolvedBackupDir {
    if let Some(custom) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(custom);
        if probe_dir_writable(&p) {
            return ResolvedBackupDir {
                path: p,
                used_fallback: false,
                is_custom: true,
            };
        }
        let fb = fallback_backup_dir();
        let _ = fs::create_dir_all(&fb);
        return ResolvedBackupDir {
            path: fb,
            used_fallback: true,
            is_custom: false,
        };
    }

    let def = default_backup_dir();
    if probe_dir_writable(&def) {
        return ResolvedBackupDir {
            path: def,
            used_fallback: false,
            is_custom: false,
        };
    }

    let fb = fallback_backup_dir();
    let _ = fs::create_dir_all(&fb);
    ResolvedBackupDir {
        path: fb,
        used_fallback: true,
        is_custom: false,
    }
}

pub fn check_file_not_locked(path: &Path) -> Result<()> {
    match OpenOptions::new().read(true).write(true).share_mode(0).open(path) {
        Ok(_) => Ok(()),
        Err(e) => match e.raw_os_error() {
            Some(32) | Some(33) => {
                bail!(
                    "File is currently open or locked by another application (e.g., Microsoft Word). Close it and try again, or use Save As."
                )
            }
            _ if e.kind() == ErrorKind::PermissionDenied => {
                bail!(
                    "Cannot write to {} (read-only or permission denied): {e}",
                    path.display()
                )
            }
            _ => bail!("Cannot access {}: {e}", path.display()),
        },
    }
}

pub fn local_timestamp_string() -> String {
    let st = unsafe { GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02}_{:02}{:02}{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    )
}

fn is_valid_timestamp_part(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 17
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
        && b[10] == b'_'
        && b[11..17].iter().all(u8::is_ascii_digit)
}

pub fn parse_backup_sort_key(file_name: &str) -> Option<(String, u32)> {
    let base = match file_name.rsplit_once('.') {
        Some((stem, ext)) if !ext.is_empty() => stem,
        Some(_) => return None,
        None => file_name,
    };

    if base.len() > 18 {
        let split_at = base.len() - 18;
        if base.is_char_boundary(split_at) {
            let prefix = &base[..split_at];
            let sep_and_ts = &base[split_at..];
            if !prefix.is_empty()
                && sep_and_ts.starts_with('_')
                && is_valid_timestamp_part(&sep_and_ts[1..])
            {
                return Some((sep_and_ts[1..].to_string(), 0));
            }
        }
    }

    if let Some((before_seq, seq_str)) = base.rsplit_once('_') {
        if !seq_str.is_empty() && seq_str.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(seq) = seq_str.parse::<u32>() {
                if before_seq.len() > 18 {
                    let split_at = before_seq.len() - 18;
                    if before_seq.is_char_boundary(split_at) {
                        let prefix = &before_seq[..split_at];
                        let sep_and_ts = &before_seq[split_at..];
                        if !prefix.is_empty()
                            && sep_and_ts.starts_with('_')
                            && is_valid_timestamp_part(&sep_and_ts[1..])
                        {
                            return Some((sep_and_ts[1..].to_string(), seq));
                        }
                    }
                }
            }
        }
    }

    None
}

fn next_backup_path(backup_dir: &Path, src: &Path, stamp: &str) -> Result<PathBuf> {
    let stem = src
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("document");
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty());

    let format_name = |seq: Option<u32>| -> String {
        let base = match seq {
            None => format!("{stem}_{stamp}"),
            Some(n) => format!("{stem}_{stamp}_{n}"),
        };
        match ext {
            Some(e) => format!("{base}.{e}"),
            None => base,
        }
    };

    let first = backup_dir.join(format_name(None));
    if !first.exists() {
        return Ok(first);
    }
    let mut seq = 1u32;
    loop {
        let cand = backup_dir.join(format_name(Some(seq)));
        if !cand.exists() {
            return Ok(cand);
        }
        seq = seq.checked_add(1).ok_or_else(|| {
            anyhow!("Exhausted backup sequence numbers for {}", src.display())
        })?;
    }
}

pub fn create_backup(src: &Path, backup_dir: &Path) -> Result<PathBuf> {
    create_backup_with_stamp(src, backup_dir, &local_timestamp_string())
}

fn create_backup_with_stamp(src: &Path, backup_dir: &Path, stamp: &str) -> Result<PathBuf> {
    fs::create_dir_all(backup_dir)
        .with_context(|| format!("Failed to create backup directory {}", backup_dir.display()))?;
    let mut inp = File::open(src)
        .with_context(|| format!("Failed to open source file {} for backup", src.display()))?;
    let src_len = inp
        .metadata()
        .with_context(|| format!("Failed to inspect source file {}", src.display()))?
        .len();

    let dest = next_backup_path(backup_dir, src, stamp)?;
    let write_res = (|| -> Result<u64> {
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .with_context(|| format!("Failed to create backup file {}", dest.display()))?;
        let copy_res = (|| -> Result<u64> {
            let copied = std::io::copy(&mut inp, &mut out).with_context(|| {
                format!("Failed to copy {} to backup {}", src.display(), dest.display())
            })?;
            out.flush()?;
            out.sync_all()?;
            Ok(copied)
        })();
        drop(out);
        copy_res
    })();

    let copied = match write_res {
        Ok(n) => n,
        Err(e) => {
            let _ = fs::remove_file(&dest);
            return Err(e);
        }
    };

    let dest_len = match fs::metadata(&dest) {
        Ok(m) => m.len(),
        Err(e) => {
            let _ = fs::remove_file(&dest);
            return Err(e.into());
        }
    };
    if copied != src_len || dest_len != src_len {
        let _ = fs::remove_file(&dest);
        bail!(
            "Backup verification failed for {} (expected {src_len} bytes, wrote {dest_len})",
            dest.display()
        );
    }

    Ok(dest)
}

pub fn prune_backups(backup_dir: &Path, keep_last: usize) -> usize {
    let keep = keep_last.max(1);
    let Ok(entries) = fs::read_dir(backup_dir) else {
        return 0;
    };

    let mut managed: Vec<((String, u32, String), PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Some((stamp, seq)) = parse_backup_sort_key(name) {
            managed.push(((stamp, seq, name.to_string()), path));
        }
    }

    if managed.len() <= keep {
        return 0;
    }

    managed.sort_by(|a, b| a.0.cmp(&b.0));
    let to_delete = managed.len() - keep;
    let mut deleted = 0usize;
    for (_, path) in managed.into_iter().take(to_delete) {
        if fs::remove_file(path).is_ok() {
            deleted += 1;
        }
    }
    deleted
}

fn wide_null(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn replace_file_atomic(target: &Path, tmp: &Path) -> Result<()> {
    if target.exists() {
        let target_w = wide_null(target);
        let tmp_w = wide_null(tmp);
        let res = unsafe {
            ReplaceFileW(
                PCWSTR(target_w.as_ptr()),
                PCWSTR(tmp_w.as_ptr()),
                PCWSTR::null(),
                REPLACEFILE_IGNORE_MERGE_ERRORS,
                None,
                None,
            )
        };
        if res.is_ok() {
            return Ok(());
        }
        let first_err = res.unwrap_err();
        if fs::rename(tmp, target).is_ok() {
            return Ok(());
        }
        bail!(
            "Could not replace {} (close the file if it is open in another program): {first_err}",
            target.display()
        );
    }

    fs::rename(tmp, target)
        .with_context(|| format!("Failed to save {}", target.display()))?;
    Ok(())
}

fn make_tmp_path(target: &Path) -> Result<PathBuf> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("Failed to create destination folder {}", parent.display()))?;
    let name = target
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Invalid target filename {}", target.display()))?;
    Ok(parent.join(format!(".{name}.kbllm.tmp")))
}

pub fn atomic_save_with_backup<F, V>(
    target: &Path,
    backup_dir: &Path,
    keep_last: usize,
    write_tmp: F,
    validate_tmp: V,
) -> Result<PathBuf>
where
    F: FnOnce(&Path) -> Result<()>,
    V: FnOnce(&Path) -> Result<()>,
{
    if !target.exists() {
        bail!("Target file does not exist: {}", target.display());
    }
    check_file_not_locked(target)?;

    let backup_path = create_backup(target, backup_dir)?;
    let tmp_path = make_tmp_path(target)?;
    let _ = fs::remove_file(&tmp_path);

    if let Err(err) = write_tmp(&tmp_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    let meta_len = match fs::metadata(&tmp_path) {
        Ok(m) => m.len(),
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(err.into());
        }
    };
    if meta_len == 0 {
        let _ = fs::remove_file(&tmp_path);
        bail!("Refusing to overwrite {} with an empty output file", target.display());
    }

    if let Err(err) = validate_tmp(&tmp_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = replace_file_atomic(target, &tmp_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    prune_backups(backup_dir, keep_last);
    Ok(backup_path)
}

pub fn atomic_save_new_file<F, V>(target: &Path, write_tmp: F, validate_tmp: V) -> Result<()>
where
    F: FnOnce(&Path) -> Result<()>,
    V: FnOnce(&Path) -> Result<()>,
{
    if target.exists() {
        check_file_not_locked(target)?;
    }

    let tmp_path = make_tmp_path(target)?;
    let _ = fs::remove_file(&tmp_path);

    if let Err(err) = write_tmp(&tmp_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    let meta_len = match fs::metadata(&tmp_path) {
        Ok(m) => m.len(),
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(err.into());
        }
    };
    if meta_len == 0 {
        let _ = fs::remove_file(&tmp_path);
        bail!("Refusing to save an empty output file");
    }

    if let Err(err) = validate_tmp(&tmp_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = replace_file_atomic(target, &tmp_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "kbllm_backup_test_{name}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_backup_sort_key_only_matches_managed_timestamps() {
        assert_eq!(
            parse_backup_sort_key("Report_2026-11-21_143022.docx"),
            Some(("2026-11-21_143022".to_string(), 0))
        );
        assert_eq!(
            parse_backup_sort_key("my_doc_v2_2026-11-21_143022_3.md"),
            Some(("2026-11-21_143022".to_string(), 3))
        );
        assert_eq!(parse_backup_sort_key("unrelated.txt"), None);
        assert_eq!(parse_backup_sort_key("notes_2026-11-21.txt"), None);
        assert_eq!(parse_backup_sort_key("2026-11-21_143022.txt"), None);
        assert_eq!(parse_backup_sort_key("Résumé — draft_notes_v1.docx"), None);
        assert_eq!(parse_backup_sort_key("日本語ファイル名_longer_2.txt"), None);
        assert_eq!(
            parse_backup_sort_key("Résumé_2026-11-21_143022.docx"),
            Some(("2026-11-21_143022".to_string(), 0))
        );
    }

    #[test]
    fn backup_collision_and_pruning_preserve_unrelated_files() {
        let root = temp_dir("prune");
        let backup_dir = root.join("Backups");
        fs::create_dir_all(&backup_dir).unwrap();

        let src = root.join("Report.txt");
        fs::write(&src, b"original body").unwrap();
        let unrelated = backup_dir.join("unrelated.txt");
        fs::write(&unrelated, b"keep me").unwrap();

        let b1 = create_backup_with_stamp(&src, &backup_dir, "2026-11-21_100000").unwrap();
        let b2 = create_backup_with_stamp(&src, &backup_dir, "2026-11-21_100000").unwrap();
        let b3 = create_backup_with_stamp(&src, &backup_dir, "2026-11-21_100005").unwrap();

        assert_eq!(b1.file_name().unwrap(), "Report_2026-11-21_100000.txt");
        assert_eq!(b2.file_name().unwrap(), "Report_2026-11-21_100000_1.txt");
        assert_eq!(b3.file_name().unwrap(), "Report_2026-11-21_100005.txt");

        let deleted = prune_backups(&backup_dir, 2);
        assert_eq!(deleted, 1);
        assert!(!b1.exists());
        assert!(b2.exists());
        assert!(b3.exists());
        assert!(unrelated.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn atomic_save_aborts_on_validation_failure_without_touching_target() {
        let root = temp_dir("validate_fail");
        let backup_dir = root.join("Backups");
        let target = root.join("notes.txt");
        fs::write(&target, b"original contents").unwrap();

        let res = atomic_save_with_backup(
            &target,
            &backup_dir,
            20,
            |tmp| {
                fs::write(tmp, b"corrupt")?;
                Ok(())
            },
            |_tmp| bail!("simulated validation failure"),
        );

        assert!(res.is_err());
        assert_eq!(fs::read(&target).unwrap(), b"original contents");
        assert!(!root.join(".notes.txt.kbllm.tmp").exists());
        let backups: Vec<_> = fs::read_dir(&backup_dir).unwrap().collect();
        assert_eq!(backups.len(), 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn check_file_not_locked_detects_exclusive_handle() {
        let root = temp_dir("lock");
        let target = root.join("doc.txt");
        fs::write(&target, b"hello").unwrap();

        let held = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&target)
            .unwrap();
        assert!(check_file_not_locked(&target).is_err());
        drop(held);
        assert!(check_file_not_locked(&target).is_ok());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn atomic_save_with_backup_happy_path_and_failure_isolation() {
        let root = temp_dir("atomic_paths");
        let backup_dir = root.join("Backups");
        let target = root.join("essay.txt");
        fs::write(&target, b"original version 1").unwrap();

        // Happy path: target updated, backup holds exact original bytes, no .kbllm.tmp left.
        let b1 = atomic_save_with_backup(
            &target,
            &backup_dir,
            2,
            |tmp| {
                fs::write(tmp, b"updated version 2")?;
                Ok(())
            },
            |_tmp| Ok(()),
        )
        .unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"updated version 2");
        assert_eq!(fs::read(&b1).unwrap(), b"original version 1");
        assert!(!root.join(".essay.txt.kbllm.tmp").exists());

        // Add a second backup so count == keep_last (2).
        let b2 = create_backup_with_stamp(&target, &backup_dir, "2099-01-01_000001").unwrap();
        assert!(b2.exists());

        // Failure 1: write_tmp returns Err -> target intact, tmp gone, existing backups NOT pruned.
        let err_write = atomic_save_with_backup(
            &target,
            &backup_dir,
            1,
            |tmp| {
                fs::write(tmp, b"partial")?;
                bail!("disk write error");
            },
            |_tmp| Ok(()),
        );
        assert!(err_write.is_err());
        assert_eq!(fs::read(&target).unwrap(), b"updated version 2");
        assert!(!root.join(".essay.txt.kbllm.tmp").exists());
        assert!(b1.exists() && b2.exists());

        // Failure 2: write_tmp writes 0 bytes -> refused, target intact, existing backups NOT pruned.
        let err_empty = atomic_save_with_backup(
            &target,
            &backup_dir,
            1,
            |tmp| {
                fs::write(tmp, b"")?;
                Ok(())
            },
            |_tmp| Ok(()),
        );
        assert!(err_empty.is_err());
        assert_eq!(fs::read(&target).unwrap(), b"updated version 2");
        assert!(!root.join(".essay.txt.kbllm.tmp").exists());
        assert!(b1.exists() && b2.exists());

        // Failure 3: missing target file.
        let missing = root.join("does_not_exist.txt");
        assert!(atomic_save_with_backup(
            &missing,
            &backup_dir,
            1,
            |tmp| {
                fs::write(tmp, b"x")?;
                Ok(())
            },
            |_tmp| Ok(()),
        )
        .is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn atomic_save_new_file_handles_success_and_rejects_empty_or_invalid() {
        let root = temp_dir("new_file");
        let dest = root.join("copy.txt");

        assert!(atomic_save_new_file(
            &dest,
            |tmp| {
                fs::write(tmp, b"")?;
                Ok(())
            },
            |_tmp| Ok(()),
        )
        .is_err());
        assert!(!dest.exists());
        assert!(!root.join(".copy.txt.kbllm.tmp").exists());

        assert!(atomic_save_new_file(
            &dest,
            |tmp| {
                fs::write(tmp, b"bad")?;
                Ok(())
            },
            |_tmp| bail!("bad format"),
        )
        .is_err());
        assert!(!dest.exists());
        assert!(!root.join(".copy.txt.kbllm.tmp").exists());

        atomic_save_new_file(
            &dest,
            |tmp| {
                fs::write(tmp, b"clean copy")?;
                Ok(())
            },
            |_tmp| Ok(()),
        )
        .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"clean copy");
        assert!(!root.join(".copy.txt.kbllm.tmp").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_backups_clamps_keep_zero_preserves_dirs_and_handles_edge_filenames() {
        let root = temp_dir("prune_edge");
        let backup_dir = root.join("Backups");
        let nested_dir = backup_dir.join("2020-01-01_000000");
        fs::create_dir_all(&nested_dir).unwrap();

        let no_ext = root.join("README");
        fs::write(&no_ext, b"readme").unwrap();
        let multi_dot = root.join("archive.tar.txt");
        fs::write(&multi_dot, b"archive").unwrap();
        let unrelated = backup_dir.join("manual_backup.bak");
        fs::write(&unrelated, b"keep").unwrap();

        let b1 = create_backup_with_stamp(&no_ext, &backup_dir, "2026-11-21_090000").unwrap();
        let b2 = create_backup_with_stamp(&no_ext, &backup_dir, "2026-11-21_090000").unwrap();
        let b3 = create_backup_with_stamp(&multi_dot, &backup_dir, "2026-11-21_090001").unwrap();
        let b4 = create_backup_with_stamp(&multi_dot, &backup_dir, "2026-11-21_090002").unwrap();

        assert_eq!(b1.file_name().unwrap(), "README_2026-11-21_090000");
        assert_eq!(b2.file_name().unwrap(), "README_2026-11-21_090000_1");
        assert_eq!(
            b3.file_name().unwrap(),
            "archive.tar_2026-11-21_090001.txt"
        );
        assert_eq!(
            b4.file_name().unwrap(),
            "archive.tar_2026-11-21_090002.txt"
        );

        // keep_last = 0 must clamp to keeping at least 1 newest managed backup.
        let deleted = prune_backups(&backup_dir, 0);
        assert_eq!(deleted, 3);
        assert!(!b1.exists());
        assert!(!b2.exists());
        assert!(!b3.exists());
        assert!(b4.exists());
        assert!(unrelated.exists());
        assert!(nested_dir.is_dir());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_backup_dir_uses_writable_custom_and_falls_back_on_file_path() {
        let root = temp_dir("resolve_dir");
        let custom_dir = root.join("MyBackups");
        let resolved = resolve_backup_dir(Some(custom_dir.to_str().unwrap()));
        assert_eq!(resolved.path, custom_dir);
        assert!(resolved.is_custom);
        assert!(!resolved.used_fallback);

        // A path pointing to an existing regular file is not a writable directory.
        let blocking_file = root.join("not_a_dir");
        fs::write(&blocking_file, b"file").unwrap();
        let fallback = resolve_backup_dir(Some(blocking_file.to_str().unwrap()));
        assert!(fallback.used_fallback);
        assert!(!fallback.is_custom);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn readonly_and_locked_files_abort_save_without_corruption() {
        let root = temp_dir("readonly_lock");
        let backup_dir = root.join("Backups");
        let ro_target = root.join("readonly.txt");
        fs::write(&ro_target, b"immutable content").unwrap();

        let orig_perms = fs::metadata(&ro_target).unwrap().permissions();
        let mut perms = orig_perms.clone();
        perms.set_readonly(true);
        fs::set_permissions(&ro_target, perms).unwrap();

        let lock_err = check_file_not_locked(&ro_target).unwrap_err();
        assert!(lock_err.to_string().contains("read-only"));

        let save_err = atomic_save_with_backup(
            &ro_target,
            &backup_dir,
            5,
            |tmp| {
                fs::write(tmp, b"should not write")?;
                Ok(())
            },
            |_tmp| Ok(()),
        );
        assert!(save_err.is_err());
        assert_eq!(fs::read(&ro_target).unwrap(), b"immutable content");
        assert!(!backup_dir.exists());
        assert!(!root.join(".readonly.txt.kbllm.tmp").exists());

        fs::set_permissions(&ro_target, orig_perms).unwrap();

        // Locked target file via exclusive handle.
        let locked_target = root.join("locked.txt");
        fs::write(&locked_target, b"locked content").unwrap();
        let held = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&locked_target)
            .unwrap();

        assert!(atomic_save_with_backup(
            &locked_target,
            &backup_dir,
            5,
            |tmp| {
                fs::write(tmp, b"new")?;
                Ok(())
            },
            |_tmp| Ok(()),
        )
        .is_err());
        assert!(atomic_save_new_file(
            &locked_target,
            |tmp| {
                fs::write(tmp, b"new")?;
                Ok(())
            },
            |_tmp| Ok(()),
        )
        .is_err());
        drop(held);
        assert_eq!(fs::read(&locked_target).unwrap(), b"locked content");
        assert!(!root.join(".locked.txt.kbllm.tmp").exists());

        let _ = fs::remove_dir_all(&root);
    }
}
