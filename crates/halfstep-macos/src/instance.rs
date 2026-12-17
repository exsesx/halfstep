use std::{
    env,
    fs::{self, File, TryLockError},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use objc2_foundation::{NSDistributedNotificationCenter, NSString, ns_string};

const STATE_READY: &[u8] = b"ready\n";
const STATE_CLOSING: &[u8] = b"closing\n";

/// Keeps one Halfstep process in charge of the current user's application data.
///
/// Acquire this before creating provider connections, refreshing tokens, or opening
/// session storage. Retain it on the main stack for the entire application run.
/// The operating system releases the lock when the process exits, including after
/// a crash. The empty lock file stays in place so every launch locks the same file.
#[derive(Debug)]
#[must_use]
pub struct InstanceGuard {
    lock_file: File,
}

impl InstanceGuard {
    /// Attempts to become the primary app instance using the user's Halfstep data directory.
    ///
    /// Retries for up to two seconds so a terminating instance can release its lock,
    /// returning immediately when a running instance has already marked itself ready.
    /// `Some` holds the exclusive lock. `None` means an existing instance still owns it;
    /// request that instance to open, then exit without initializing application state.
    /// This covers both packaged launches and `cargo run` without a bundle identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the home directory is unavailable or the instance lock
    /// cannot be opened or acquired for a reason other than an existing owner.
    pub fn acquire_for_user() -> io::Result<Option<Self>> {
        let home = env::var_os("HOME").ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "home directory is unavailable")
        })?;
        let directory = PathBuf::from(home).join("Library/Application Support/Halfstep");

        Self::acquire_with_retry(&directory, Duration::from_secs(2))
    }

    /// Marks this primary instance as initialized and listening for reopen notifications,
    /// so a second launch can wake it immediately instead of waiting for a shutdown handoff.
    pub fn mark_ready(&mut self) {
        self.write_state(STATE_READY);
    }

    /// Marks this primary instance as shutting down, so a relaunch waits for the lock
    /// instead of assuming this process will stay alive to open its window.
    pub fn mark_closing(&mut self) {
        self.write_state(STATE_CLOSING);
    }

    fn write_state(&mut self, state: &[u8]) {
        if self.lock_file.seek(SeekFrom::Start(0)).is_ok()
            && self.lock_file.set_len(0).is_ok()
            && self.lock_file.write_all(state).is_ok()
        {
            let _ = self.lock_file.flush();
        }
    }

    fn acquire_with_retry(directory: &Path, wait: Duration) -> io::Result<Option<Self>> {
        fs::create_dir_all(directory)?;
        let mut lock_file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("instance.lock"))?;
        let deadline = Instant::now() + wait;

        loop {
            match lock_file.try_lock() {
                Ok(()) => {
                    let mut guard = Self { lock_file };
                    guard.write_state(b"");

                    return Ok(Some(guard));
                }
                Err(TryLockError::WouldBlock) => {
                    if owner_is_ready(&mut lock_file) {
                        return Ok(None);
                    }
                }
                Err(TryLockError::Error(error)) => return Err(error),
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }

            std::thread::sleep(remaining.min(Duration::from_millis(50)));
        }
    }

    #[cfg(test)]
    fn try_acquire(directory: &Path) -> io::Result<Option<Self>> {
        fs::create_dir_all(directory)?;
        let lock_file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("instance.lock"))?;

        match lock_file.try_lock() {
            Ok(()) => {
                let mut guard = Self { lock_file };
                guard.write_state(b"");

                Ok(Some(guard))
            }
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
}

fn owner_is_ready(lock_file: &mut File) -> bool {
    let mut state = [0u8; 16];
    if lock_file.seek(SeekFrom::Start(0)).is_err() {
        return false;
    }
    let Ok(read) = lock_file.read(&mut state) else {
        return false;
    };

    &state[..read] == STATE_READY
}

/// Asks the primary instance to open its existing expanded window, without a payload.
///
/// Call only after [`InstanceGuard::acquire_for_user`] returns `None`, then exit.
/// This posts a public distributed notification within the current login session;
/// it does not initialize an application, open a socket, or transmit credentials.
/// Delivery is asynchronous without an acknowledgment. If both processes launch
/// together before the primary observer exists, the primary still opens normally.
pub fn request_existing_instance_open() {
    // SAFETY: The notification has an immutable name and no object or user-info
    // payload. Foundation retains the name while delivering it asynchronously.
    unsafe {
        NSDistributedNotificationCenter::defaultCenter()
            .postNotificationName_object_userInfo_deliverImmediately(
                open_notification_name(),
                None,
                None,
                true,
            );
    }
}

pub(super) fn open_notification_name() -> &'static NSString {
    ns_string!("dev.exsesx.halfstep.open-existing-instance")
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;

    static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

    fn test_directory() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("test clock is after Unix epoch")
            .as_nanos();
        let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);

        env::temp_dir().join(format!(
            "halfstep-instance-{}-{nonce}-{sequence}",
            std::process::id()
        ))
    }

    #[test]
    fn exclusive_owner_blocks_another_handle_and_releases_when_dropped() {
        let directory = test_directory();
        let primary = InstanceGuard::try_acquire(&directory)
            .expect("open primary lock")
            .expect("first instance acquires lock");

        let second = InstanceGuard::try_acquire(&directory).expect("open second lock handle");

        assert!(
            second.is_none(),
            "a second instance must not own application state"
        );

        drop(primary);
        let next = InstanceGuard::try_acquire(&directory)
            .expect("reopen existing lock file")
            .expect("closing the owner releases its lock");

        assert!(
            directory.join("instance.lock").is_file(),
            "the lock file must remain stable across launches"
        );

        drop(next);
        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn storage_errors_are_not_reported_as_an_existing_instance() {
        let directory = test_directory();
        fs::write(&directory, "not a directory").expect("create obstructing test file");

        let result = InstanceGuard::try_acquire(&directory);

        assert!(
            result.is_err(),
            "unusable storage must stop startup with an error"
        );
        fs::remove_file(directory).expect("remove test file");
    }

    #[test]
    fn retry_acquires_after_a_terminating_instance_releases_its_lock() {
        let directory = test_directory();
        let primary = InstanceGuard::try_acquire(&directory)
            .expect("open primary lock")
            .expect("first instance acquires lock");
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(75));
            drop(primary);
        });

        let next = InstanceGuard::acquire_with_retry(&directory, Duration::from_secs(2))
            .expect("retry lock")
            .expect("acquire released lock");

        release.join().expect("release thread");
        drop(next);
        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn retry_defers_to_an_instance_that_keeps_running() {
        let directory = test_directory();
        let primary = InstanceGuard::try_acquire(&directory)
            .expect("open primary lock")
            .expect("first instance acquires lock");

        let next = InstanceGuard::acquire_with_retry(&directory, Duration::from_millis(75))
            .expect("retry lock");

        assert!(next.is_none());
        drop(primary);
        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn ready_instance_defers_immediately_without_waiting() {
        let directory = test_directory();
        let mut primary = InstanceGuard::try_acquire(&directory)
            .expect("open primary lock")
            .expect("first instance acquires lock");
        primary.mark_ready();

        let started = Instant::now();
        let next = InstanceGuard::acquire_with_retry(&directory, Duration::from_secs(2))
            .expect("retry lock");

        assert!(next.is_none());
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "ready owner should not make a relaunch wait"
        );
        drop(primary);
        fs::remove_dir_all(directory).expect("remove test directory");
    }
}
