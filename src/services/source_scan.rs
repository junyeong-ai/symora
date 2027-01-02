//! Reading the project's files as they are now, for the searches that answer
//! from their text.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::time::Instant;

use crate::error::LspError;
use crate::infra::ast::is_identifier_char;

/// What a scan gathered, and what kept it from the rest of the files.
pub struct Scan<A> {
    /// One accumulator per worker. Which files share one is not an order a
    /// caller may read anything from.
    pub gathered: Vec<A>,
    /// Files whose text could not be learned, so what they hold is unknown.
    pub unread: Vec<PathBuf>,
    /// Files over the size cap, which were not read.
    pub oversized: Vec<PathBuf>,
    /// The deadline passed with files left to read.
    pub timed_out: bool,
}

struct Worker<A> {
    gathered: A,
    unread: Vec<PathBuf>,
    oversized: Vec<PathBuf>,
    timed_out: bool,
}

/// Hand `gather` the text of each of `files`, in parallel, with the
/// accumulator of the worker that read it.
///
/// A file holding no text is outside a search rather than a hole in it, and is
/// passed over in silence.
pub async fn scan<A: Default + Send + 'static>(
    files: Vec<PathBuf>,
    max_file_size_bytes: u64,
    deadline: Option<Instant>,
    gather: impl Fn(&mut A, &Path, &str) + Send + Sync + 'static,
) -> Scan<A> {
    let abandoned = Arc::new(AtomicBool::new(false));
    // A blocking task outlives the future that waits for it, and a command
    // stopped by a signal would hold its exit until every file was read.
    let _stop = SetOnDrop(Arc::clone(&abandoned));
    let workers = tokio::task::spawn_blocking(move || {
        crate::infra::in_shares(&files, |share| {
            let mut worker = Worker {
                gathered: A::default(),
                unread: Vec::new(),
                oversized: Vec::new(),
                timed_out: false,
            };
            for file in share {
                if abandoned.load(Ordering::Relaxed) {
                    break;
                }
                if deadline.is_some_and(|end| Instant::now() >= end) {
                    worker.timed_out = true;
                    break;
                }
                match read_text(file, max_file_size_bytes) {
                    FileText::Text(text) => gather(&mut worker.gathered, file, &text),
                    FileText::Outside => {}
                    FileText::Unread => worker.unread.push(file.clone()),
                    FileText::Oversized => worker.oversized.push(file.clone()),
                }
            }
            worker
        })
    })
    .await
    .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()));

    let mut scan = Scan {
        gathered: Vec::with_capacity(workers.len()),
        unread: Vec::new(),
        oversized: Vec::new(),
        timed_out: false,
    };
    for worker in workers {
        scan.gathered.push(worker.gathered);
        scan.unread.extend(worker.unread);
        scan.oversized.extend(worker.oversized);
        scan.timed_out |= worker.timed_out;
    }
    scan.unread.sort();
    scan.oversized.sort();
    scan
}

/// What `gather` makes of every one of `files`, whatever their size. An answer made of some
/// of them alone would read as one made of all, so it is none where the command's time ran
/// out first.
pub async fn scan_all<A: Default + Send + 'static>(
    files: Vec<PathBuf>,
    gather: impl Fn(&mut A, &Path, &str) + Send + Sync + 'static,
) -> Result<Vec<A>, LspError> {
    let count = files.len();
    let scan = scan(files, u64::MAX, crate::infra::deadline::current(), gather).await;
    match scan.timed_out {
        false => Ok(scan.gathered),
        true => Err(LspError::timeout(format!(
            "The time ran out while {count} source files were read"
        ))),
    }
}

/// Whether `name` occurs in `text` as a whole identifier: between characters
/// no identifier holds, or an end of the text.
pub fn spells_identifier(text: &str, name: &str) -> bool {
    text.match_indices(name).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + name.len()..].chars().next();
        !before.is_some_and(is_identifier_char) && !after.is_some_and(is_identifier_char)
    })
}

/// Whether one of `names` occurs in `text` as a whole identifier.
pub fn spells_one_of(text: &str, names: &BTreeSet<String>) -> bool {
    let mut words = text.split(|c| !is_identifier_char(c));
    words.any(|word| names.contains(word))
}

struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

enum FileText {
    Text(String),
    Outside,
    Unread,
    Oversized,
}

fn read_text(file: &Path, max_file_size_bytes: u64) -> FileText {
    let unread = |hides: bool| match hides {
        true => FileText::Unread,
        false => FileText::Outside,
    };
    match std::fs::metadata(file) {
        Ok(metadata) if metadata.is_file() && metadata.len() > max_file_size_bytes => {
            return FileText::Oversized;
        }
        Ok(_) => {}
        Err(error) => return unread(crate::infra::hides_content(&error)),
    }
    match std::fs::read_to_string(file) {
        // A NUL byte marks the file as binary, git's own test.
        Ok(text) if text.contains('\0') => FileText::Outside,
        Ok(text) => FileText::Text(text),
        Err(error) => unread(crate::infra::hides_text(&error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn every_text_file_is_gathered_once_and_each_one_left_out_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let mut files: Vec<PathBuf> = (0..40).map(|n| path(&format!("{n}.txt"))).collect();
        for file in &files {
            std::fs::write(file, file.display().to_string()).unwrap();
        }
        let read = files.clone();
        std::fs::write(path("binary"), b"a\0b").unwrap();
        std::fs::write(path("latin1"), b"\xe9").unwrap();
        std::fs::write(path("large"), "x".repeat(4096)).unwrap();
        // Reading a directory fails without saying what it holds.
        std::fs::create_dir(path("dir")).unwrap();
        files.extend(["binary", "latin1", "large", "dir", "absent"].map(path));

        let scan = scan(files, 1024, None, |seen: &mut Vec<PathBuf>, file, text| {
            assert_eq!(text, file.display().to_string());
            seen.push(file.to_path_buf());
        })
        .await;

        let mut seen: Vec<PathBuf> = scan.gathered.into_iter().flatten().collect();
        seen.sort();
        let mut read = read;
        read.sort();
        assert_eq!(seen, read);
        assert_eq!(scan.unread, [path("dir")]);
        assert_eq!(scan.oversized, [path("large")]);
        assert!(!scan.timed_out);
    }

    #[tokio::test]
    async fn a_passed_deadline_says_files_were_left() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "a").unwrap();
        let scan = scan(
            vec![file],
            1024,
            Some(Instant::now()),
            |n: &mut usize, _, _| *n += 1,
        )
        .await;
        assert!(scan.timed_out);
        let all = scan_all(vec![PathBuf::from("a.rs")], |_: &mut Vec<u32>, _, _| {});
        let all = crate::infra::deadline::scope(std::time::Duration::ZERO, all).await;
        assert!(matches!(all, Err(LspError::Timeout(_))));
        assert_eq!(scan.gathered.iter().sum::<usize>(), 0);
    }
}
