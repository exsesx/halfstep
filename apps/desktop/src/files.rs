//! Replacing files so an interrupted write never leaves a half-written one.

use std::{
    ffi::OsString,
    fs,
    io::{self, Write as _},
    path::Path,
};

/// Writes `bytes` to a sibling file and syncs it before renaming it over `path`,
/// so a failed write or a crash leaves an existing file at `path` untouched.
pub(crate) fn write_replacing(path: &Path, bytes: impl AsRef<[u8]>) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let mut pending_name = OsString::from(".");
    pending_name.push(name);
    pending_name.push(".partial");
    let pending = path.with_file_name(pending_name);
    let written = fs::File::create(&pending).and_then(|mut file| {
        file.write_all(bytes.as_ref())?;
        file.sync_all()
    });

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

        write_replacing(&path, "new").expect("replace file");

        assert_eq!(std::fs::read_to_string(&path).expect("read file"), "new");
        assert_eq!(
            std::fs::read_dir(&directory)
                .expect("list directory")
                .count(),
            1,
            "only the file remains"
        );

        assert!(write_replacing(&directory.join("missing/chat.json"), "new").is_err());
        assert_eq!(std::fs::read_to_string(&path).expect("read file"), "new");
        std::fs::remove_dir_all(&directory).expect("test cleanup");
    }
}
