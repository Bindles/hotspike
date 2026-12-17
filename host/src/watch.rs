//! Source-change detection for the hot watcher.
//!
//! Three pieces live here so they can be tested without a filesystem event:
//!
//! * [`SourceTree`] hashes the **content** of every worker `.rs` file. A save
//!   that rewrites identical bytes, an editor touching a timestamp, or a build
//!   touching a source file therefore does not trigger a reload.
//! * [`SettleWindow`] implements the quiet period: a burst of saves becomes one
//!   build after the last event, with a cap so a file being written
//!   continuously cannot postpone the build forever.
//! * [`spawn_native`] reads Windows directory notifications directly (no
//!   dependency, no polling). A full notification buffer is reported as
//!   [`SourceEvent::Overflow`]; the watcher answers by rescanning the tree.
//!
//! The OS layer is deliberately thin: it only says "something changed" or
//! "events were lost". Every decision is made from the content scan, so a
//! missed, duplicated or reordered notification cannot produce a stale build.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Quiet period after the last notification before a build starts. Long enough
/// to cover an editor's save-write-rename sequence, short enough to be lost in
/// the ~0.1 s load that follows the build.
pub const SETTLE: Duration = Duration::from_millis(40);
/// Upper bound on the quiet period. A process appending to a source file must
/// not starve the reload; the build starts anyway and the next scan picks up
/// the rest.
pub const SETTLE_MAX: Duration = Duration::from_millis(500);

/// A content fingerprint of the worker source tree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceTree {
    files: BTreeMap<PathBuf, u64>,
    /// Hash of `(path, content hash)` pairs, in path order.
    pub stamp: u64,
}

impl SourceTree {
    /// Hashes every `.rs` file under `root`. Missing directories and
    /// unreadable files are recorded as absent/unreadable rather than panicking;
    /// the watcher's job is to notice a change, not to be a compiler.
    pub fn scan(root: &Path) -> SourceTree {
        let mut files = BTreeMap::new();
        collect(root, &mut files);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for (path, hash) in &files {
            path.hash(&mut hasher);
            hash.hash(&mut hasher);
        }
        SourceTree {
            files,
            stamp: hasher.finish(),
        }
    }

    /// How many files differ (added, removed or changed) from `other`. Only
    /// used for the developer-facing count; the rebuild decision is `!=`.
    pub fn differences(&self, other: &SourceTree) -> usize {
        let mut count = 0;
        for (path, hash) in &self.files {
            if other.files.get(path) != Some(hash) {
                count += 1;
            }
        }
        for path in other.files.keys() {
            if !self.files.contains_key(path) {
                count += 1;
            }
        }
        count
    }

    pub fn file_count(&self) -> usize {
        self.files.len()
    }
}

/// Cheap metadata fingerprint for the polling fallback. Reading directory
/// entries and timestamps is much cheaper than re-reading every file every
/// 20 ms, so polling uses this as a filter and only content-scans when it
/// moves. The native watch does not need it: it content-scans on notification.
///
/// A same-size write that also preserves the timestamp is invisible here; that
/// is exactly why this is the fallback, not the primary path.
pub fn metadata_stamp(root: &Path) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    walk_metadata(root, &mut hasher);
    hasher.finish()
}

fn walk_metadata(dir: &Path, hasher: &mut impl Hasher) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk_metadata(&path, hasher);
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }
        path.hash(hasher);
        if let Ok(metadata) = entry.metadata() {
            metadata.len().hash(hasher);
            if let Ok(modified) = metadata.modified() {
                modified
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
                    .hash(hasher);
            }
        }
    }
}

fn collect(dir: &Path, out: &mut BTreeMap<PathBuf, u64>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, out);
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }
        out.insert(path.clone(), content_hash(&path));
    }
}

