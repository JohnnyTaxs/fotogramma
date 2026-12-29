//! Telling whether a file is still the same one, and giving it another name
//! without ever losing track of it.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

/// Size and date of a file, to notice that it changed meanwhile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStamp {
    pub size: u64,
    pub modified: Option<SystemTime>,
}

impl FileStamp {
    pub fn of(path: &Path) -> Option<Self> {
        let metadata = fs::metadata(path).ok()?;
        Some(Self {
            size: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
}

/// The size of a file and a hash of its start, middle and end: enough to tell
/// two videos apart also when size and date are the same, and cheap for a file
/// of many gigabytes on a network share. A change of a few bytes elsewhere,
/// with the date put back, is not seen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint(String);

const BLOCK: u64 = 64 * 1024;

impl Fingerprint {
    pub fn of(path: &Path) -> io::Result<Self> {
        let mut file = fs::File::open(path)?;
        let size = file.metadata()?.len();
        let mut hasher = Sha256::new();
        for start in [
            0,
            (size / 2).saturating_sub(BLOCK / 2),
            size.saturating_sub(BLOCK),
        ] {
            file.seek(SeekFrom::Start(start))?;
            let mut block = Vec::new();
            (&mut file).take(BLOCK).read_to_end(&mut block)?;
            hasher.update(&block);
        }
        let hash = hasher.finalize();
        let hash: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
        Ok(Self(format!("{size}-{hash}")))
    }

    /// Whether `path` can be read and holds this very content.
    pub fn is_at(&self, path: &Path) -> bool {
        // A link to the file is not the file.
        !path.is_symlink() && Self::of(path).is_ok_and(|found| found == *self)
    }
}

/// What the originals of a batch hold. Each is read once, as early as it can
/// be: while the batch waits for its turn, and while its first files are
/// converted. Thousands of them on a network share take minutes.
#[derive(Clone, Debug, Default)]
pub struct Originals(Arc<OriginalsRead>);

#[derive(Debug, Default)]
struct OriginalsRead {
    /// `None` for one that could not be read, or that a saved queue lacks: it
    /// is never replaced.
    found: Mutex<HashMap<PathBuf, Option<Fingerprint>>>,
    /// Held while one is read: with two readers of the same file the one that
    /// opened it later, and maybe found another film, could end first.
    reading: Mutex<()>,
    started: AtomicBool,
    finished: AtomicBool,
    stopped: AtomicBool,
}

impl Originals {
    /// Those of a resumed queue: only what was saved when it started counts.
    pub fn resumed<'a>(
        paths: impl IntoIterator<Item = &'a PathBuf>,
        saved: &HashMap<PathBuf, Fingerprint>,
    ) -> Self {
        let originals = Self::default();
        originals.found().extend(
            paths
                .into_iter()
                .map(|path| (path.clone(), saved.get(path).cloned())),
        );
        originals
    }

    fn found(&self) -> MutexGuard<'_, HashMap<PathBuf, Option<Fingerprint>>> {
        self.0.found.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Read them on a thread of its own, once, until [`Self::stop`] or until
    /// nobody has the batch any more.
    pub fn read_ahead(&self, paths: Vec<PathBuf>) {
        if self.0.started.swap(true, Ordering::Relaxed) {
            return;
        }
        let batch = Arc::downgrade(&self.0);
        std::thread::spawn(move || {
            for path in paths {
                match batch.upgrade().map(Self) {
                    Some(batch) if !batch.0.stopped.load(Ordering::Relaxed) => batch.of(&path),
                    _ => return,
                };
            }
            if let Some(batch) = batch.upgrade() {
                batch.finished.store(true, Ordering::Release);
            }
        });
    }

    pub fn stop(&self) {
        self.0.stopped.store(true, Ordering::Relaxed);
    }

    /// Whether [`Self::read_ahead`] has come to the end.
    pub fn all_read(&self) -> bool {
        self.0.finished.load(Ordering::Acquire)
    }

    /// What `path` held when it was first asked for.
    pub fn of(&self, path: &Path) -> Option<Fingerprint> {
        let known = || self.found().get(path).cloned();
        if let Some(found) = known() {
            return found;
        }
        let _reading = self.0.reading.lock();
        known().unwrap_or_else(|| {
            let read = Fingerprint::of(path).ok();
            self.found().insert(path.to_path_buf(), read.clone());
            read
        })
    }

    /// Those known so far.
    pub fn known(&self) -> HashMap<PathBuf, Fingerprint> {
        let found = self.found();
        let known = found
            .iter()
            .filter_map(|(path, content)| Some((path.clone(), content.clone()?)));
        known.collect()
    }
}

/// Why a file did not get its new name.
#[derive(Debug)]
pub enum MoveError {
    /// Nothing has moved.
    Failed(io::Error),
    /// Something may have moved, and what is there now is not recognised:
    /// nothing may be deleted or renamed any more.
    Unclear(String),
}

impl std::fmt::Display for MoveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(error) => error.fmt(f),
            Self::Unclear(message) => f.write_str(message),
        }
    }
}

