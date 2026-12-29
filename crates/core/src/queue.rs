//! The queue of a running conversion, saved to disk so that it can be resumed
//! after the app was closed or the computer lost power.
//!
//! The file exists only while a queue runs: it is rewritten after each file
//! and removed when the queue ends or is stopped on purpose.

use crate::conversion::ConversionProfile;
use crate::identity::Fingerprint;
use crate::scanner::VideoInfo;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

const VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingQueue {
    version: u32,
    /// What is left to convert, in order.
    pub videos: Vec<VideoInfo>,
    pub profile: ConversionProfile,
    pub destination_dir: PathBuf,
    pub container: String,
    pub replace_original: bool,
    pub min_saving_percent: u8,
    /// On by default, like the setting: queues of older versions lack it.
    #[serde(default = "default_true")]
    pub stop_if_larger: bool,
    /// What each original held when the queue started, for a queue that
    /// replaces them. Queues of older versions lack it.
    #[serde(default)]
    pub fingerprints: HashMap<PathBuf, Fingerprint>,
}

fn default_true() -> bool {
    true
}

/// Held by the one running copy of the app that owns the queue file, so that
/// a second window neither offers nor discards the queue of the first. The
/// system lets go of it when the process ends, however it ends.
pub struct QueueLock(#[allow(dead_code)] fs::File);

impl QueueLock {
    /// `None` when another copy has it. `queue` is the queue file.
    pub fn acquire(queue: &Path) -> Option<Self> {
        fs::create_dir_all(queue.parent()?).ok()?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(queue.with_extension("lock"))
            .ok()?;
        file.try_lock().ok()?;
        Some(Self(file))
    }
}

impl PendingQueue {
    pub fn new(
        videos: Vec<VideoInfo>,
        profile: ConversionProfile,
        destination_dir: PathBuf,
        container: String,
        replace_original: bool,
        min_saving_percent: u8,
        stop_if_larger: bool,
    ) -> Self {
        Self {
            version: VERSION,
            // A path that is not valid Unicode cannot be written in JSON: that
            // file is left out rather than losing the whole queue.
            videos: videos
                .into_iter()
                .filter(|video| video.path.to_str().is_some())
                .collect(),
            profile,
            destination_dir,
            container,
            replace_original,
            min_saving_percent,
            stop_if_larger,
            fingerprints: HashMap::new(),
        }
    }

    /// Keep the fingerprints of the videos that are left.
    pub fn with_fingerprints(mut self, all: &HashMap<PathBuf, Fingerprint>) -> Self {
        let left = self.videos.iter().filter_map(|video| {
            let found = all.get(&video.path)?;
            Some((video.path.clone(), found.clone()))
        });
        self.fingerprints = left.collect();
        self
    }

    /// A missing, unreadable, outdated or empty file means no queue.
    pub fn load(path: &Path) -> Option<Self> {
        let queue: Self = serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
        (queue.version == VERSION && !queue.videos.is_empty()).then_some(queue)
    }

    /// Videos whose file is still there: one that was moved or deleted since
    /// cannot be resumed.
    pub fn still_present(mut self) -> Self {
        self.videos.retain(|video| video.path.is_file());
        self
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let temporary = path.with_extension("json.tmp");
        fs::write(
            &temporary,
            serde_json::to_vec(self).map_err(std::io::Error::other)?,
        )?;
        fs::rename(&temporary, path)
    }

    pub fn remove(path: &Path) {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversion::profile;
    use crate::scanner::Category;

    fn video(path: &Path) -> VideoInfo {
        VideoInfo {
            hdr: false,
            modified: None,
            path: path.to_path_buf(),
            relative_path: "a.mkv".into(),
            name: "a.mkv".into(),
            folder: String::new(),
            extension: "mkv".into(),
            category: Category::Convert,
            codec: Some("h264".into()),
            size: Some(1),
            duration: Some(1.0),
            width: None,
            height: None,
            error: None,
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("foto-queue-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn a_queue_survives_a_round_trip_and_can_be_removed() {
        let directory = scratch("round");
        let present = directory.join("a.mkv");
        fs::write(&present, b"x").unwrap();
        let queue = PendingQueue::new(
            vec![video(&present), video(&directory.join("gone.mkv"))],
            profile("balanced").unwrap(),
            directory.join("out"),
            "mkv".into(),
            false,
            10,
            false,
        );
        let file = directory.join("sub").join("queue.json");
        queue.save(&file).unwrap();
        assert!(!file.with_extension("json.tmp").exists());

        let loaded = PendingQueue::load(&file).expect("a queue");
        assert_eq!(loaded.videos.len(), 2);
        assert_eq!(loaded.profile, profile("balanced").unwrap());
        assert_eq!(loaded.min_saving_percent, 10);
        assert!(!loaded.stop_if_larger);
        // A file that vanished since cannot be resumed.
        let resumable = loaded.still_present();
        assert_eq!(resumable.videos.len(), 1);
        assert_eq!(resumable.videos[0].path, present);

        PendingQueue::remove(&file);
        assert!(PendingQueue::load(&file).is_none());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn fingerprints_are_kept_for_what_is_left_and_missing_in_old_queues() {
        let directory = scratch("fingerprints");
        let (one, two) = (directory.join("a.mkv"), directory.join("b.mkv"));
        fs::write(&one, b"x").unwrap();
        fs::write(&two, b"y").unwrap();
        let of = |path: &PathBuf| (path.clone(), Fingerprint::of(path).unwrap());
        let queue = PendingQueue::new(
            vec![video(&two)],
            profile("fast").unwrap(),
            PathBuf::new(),
            "mkv".into(),
            true,
            0,
            true,
        )
        .with_fingerprints(&HashMap::from([of(&one), of(&two)]));
        let file = directory.join("queue.json");
        queue.save(&file).unwrap();
        let loaded = PendingQueue::load(&file).unwrap();
        assert_eq!(loaded.fingerprints, HashMap::from([of(&two)]));

        let mut old: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        old.as_object_mut().unwrap().remove("fingerprints");
        fs::write(&file, old.to_string()).unwrap();
        assert!(PendingQueue::load(&file).unwrap().fingerprints.is_empty());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn only_one_copy_of_the_app_owns_the_queue() {
        let directory = scratch("lock");
        let file = directory.join("queue.json");
        let first = QueueLock::acquire(&file);
        assert!(first.is_some());
        assert!(QueueLock::acquire(&file).is_none());
        drop(first);
        assert!(QueueLock::acquire(&file).is_some());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn broken_outdated_or_empty_files_are_no_queue() {
        let directory = scratch("bad");
        let file = directory.join("queue.json");
        fs::write(&file, "not json").unwrap();
        assert!(PendingQueue::load(&file).is_none());
        let mut queue = PendingQueue::new(
            vec![],
            profile("fast").unwrap(),
            "o".into(),
            "mkv".into(),
            false,
            0,
            true,
        );
        queue.save(&file).unwrap();
        assert!(PendingQueue::load(&file).is_none(), "nothing left to do");
        queue.videos.push(video(Path::new("/a.mkv")));
        queue.version = 99;
        queue.save(&file).unwrap();
        assert!(PendingQueue::load(&file).is_none(), "another version");
        assert!(PendingQueue::load(&directory.join("missing.json")).is_none());
        let _ = fs::remove_dir_all(&directory);
    }
}