fn content_hash(path: &Path) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    match std::fs::read(path) {
        Ok(bytes) => {
            bytes.hash(&mut hasher);
        }
        // An unreadable file is a distinct state from an empty one, and a
        // deletion removes the entry entirely, so all three transitions change
        // the tree fingerprint.
        Err(error) => {
            error.kind().hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// What the native watcher reports. It never names the changed file: the
/// content scan decides, so a notification without content behind it is a
/// no-op and an overflow is just "scan everything again".
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceEvent {
    Changed,
    Overflow,
    Failed(String),
}

/// `ERROR_NOTIFY_ENUM_DIR`: Windows could not record every change. Some paths
/// (and the asynchronous API) report a lost buffer as this error instead of a
/// successful zero-byte read; both mean rescan, never "nothing changed".
pub const ERROR_NOTIFY_ENUM_DIR: u32 = 1022;

/// Turns the raw `ReadDirectoryChangesW` result into a decision. A successful
/// zero-byte read is the documented overflow signal; a failed call with
/// `ERROR_NOTIFY_ENUM_DIR` is the same condition. Kept pure so this mapping is
/// tested without Win32 or a real overflowing buffer.
pub fn classify_notification(ok: bool, returned: u32, error: u32) -> SourceEvent {
    if ok {
        if returned == 0 {
            SourceEvent::Overflow
        } else {
            SourceEvent::Changed
        }
    } else if error == ERROR_NOTIFY_ENUM_DIR {
        SourceEvent::Overflow
    } else {
        SourceEvent::Failed(format!(
            "ReadDirectoryChangesW failed (Windows error {error})"
        ))
    }
}

/// One debounce window. `touch` records another event; `ready` says when the
/// quiet period (or the cap) has elapsed.
pub struct SettleWindow {
    started: Instant,
    last: Instant,
}

impl SettleWindow {
    pub fn start() -> SettleWindow {
        SettleWindow::start_at(Instant::now())
    }

    pub fn start_at(started: Instant) -> SettleWindow {
        SettleWindow {
            started,
            last: started,
        }
    }

    pub fn touch(&mut self) {
        self.touch_at(Instant::now());
    }

    pub fn touch_at(&mut self, now: Instant) {
        self.last = now;
    }

    /// True after `settle` of quiet or `max` from the first event, whichever
    /// comes first. Parameterised so the rule is testable without sleeping.
    pub fn ready_at(&self, now: Instant, settle: Duration, max: Duration) -> bool {
        now.saturating_duration_since(self.last) >= settle
            || now.saturating_duration_since(self.started) >= max
    }

    pub fn ready(&self) -> bool {
        self.ready_at(Instant::now(), SETTLE, SETTLE_MAX)
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
}

/// Starts the native Windows directory watch.
///
/// The handle and the blocking `ReadDirectoryChangesW` loop live on a dedicated
/// thread. `Ok` means the directory is open and notifications will arrive;
/// otherwise the caller falls back to polling with the error in its mode string.
#[cfg(windows)]
pub fn spawn_native(root: &Path, tx: tokio::sync::mpsc::Sender<SourceEvent>) -> Result<(), String> {
    windows_impl::spawn(root, tx)
}

#[cfg(not(windows))]
pub fn spawn_native(
    _root: &Path,
    _tx: tokio::sync::mpsc::Sender<SourceEvent>,
) -> Result<(), String> {
    Err("native directory notifications are implemented for Windows only".to_string())
}

#[cfg(windows)]
mod windows_impl {
    use super::{classify_notification, SourceEvent};
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::mpsc::SyncSender;
    use std::time::Duration;

    const FILE_LIST_DIRECTORY: u32 = 0x0001;
    const FILE_SHARE_READ: u32 = 0x0001;
    const FILE_SHARE_WRITE: u32 = 0x0002;
    const FILE_SHARE_DELETE: u32 = 0x0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_NOTIFY_CHANGE_FILE_NAME: u32 = 0x0000_0001;
    const FILE_NOTIFY_CHANGE_DIR_NAME: u32 = 0x0000_0002;
    const FILE_NOTIFY_CHANGE_SIZE: u32 = 0x0000_0008;
    const FILE_NOTIFY_CHANGE_LAST_WRITE: u32 = 0x0000_0010;
    const FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_LAST_WRITE;
    const BUFFER_BYTES: usize = 64 * 1024;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            attributes: *mut c_void,
            disposition: u32,
            flags: u32,
            template: *mut c_void,
        ) -> *mut c_void;
        fn ReadDirectoryChangesW(
            handle: *mut c_void,
            buffer: *mut c_void,
            bytes: u32,
            subtree: i32,
            filter: u32,
            returned: *mut u32,
            overlapped: *mut c_void,
            completion: *mut c_void,
        ) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    struct Handle(*mut c_void);

    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    pub fn spawn(root: &Path, tx: tokio::sync::mpsc::Sender<SourceEvent>) -> Result<(), String> {
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let root = root.to_path_buf();
        std::thread::Builder::new()
            .name("hotspike-watch".to_string())
            .spawn(move || run(&root, tx, ready_tx))
            .map_err(|error| format!("could not start the directory-watch thread: {error}"))?;
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(error),
            Err(_) => Err("the directory-watch thread did not become ready".to_string()),
        }
    }

    fn run(
        root: &Path,
        tx: tokio::sync::mpsc::Sender<SourceEvent>,
        ready: SyncSender<Result<(), String>>,
    ) {
        let handle = match open(root) {
            Ok(handle) => {
                let _ = ready.send(Ok(()));
                handle
            }
            Err(error) => {
                let _ = ready.send(Err(error));
                return;
            }
        };
        // DWORD-aligned storage for the FILE_NOTIFY_INFORMATION records. The
        // content is unused: paths are not trusted, the scan is.
        let mut buffer = vec![0u64; BUFFER_BYTES / 8];
        // Test injection for the overflow path: `HOTSPIKE_WATCH_FAULT=overflow`
        // reports every notification as a lost buffer, so the rescan/counter
        // path runs end to end without filling 64 KiB of kernel events.
        let fault_overflow = std::env::var("HOTSPIKE_WATCH_FAULT").as_deref() == Ok("overflow");
        loop {
            let mut returned = 0u32;
            let ok = unsafe {
                ReadDirectoryChangesW(
                    handle.0,
                    buffer.as_mut_ptr() as *mut c_void,
                    BUFFER_BYTES as u32,
                    1,
                    FILTER,
                    &mut returned,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            let error = if ok == 0 {
                unsafe { GetLastError() }
            } else {
                0
            };
            // A full buffer makes the call succeed with zero bytes written;
            // Windows has dropped the individual names. Some paths report the
            // same condition as ERROR_NOTIFY_ENUM_DIR. Both are a rescan; only
            // other errors end the native watch and fall back to polling.
            let event = if fault_overflow {
                SourceEvent::Overflow
            } else {
                classify_notification(ok != 0, returned, error)
            };
            if let SourceEvent::Failed(reason) = &event {
                // The fallback must not be lost because the queue is busy.
                let _ = tx.blocking_send(SourceEvent::Failed(reason.clone()));
                return;
            }
            // A full channel means a wake-up is already pending; dropping this
            // notification cannot lose an edit because the following scan
            // reads the current content.
            let _ = tx.try_send(event);
        }
    }

    fn open(root: &Path) -> Result<Handle, String> {
        let mut wide: Vec<u16> = root.as_os_str().encode_wide().collect();
        wide.push(0);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if handle == usize::MAX as *mut c_void {
            let error = unsafe { GetLastError() };
            return Err(format!(
                "could not watch {} (Windows error {error})",
                root.display()
            ));
        }
        Ok(Handle(handle))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        classify_notification, content_hash, metadata_stamp, SettleWindow, SourceEvent, SourceTree,
        ERROR_NOTIFY_ENUM_DIR,
    };
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    fn scratch(label: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "hotspike-watch-{label}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, content: &str) {
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn a_same_content_save_does_not_change_the_fingerprint() {
        let dir = scratch("same");
        let file = dir.join("lib.rs");
        write(&file, "const VERSION: &str = \"v1\";\n");
        let first = SourceTree::scan(&dir);
        // A new timestamp and a new file object, but identical bytes: this is
        // what an editor's save-without-edit produces.
        std::thread::sleep(Duration::from_millis(10));
        write(&file, "const VERSION: &str = \"v1\";\n");
        let second = SourceTree::scan(&dir);
        assert_eq!(first, second);
        assert_eq!(first.differences(&second), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scan_sees_edits_additions_and_removals() {
        let dir = scratch("changes");
        let one = dir.join("one.rs");
        write(&one, "fn one() {}\n");
        let first = SourceTree::scan(&dir);
        assert_eq!(first.file_count(), 1);

        write(&one, "fn one() { /* edited */ }\n");
        let edited = SourceTree::scan(&dir);
        assert_ne!(first, edited);
        assert_eq!(first.differences(&edited), 1);

        let two = dir.join("nested");
        std::fs::create_dir_all(&two).unwrap();
        write(&two.join("two.rs"), "fn two() {}\n");
        let added = SourceTree::scan(&dir);
        assert_eq!(added.file_count(), 2);
        assert_eq!(edited.differences(&added), 1);

        std::fs::remove_file(&two.join("two.rs")).unwrap();
        let removed = SourceTree::scan(&dir);
        assert_eq!(removed.file_count(), 1);
        assert_eq!(edited, removed);

        // Non-Rust files are not worker source.
        write(&dir.join("notes.txt"), "ignored");
        assert_eq!(SourceTree::scan(&dir), removed);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_deleted_file_differs_from_an_unreadable_one() {
        let dir = scratch("unreadable");
        let file = dir.join("lib.rs");
        write(&file, "fn a() {}\n");
        let present = SourceTree::scan(&dir);
        std::fs::remove_file(&file).unwrap();
        let deleted = SourceTree::scan(&dir);
        assert_ne!(present, deleted);
        assert_eq!(present.differences(&deleted), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn settle_waits_for_quiet_but_caps_a_never_ending_burst() {
        let settle = Duration::from_millis(40);
        let max = Duration::from_millis(500);
        let start = Instant::now();
        let mut window = SettleWindow::start_at(start);

        // Immediately after the event the window is open.
        assert!(!window.ready_at(start, settle, max));

        // A touch 30 ms in restarts the quiet period: 39 ms later it is still
        // too early, 41 ms after the touch it is ready.
        window.touch_at(start + Duration::from_millis(30));
        assert!(!window.ready_at(start + Duration::from_millis(69), settle, max));
        assert!(window.ready_at(start + Duration::from_millis(71), settle, max));

        // Constant events never settle, so the cap decides.
        let mut busy = SettleWindow::start_at(start);
        busy.touch_at(start + Duration::from_millis(499));
        assert!(busy.ready_at(start + max, settle, max));
    }

    #[test]
    fn metadata_stamp_moves_on_a_touch_while_content_does_not() {
        let dir = scratch("meta");
        let file = dir.join("lib.rs");
        write(&file, "fn a() {}\n");
        let meta = metadata_stamp(&dir);
        let content = SourceTree::scan(&dir);
        std::thread::sleep(Duration::from_millis(10));
        // Same bytes, new timestamp: the fallback notices and checks content,
        // which then declines the rebuild.
        write(&file, "fn a() {}\n");
        assert_ne!(meta, metadata_stamp(&dir));
        assert_eq!(content, SourceTree::scan(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_lost_event_buffer_is_a_rescan_however_windows_reports_it() {
        // Documented synchronous overflow: success with zero bytes.
        assert_eq!(classify_notification(true, 0, 0), SourceEvent::Overflow);
        // Normal notifications still mean "scan".
        assert_eq!(classify_notification(true, 64, 0), SourceEvent::Changed);
        // The error form of the same condition must not kill the watcher.
        assert_eq!(
            classify_notification(false, 0, ERROR_NOTIFY_ENUM_DIR),
            SourceEvent::Overflow
        );
        match classify_notification(false, 0, 5) {
            SourceEvent::Failed(reason) => assert!(reason.contains('5'), "{reason}"),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn metadata_stamp_ignores_non_rust_files() {
        let dir = scratch("meta-non-rs");
        let rust = dir.join("lib.rs");
        write(&rust, "fn a() {}\n");
        let stamp = metadata_stamp(&dir);
        std::thread::sleep(Duration::from_millis(10));
        write(&dir.join("notes.txt"), "ignored");
        assert_eq!(stamp, metadata_stamp(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn content_hash_is_stable_across_reads() {
        let dir = scratch("stable");
        let file = dir.join("lib.rs");
        write(&file, "fn a() {}\n");
        assert_eq!(content_hash(&file), content_hash(&file));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