impl From<io::Error> for MoveError {
    fn from(error: io::Error) -> Self {
        Self::Failed(error)
    }
}

/// The error for two paths only the user can sort out.
pub(crate) fn unclear(cause: impl std::fmt::Display, one: &Path, other: &Path) -> MoveError {
    MoveError::Unclear(crate::tr!(
        "{cause}. Non si può dire quale file sia dove, quindi nessuno è stato eliminato: controlla {} e {}",
        "{cause}. It cannot be told which file is where, so none was deleted: check {} and {}",
        one.display(),
        other.display()
    ))
}

/// The two ways a file gets another name. The tests put a network share that
/// loses its answers in their place.
pub(crate) struct Disk<'a> {
    pub link: &'a dyn Fn(&Path, &Path) -> io::Result<()>,
    pub rename: &'a dyn Fn(&Path, &Path) -> io::Result<()>,
}

pub(crate) const DISK: Disk = Disk {
    link: &|from: &Path, to: &Path| fs::hard_link(from, to),
    rename: &|from: &Path, to: &Path| fs::rename(from, to),
};

pub(crate) fn is_gone(path: &Path) -> bool {
    path.symlink_metadata()
        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

/// Whether the disk refuses this name for its length. Only the disk knows:
/// some count bytes, some characters. Nothing is written to ask it.
pub(crate) fn name_too_long(path: &Path) -> bool {
    path.symlink_metadata()
        .is_err_and(|error| error.kind() == io::ErrorKind::InvalidFilename)
}

pub(crate) fn name_too_long_error(path: &Path) -> String {
    crate::tr!(
        "Il nome del file è troppo lungo per aggiungere quello che serve alla conversione: accorcialo e analizza di nuovo la libreria. {}",
        "The name of the file is too long to add what the conversion needs: shorten it and scan the library again. {}",
        path.file_name().unwrap_or_default().to_string_lossy()
    )
}

/// Give `from` the name `to` as well, and fail when something has it already:
/// asking first and moving afterwards would leave a moment for another
/// program. Where the disk has no links the file is moved, over a small file
/// that reserves the name. The first name is left when it could be linked.
pub(crate) fn link_or_move(disk: &Disk, from: &Path, to: &Path) -> Result<(), MoveError> {
    match (disk.link)(from, to) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {}
        done => return Ok(done?),
    }
    // Known before the move, to recognise the file after it.
    let content = Fingerprint::of(from)?;
    let token = format!("fotogramma {:016x}\n", crate::paths::random_number());
    let reserved = |whole: bool| {
        // Never read a film whole to compare it with a line of text.
        !to.is_symlink()
            && to
                .metadata()
                .is_ok_and(|data| data.len() <= token.len() as u64)
            && fs::read(to).is_ok_and(|text| match whole {
                true => text == token.as_bytes(),
                false => token.as_bytes().starts_with(&text),
            })
    };
    let mut place = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    let written = place.write_all(token.as_bytes());
    drop(place);
    if let Err(error) = written {
        if reserved(false) {
            let _ = fs::remove_file(to);
        }
        return Err(error.into());
    }
    let Err(error) = (disk.rename)(from, to) else {
        return Ok(());
    };
    // A network share can do the move and lose the answer: look at what is
    // there, and believe only what is recognised.
    if is_gone(from) && content.is_at(to) {
        Ok(())
    } else if content.is_at(from) && reserved(true) {
        let _ = fs::remove_file(to);
        Err(error.into())
    } else if content.is_at(from) && is_gone(to) {
        Err(error.into())
    } else {
        Err(unclear(error, from, to))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let directory = std::env::temp_dir().join(format!("foto-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        let (from, to) = (directory.join("from"), directory.join("to"));
        fs::write(&from, b"our film").unwrap();
        (directory, from, to)
    }

    /// The move on a disk without links, where `rename` is what the test says.
    fn moved(
        from: &Path,
        to: &Path,
        rename: &dyn Fn(&Path, &Path) -> io::Result<()>,
    ) -> Result<(), MoveError> {
        let link = &|_: &Path, _: &Path| Err(io::ErrorKind::Unsupported.into());
        link_or_move(&Disk { link, rename }, from, to)
    }

    fn lost() -> io::Result<()> {
        Err(io::ErrorKind::TimedOut.into())
    }

    #[test]
    fn an_original_is_what_it_was_when_it_was_first_read() {
        let (directory, file, missing) = scratch("originals");
        let first = Fingerprint::of(&file).unwrap();
        let originals = Originals::default();
        originals.read_ahead(vec![file.clone(), missing.clone()]);
        while !originals.all_read() {
            std::thread::yield_now();
        }
        // Whatever takes their places later does not count.
        for path in [&file, &missing] {
            fs::write(path, b"other").unwrap();
        }
        assert_eq!(originals.of(&file), Some(first.clone()));
        assert_eq!(originals.of(&missing), None);
        let known = originals.known();
        assert_eq!(known, HashMap::from([(file.clone(), first.clone())]));
        // A saved queue that lacks one does not read it now.
        let resumed = Originals::resumed([&file, &missing], &known);
        assert_eq!(resumed.of(&file), Some(first));
        assert_eq!(resumed.of(&missing), None);
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_fingerprint_sees_the_start_the_middle_and_the_end() {
        let (directory, file, _) = scratch("fingerprint");
        let mut bytes = vec![7u8; 1_000_000];
        fs::write(&file, &bytes).unwrap();
        let before = Fingerprint::of(&file).unwrap();
        assert!(before.is_at(&file));
        for place in [0, 500_000, 999_999] {
            bytes[place] = 8;
            fs::write(&file, &bytes).unwrap();
            assert!(!before.is_at(&file), "{place}");
            bytes[place] = 7;
        }
        fs::write(&file, b"").unwrap();
        assert!(Fingerprint::of(&file).unwrap().is_at(&file));
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_move_with_a_lost_answer_is_recognised() {
        let (directory, from, to) = scratch("move-lost");
        let result = moved(&from, &to, &|from, to| {
            fs::rename(from, to)?;
            lost()
        });
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(fs::read(&to).unwrap(), b"our film");
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_move_that_failed_leaves_only_the_file() {
        let (directory, from, to) = scratch("move-failed");
        let result = moved(&from, &to, &|_, _| lost());
        assert!(matches!(result, Err(MoveError::Failed(_))), "{result:?}");
        assert!(from.exists() && !to.exists());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_file_that_is_not_recognised_is_neither_taken_nor_deleted() {
        // Someone else's file is there, whether ours is gone or not.
        // An empty one too: it is not the one that reserved the name.
        for (text, ours_gone) in [("a film of someone else", true), ("", false), ("x", false)] {
            let (directory, from, to) = scratch("move-foreign");
            let result = moved(&from, &to, &|from, to| {
                fs::write(to, text)?;
                if ours_gone {
                    fs::rename(from, from.with_extension("elsewhere"))?;
                }
                lost()
            });
            let Err(MoveError::Unclear(message)) = result else {
                panic!("{text:?}: {result:?}");
            };
            for path in [&from, &to] {
                assert!(message.contains(&path.display().to_string()), "{message}");
            }
            assert_eq!(fs::read_to_string(&to).unwrap(), text);
            assert_eq!(from.exists(), !ours_gone);
            let _ = fs::remove_dir_all(&directory);
        }
    }
}
