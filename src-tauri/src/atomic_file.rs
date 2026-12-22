//! Replaces small private files as a whole, so a crash or power loss leaves either the
//! previous contents or the new ones, never a truncated file.
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flush {
    /// The contents reach the disk before the rename does. A power loss can still bring
    /// back the previous file; quitting or crashing cannot.
    Ordered,
    /// Also waits until the drive has emptied its own cache, which takes far longer.
    Durable,
}

/// Errors start with a stage such as `sync_failed`, so callers can add their own prefix.
pub fn replace(path: &Path, contents: &[u8], flush: Flush) -> Result<(), String> {
    let directory = path.parent().ok_or("directory_missing")?;
    let name = path.file_stem().ok_or("file_name_missing")?;
    create_private_directory(directory).map_err(|error| format!("directory_failed: {error}"))?;
    let temporary = directory.join(format!(
        ".{}-{}-{}.tmp",
        name.to_string_lossy(),
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let result = write(&temporary, contents, flush).and_then(|()| {
        fs::rename(&temporary, path).map_err(|error| format!("replace_failed: {error}"))
    });
    if let Err(original) = result {
        return match fs::remove_file(&temporary) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                Err(format!("{original}; cleanup_failed: {error}"))
            }
            _ => Err(original),
        };
    }
    Ok(())
}

fn write(path: &Path, contents: &[u8], flush: Flush) -> Result<(), String> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|error| format!("write_failed: {error}"))?;
    file.write_all(contents)
        .and_then(|()| match flush {
            Flush::Ordered => sync_ordered(&file),
            Flush::Durable => file.sync_all(),
        })
        .map_err(|error| format!("sync_failed: {error}"))
}

fn sync_ordered(file: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // The descriptor stays open for the call, and this command takes no argument.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) } != -1 {
            return Ok(());
        }
    }
    // Some volumes, such as network homes, do not support the barrier.
    file.sync_all()
}

fn create_private_directory(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directory(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "wuwatappo-atomic-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        path
    }

    #[test]
    fn replaces_the_whole_file_privately_and_leaves_no_temporary_file() {
        let directory = directory("replace");
        let path = directory.join("nested").join("settings.json");
        for flush in [Flush::Ordered, Flush::Durable] {
            replace(&path, b"a longer first version", flush).unwrap();
            replace(&path, b"second", flush).unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"second");
        }
        let names: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["settings.json"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_failed_replacement_names_its_stage_and_cleans_up() {
        let directory = directory("failure");
        // A non-empty directory cannot be replaced by a file.
        let path = directory.join("settings.json");
        fs::create_dir_all(path.join("occupied")).unwrap();
        let error = replace(&path, b"new", Flush::Ordered).unwrap_err();
        assert!(error.starts_with("replace_failed: "), "{error}");
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
        fs::remove_dir_all(directory).unwrap();
    }
}
