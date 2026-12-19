//! Temporary files a stopped write leaves behind (a crash, a failed conversion or
//! download, a file Windows kept busy): the hourly `TempFilesTask` removes what nothing
//! touched for a day. See docs/MEDIA_FILES.md "Temporary files".

use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime},
};

/// What a temporary file or folder may stay untouched before it is removed: far more
/// than any write takes, while a live write keeps touching its files.
pub const TEMP_FILES_MAX_AGE: Duration = Duration::from_secs(24 * 3600);

/// What a pass removed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Removed {
    pub entries: usize,
    pub bytes: u64,
}

/// Removes each entry of `folder`, but those whose name starts with one of `kept`, that nothing touched since
/// `max_age` before `now`: a file by its last change, a folder by the newest change of
/// anything in it. An entry that can't be removed (still open on Windows) is left to the
/// next pass. A missing `folder` has nothing to remove.
pub fn remove_untouched(
    folder: &Path,
    kept: &[&str],
    now: SystemTime,
    max_age: Duration,
) -> Removed {
    let mut removed = Removed::default();
    let Ok(entries) = fs::read_dir(folder) else {
        return removed;
    };
    for entry in entries.flatten() {
        if kept
            .iter()
            .any(|prefix| entry.file_name().to_string_lossy().starts_with(prefix))
        {
            continue;
        }
        let path = entry.path();
        let Some((changed, bytes)) = last_change(&path) else {
            continue;
        };
        if now.duration_since(changed).unwrap_or_default() < max_age {
            continue;
        }
        let is_folder = fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir());
        let result = if is_folder {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        if result.is_ok() {
            removed.entries += 1;
            removed.bytes += bytes;
        }
    }
    removed
}

/// The newest change of `path` and of everything in it, with its size. Links are not
/// followed.
fn last_change(path: &Path) -> Option<(SystemTime, u64)> {
    let metadata = fs::symlink_metadata(path).ok()?;
    let mut changed = metadata.modified().ok()?;
    if !metadata.is_dir() {
        return Some((changed, metadata.len()));
    }
    let mut bytes = 0;
    for entry in fs::read_dir(path).ok()?.flatten() {
        if let Some((entry_changed, entry_bytes)) = last_change(&entry.path()) {
            changed = changed.max(entry_changed);
            bytes += entry_bytes;
        }
    }
    Some((changed, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set_changed(path: &Path, changed: SystemTime) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(changed)
            .unwrap();
    }

    #[test]
    fn only_what_nothing_touched_for_long_goes() {
        let root = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let day = Duration::from_secs(24 * 3600);
        let old = now - day - Duration::from_secs(60);

        let stale_file = root.path().join("stale");
        fs::write(&stale_file, b"12345").unwrap();
        set_changed(&stale_file, old);

        let fresh_file = root.path().join("fresh");
        fs::write(&fresh_file, b"1").unwrap();

        // A folder counts its own last change too (an entry added or removed).
        let stale_folder = root.path().join("stale-folder");
        fs::create_dir(&stale_folder).unwrap();
        fs::write(stale_folder.join("part"), b"123").unwrap();
        set_changed(&stale_folder.join("part"), old);

        // A folder with one file still being written stays, old files and all.
        let live_folder = root.path().join("live-folder");
        fs::create_dir_all(live_folder.join("inner")).unwrap();
        fs::write(live_folder.join("old"), b"1").unwrap();
        set_changed(&live_folder.join("old"), old);
        fs::write(live_folder.join("inner").join("segment"), b"1").unwrap();

        // A kept folder stays, however old: kept names are prefixes.
        let kept = root.path().join("kept");
        fs::create_dir(&kept).unwrap();
        fs::write(kept.join("picture"), b"1").unwrap();
        set_changed(&kept.join("picture"), old);

        // Setting a folder's own time isn't portable: the folders are judged again from
        // a day ahead, when everything in them is past the age.
        let later = now + day + Duration::from_secs(60);
        let removed = remove_untouched(root.path(), &["kep"], now, day);
        assert_eq!(
            removed,
            Removed {
                entries: 1,
                bytes: 5
            }
        );
        assert!(!stale_file.exists());
        assert!(fresh_file.exists() && live_folder.exists() && stale_folder.exists());

        // A day later, everything but the kept folder is past the age.
        let removed = remove_untouched(root.path(), &["kept"], later, day);
        assert_eq!(removed.entries, 3);
        assert!(!fresh_file.exists() && !live_folder.exists() && !stale_folder.exists());
        assert!(kept.join("picture").exists());
    }

    #[test]
    fn a_missing_folder_has_nothing_to_remove() {
        let root = tempfile::tempdir().unwrap();
        let removed = remove_untouched(
            &root.path().join("missing"),
            &[],
            SystemTime::now(),
            TEMP_FILES_MAX_AGE,
        );
        assert_eq!(removed, Removed::default());
    }
}
