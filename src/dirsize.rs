//! Folder sizes: everything below a folder, all levels, walked a slice at a time so a caller
//! can report progress, give up, or share a thread between several folders.
//!
//! Links and junctions are not followed and transfer temp files are not counted, the same
//! as folder listings and transfers.

use std::fs::ReadDir;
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

/// Walks one folder tree. Folders that cannot be read are skipped.
pub struct Walker {
    stack: Vec<PathBuf>,
    current: Option<ReadDir>,
    total: DirSize,
}

impl Walker {
    pub fn new(dir: &Path) -> Walker {
        Walker { stack: vec![dir.to_path_buf()], current: None, total: DirSize::default() }
    }

    /// Walk for about `budget` (at least a few entries), then return the totals so far;
    /// `done` is set once nothing is left.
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
            let Some(rd) = self.current.as_mut() else {
                match self.stack.pop() {
                    Some(d) => self.current = std::fs::read_dir(&d).ok(),
                    None => {
                        self.total.done = true;
                        return self.total;
                    }
                }
                continue;
            };
            let Some(ent) = rd.next() else {
                self.current = None;
                continue;
            };
            let Ok(ent) = ent else { continue };
            let name = ent.file_name();
            if name.to_str().is_some_and(crate::pathutil::names_transfer_temp) {
                continue;
            }
            let Ok(md) = ent.metadata() else { continue };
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
    fn missing_folder_is_empty_and_done() {
        let d = tmp("missing");
        assert_eq!(total(&d.join("없음")), DirSize { bytes: 0, files: 0, done: true, partial: false });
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
}
