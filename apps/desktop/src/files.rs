//! Replacing files so an interrupted write never leaves a half-written one.

use std::{
    ffi::OsString,
    fs,
    io::{self, Write as _},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

/// Writes `bytes` to a sibling file and syncs it before renaming it over `path`,
/// so a failed write or a crash leaves an existing file at `path` untouched. The
/// replacement keeps the existing file's permissions.
pub(crate) fn write_replacing(path: &Path, bytes: impl AsRef<[u8]>) -> io::Result<()> {
    // Each write gets its own sibling, so two writes to one path cannot share it.
    static WRITES: AtomicU64 = AtomicU64::new(0);

    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let mut pending_name = OsString::from(".");
    pending_name.push(name);
    pending_name.push(format!(
        ".{}-{}.partial",
        std::process::id(),
        WRITES.fetch_add(1, Ordering::Relaxed)
    ));
    let pending = path.with_file_name(pending_name);
    let mut file = fs::File::create_new(&pending)?;
    let written = (|| {
        if let Ok(existing) = fs::metadata(path) {
            file.set_permissions(existing.permissions())?;
        }
        file.write_all(bytes.as_ref())?;
        file.sync_all()
    })();

    match written.and_then(|()| fs::rename(&pending, path)) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&pending);

            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::write_replacing;

    #[test]
    fn replacing_a_file_leaves_no_partial_file() {
        let directory = std::env::temp_dir().join(format!(
            "halfstep-files-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("time after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("create test directory");
        let path = directory.join("chat.json");
        std::fs::write(&path, "old").expect("write earlier file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("restrict earlier file");

        write_replacing(&path, "new").expect("replace file");

        assert_eq!(std::fs::read_to_string(&path).expect("read file"), "new");
        let mode = std::fs::metadata(&path)
            .expect("stat file")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "the replacement keeps the permissions");
        assert_eq!(
            std::fs::read_dir(&directory)
                .expect("list directory")
                .count(),
            1,
            "only the file remains"
        );

        assert!(write_replacing(&directory.join("missing/chat.json"), "new").is_err());

        let occupied = directory.join("occupied");
        std::fs::create_dir(&occupied).expect("create occupied path");
        std::fs::write(occupied.join("kept"), "kept").expect("fill occupied path");
        assert!(
            write_replacing(&occupied, "new").is_err(),
            "a file cannot replace a non-empty directory"
        );
        assert_eq!(
            std::fs::read_dir(&directory)
                .expect("list directory")
                .count(),
            2,
            "the failed write leaves no partial file"
        );
        assert_eq!(
            std::fs::read_to_string(occupied.join("kept")).expect("read kept file"),
            "kept"
        );
        std::fs::remove_dir_all(&directory).expect("test cleanup");
    }
}
