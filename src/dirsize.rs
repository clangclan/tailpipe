//! Folder sizes: everything below a folder, all levels, walked a slice at a time so a caller
//! can report progress, give up, or share a thread between several folders.
//!
//! Links and junctions are not followed and transfer temp files are not counted, the same
//! as folder listings and transfers.

use std::fs::DirEntry;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The running totals of one folder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirSize {
    /// Bytes of all files below the folder.
    pub bytes: u64,
    /// Number of files below the folder.
    pub files: u64,
    /// True once the whole tree has been walked; before that the totals only grow.
    pub done: bool,
    /// Some folders below could not be read, so the totals are a lower bound.
    pub partial: bool,
}

/// One step of a stream of folder sizes (a listing's subfolders, one after another).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SizeEvent {
    /// A listed folder's name and its totals so far (`done` once that folder is finished).
    Size(String, DirSize),
    /// Nothing new yet (the other side is busy); ask again.
    Waiting,
    /// Every folder has been sent, or the stream broke.
    End,
}

/// Walks one folder tree. Folders that cannot be read are skipped and make the totals
/// `partial`.
///
/// Each folder is read to the end and closed within one step (its entries wait in memory),
/// so between steps the walker holds no handle that would stop a folder being renamed.
pub struct Walker {
    /// Folders still to read.
    stack: Vec<PathBuf>,
    /// Entries of folders already read, not yet looked at.
    pending: Vec<DirEntry>,
    total: DirSize,
}

impl Walker {
    pub fn new(dir: &Path) -> Walker {
        Walker { stack: vec![dir.to_path_buf()], pending: Vec::new(), total: DirSize::default() }
    }

    /// Walk for about `budget` (at least a few entries), then return the totals so far;
    /// `done` is set once nothing is left. A folder is always read whole, so one with very
    /// many entries can take a step past the budget.
    pub fn step(&mut self, budget: Duration) -> DirSize {
        if self.total.done {
            return self.total;
        }
        let deadline = Instant::now() + budget;
        let mut work = 0u32;
        loop {
            work += 1;
            if work.is_multiple_of(64) && Instant::now() >= deadline {
                return self.total;
            }
            let Some(ent) = self.pending.pop() else {
                let Some(dir) = self.stack.pop() else {
                    self.total.done = true;
                    return self.total;
                };
                self.read(&dir);
                // Reading a folder is the slow part: count it as a full round of work.
                work = work.next_multiple_of(64) - 1;
                continue;
            };
            let name = ent.file_name();
            if name.to_str().is_some_and(crate::pathutil::names_transfer_temp) {
                continue;
            }
            let Ok(md) = ent.metadata() else {
                self.total.partial = true;
                continue;
            };
            if !matches!(crate::fsio::metadata_redirects(&ent.path(), &md), Ok(false)) {
                continue;
            }
            if md.is_dir() {
                self.stack.push(ent.path());
            } else {
                self.total.bytes = self.total.bytes.saturating_add(md.len());
                self.total.files += 1;
            }
        }
    }

    /// Read all of `dir` into `pending` and close it again.
    fn read(&mut self, dir: &Path) {
        match std::fs::read_dir(dir) {
            Ok(rd) => {
                for ent in rd {
                    match ent {
                        Ok(ent) => self.pending.push(ent),
                        Err(_) => {
                            self.total.partial = true;
                            break;
                        }
                    }
                }
            }
            Err(_) => self.total.partial = true,
        }
    }

    /// Walk to the end.
    pub fn finish(&mut self) -> DirSize {
        loop {
            let s = self.step(Duration::from_secs(3600));
            if s.done {
                return s;
            }
        }
    }
}

/// Background mode for the calling thread while it lives: lowest CPU and I/O priority, so
/// folder walks give way to transfers and everything else (Windows; a no-op elsewhere).
/// Entering again while already in background mode changes nothing, and dropping that inner
/// guard leaves the outer one in effect. Stays on the thread that entered it (not `Send`).
pub struct BackgroundGuard {
    /// This guard switched background mode on, so it switches it off again.
    began: bool,
    _thread_bound: std::marker::PhantomData<*const ()>,
}

