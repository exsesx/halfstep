//! Replacing files so an interrupted write never leaves a half-written one.

use std::{
    ffi::OsString,
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

/// A file saved off the UI thread. Writes run one at a time and each writes the
/// newest queued bytes, so an older save never lands after a newer one. Bytes that
/// fail to write stay queued until a newer save replaces them.
#[derive(Debug)]
pub(crate) struct QueuedFile {
    path: PathBuf,
    queued: Mutex<Option<Vec<u8>>>,
    writing: Mutex<()>,
}

impl QueuedFile {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            queued: Mutex::new(None),
            writing: Mutex::new(()),
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Replaces whatever is queued; the next [`Self::write_queued`] writes it.
    pub(crate) fn queue(&self, bytes: Vec<u8>) {
        *self.queued.lock().unwrap_or_else(PoisonError::into_inner) = Some(bytes);
    }

    /// Writes the newest queued bytes once any write already running finishes.
    /// Returns `None` when nothing is queued: an earlier call wrote the bytes, or
    /// none were queued. On failure the bytes stay queued, so a later call retries
    /// them. Blocks, so the UI calls it from a background task, or at quit.
    pub(crate) fn write_queued(&self) -> Option<io::Result<()>> {
        let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        let bytes = self
            .queued
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()?;
        let written = match self.path.parent() {
            Some(parent) => fs::create_dir_all(parent),
            None => Ok(()),
        };

        let written = written.and_then(|()| write_replacing(&self.path, &bytes));

        if written.is_err() {
            self.queued
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert(bytes);
        }

        Some(written)
    }
}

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

    use super::{QueuedFile, write_replacing};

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

    #[test]
    fn a_queued_file_writes_only_the_newest_save() {
        let directory = std::env::temp_dir().join(format!(
            "halfstep-queued-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("time after epoch")
                .as_nanos()
        ));
        let file = QueuedFile::new(directory.join("nested/settings.json"));

        file.queue(b"first".to_vec());
        file.queue(b"second".to_vec());
        let written = file.write_queued();
        let again = file.write_queued();

        assert!(matches!(written, Some(Ok(()))), "{written:?}");
        assert!(again.is_none(), "nothing is left to write");
        assert_eq!(
            std::fs::read_to_string(file.path()).expect("read file"),
            "second"
        );
        std::fs::remove_dir_all(&directory).expect("test cleanup");
    }

    #[test]
    fn a_failed_queued_write_is_retried_without_a_new_save() {
        let directory = std::env::temp_dir().join(format!(
            "halfstep-queued-retry-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("time after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("create test directory");
        let blocker = directory.join("blocked");
        std::fs::write(&blocker, "a file where the folder belongs").expect("block folder");
        let file = QueuedFile::new(blocker.join("settings.json"));

        file.queue(b"instructions".to_vec());
        let failed = file.write_queued();
        std::fs::remove_file(&blocker).expect("unblock folder");
        let retried = file.write_queued();

        assert!(matches!(failed, Some(Err(_))), "{failed:?}");
        assert!(matches!(retried, Some(Ok(()))), "{retried:?}");
        assert_eq!(
            std::fs::read_to_string(file.path()).expect("read file"),
            "instructions"
        );
        std::fs::remove_dir_all(&directory).expect("test cleanup");
    }
}