impl BackgroundGuard {
    pub fn enter() -> BackgroundGuard {
        #[cfg(windows)]
        // SAFETY: the current thread's pseudo handle is always valid.
        let began = unsafe {
            use windows_sys::Win32::System::Threading::{
                GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
            };
            SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN as i32) != 0
        };
        #[cfg(not(windows))]
        let began = false;
        BackgroundGuard { began, _thread_bound: std::marker::PhantomData }
    }
}

impl Drop for BackgroundGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.began {
            // SAFETY: as in `enter`; this is the thread that began background mode.
            unsafe {
                use windows_sys::Win32::System::Threading::{
                    GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_END,
                };
                SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END as i32);
            }
        }
        #[cfg(not(windows))]
        let _ = self.began;
    }
}

/// Everything below `dir`.
pub fn total(dir: &Path) -> DirSize {
    Walker::new(dir).finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tailpipe-dirsize-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn counts_every_level() {
        let d = tmp("levels");
        std::fs::create_dir_all(d.join("a/b/c")).unwrap();
        std::fs::create_dir_all(d.join("빈 폴더")).unwrap();
        std::fs::write(d.join("top.bin"), vec![0u8; 1000]).unwrap();
        std::fs::write(d.join("a/one.txt"), b"12345").unwrap();
        std::fs::write(d.join("a/b/c/deep.txt"), vec![1u8; 70_000]).unwrap();
        assert_eq!(total(&d), DirSize { bytes: 71_005, files: 3, done: true, partial: false });
        assert_eq!(total(&d.join("빈 폴더")), DirSize { bytes: 0, files: 0, done: true, partial: false });
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn small_steps_reach_the_same_total() {
        let d = tmp("steps");
        for i in 0..300 {
            let sub = d.join(format!("d{}", i % 7));
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join(format!("f{i}")), vec![0u8; i]).unwrap();
        }
        let mut w = Walker::new(&d);
        let mut last = DirSize::default();
        let mut steps = 0;
        loop {
            let s = w.step(Duration::ZERO);
            assert!(s.bytes >= last.bytes && s.files >= last.files, "totals only grow");
            last = s;
            steps += 1;
            if s.done {
                break;
            }
        }
        assert!(steps > 1, "a zero budget still stops after a slice");
        assert_eq!(last, DirSize { bytes: (0..300u64).sum(), files: 300, done: true, partial: false });
        assert_eq!(w.step(Duration::ZERO), last, "a finished walker stays finished");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_folder_is_empty_done_and_partial() {
        let d = tmp("missing");
        assert_eq!(total(&d.join("없음")), DirSize { bytes: 0, files: 0, done: true, partial: true });
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn temp_files_are_not_counted() {
        let d = tmp("temp");
        std::fs::write(d.join("real.txt"), b"abc").unwrap();
        std::fs::write(d.join(".0123456789abcdef0123456789abcdef.tsft.part"), vec![0u8; 5000]).unwrap();
        assert_eq!(total(&d), DirSize { bytes: 3, files: 1, done: true, partial: false });
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(windows)]
    #[test]
    fn junctions_are_not_followed() {
        let d = tmp("junction");
        let outside = tmp("junction-target");
        std::fs::write(outside.join("big.bin"), vec![0u8; 9000]).unwrap();
        std::fs::write(d.join("own.txt"), b"xy").unwrap();
        let ok = std::process::Command::new("cmd")
            .arg("/c")
            .arg("mklink")
            .arg("/J")
            .arg(d.join("link"))
            .arg(&outside)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "mklink /J");
        assert_eq!(total(&d), DirSize { bytes: 2, files: 1, done: true, partial: false });
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn folders_being_walked_can_be_renamed_between_steps() {
        let d = tmp("rename");
        let walked = d.join("parent/walked");
        // Many entries in the walked folder and in one below it: a zero-budget step stops
        // in the middle of a folder.
        for i in 0..300 {
            std::fs::create_dir_all(walked.join("sub")).unwrap();
            std::fs::write(walked.join(format!("f{i}")), b"x").unwrap();
            std::fs::write(walked.join(format!("sub/g{i}")), b"y").unwrap();
        }
        let mut w = Walker::new(&walked);
        let mut renamed = 0;
        loop {
            let s = w.step(Duration::ZERO);
            if s.done {
                break;
            }
            // The walked folder, the one below it and the parent: none is held open.
            for (from, to) in [
                (walked.join("sub"), walked.join("sub2")),
                (walked.clone(), d.join("parent/walked2")),
                (d.join("parent"), d.join("parent2")),
            ] {
                if let Err(e) = std::fs::rename(&from, &to) {
                    panic!("rename {} between steps: {e}", from.display());
                }
                std::fs::rename(&to, &from).unwrap();
            }
            renamed += 1;
        }
        assert!(renamed >= 2, "the walk took {renamed} steps");
        assert_eq!(w.step(Duration::ZERO), DirSize { bytes: 600, files: 600, done: true, partial: false });
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Denies the current user listing a folder until dropped.
    struct Locked {
        dir: PathBuf,
        #[cfg(windows)]
        user: String,
    }

    impl Locked {
        #[cfg(windows)]
        fn new(dir: &Path) -> Locked {
            let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
                (Ok(d), Ok(u)) => format!("{d}\\{u}"),
                (_, u) => u.expect("USERNAME"),
            };
            let l = Locked { dir: dir.to_path_buf(), user };
            let ok = std::process::Command::new("icacls")
                .arg(&l.dir)
                .args(["/deny", &format!("{}:(RD)", l.user)])
                .output()
                .expect("run icacls")
                .status
                .success();
            assert!(ok, "icacls /deny failed");
            assert!(std::fs::read_dir(&l.dir).is_err(), "the folder should not be listable now");
            l
        }
    }

    impl Drop for Locked {
        fn drop(&mut self) {
            #[cfg(windows)]
            let _ = std::process::Command::new("icacls").arg(&self.dir).args(["/remove:d", &self.user]).output();
        }
    }

    #[cfg(windows)]
    #[test]
    fn unreadable_folders_make_the_totals_partial() {
        let d = tmp("partial");
        std::fs::write(d.join("a.txt"), b"abc").unwrap();
        std::fs::create_dir_all(d.join("mid/locked")).unwrap();
        std::fs::write(d.join("mid/locked/secret.txt"), vec![0u8; 5000]).unwrap();
        std::fs::write(d.join("mid/b.txt"), b"bb").unwrap();
        std::fs::create_dir_all(d.join("open")).unwrap();
        std::fs::write(d.join("open/c.txt"), b"c").unwrap();
        {
            let _lock = Locked::new(&d.join("mid/locked"));
            assert_eq!(total(&d), DirSize { bytes: 6, files: 3, done: true, partial: true });
            assert_eq!(total(&d.join("mid")), DirSize { bytes: 2, files: 1, done: true, partial: true });
            assert_eq!(total(&d.join("open")), DirSize { bytes: 1, files: 1, done: true, partial: false });
            // The walked folder itself unreadable.
            assert_eq!(total(&d.join("mid/locked")), DirSize { bytes: 0, files: 0, done: true, partial: true });
        }
        assert_eq!(total(&d), DirSize { bytes: 5006, files: 4, done: true, partial: false });
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Whether the calling thread is in background mode: beginning it again fails then.
    #[cfg(windows)]
    fn in_background_mode() -> bool {
        use windows_sys::Win32::Foundation::{ERROR_THREAD_MODE_ALREADY_BACKGROUND, GetLastError};
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN, THREAD_MODE_BACKGROUND_END,
        };
        // SAFETY: the current thread's pseudo handle is always valid.
        unsafe {
            if SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN as i32) != 0 {
                SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END as i32);
                return false;
            }
            GetLastError() == ERROR_THREAD_MODE_ALREADY_BACKGROUND
        }
    }

    #[cfg(windows)]
    #[test]
    fn background_guard_lowers_the_thread_until_dropped() {
        std::thread::spawn(|| {
            assert!(!in_background_mode());
            let outer = BackgroundGuard::enter();
            assert!(in_background_mode());
            // Nested: dropping the inner guard leaves the outer one in effect.
            drop(BackgroundGuard::enter());
            assert!(in_background_mode());
            drop(outer);
            assert!(!in_background_mode());
        })
        .join()
        .unwrap();
    }
}
