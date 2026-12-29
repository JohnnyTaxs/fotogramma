//! Background scan and conversion workers. No UI calls happen on these threads:
//! every update travels through a channel to the GUI thread.

use eframe::egui;
use fotogramma_core::cache::ScanCache;
use fotogramma_core::conversion::{
    allocate_output_path, allocate_partial_path, build_ffmpeg_args, earlier_results, finish_output,
    output_dir_for, profile_for_video, ConversionProfile,
};
use fotogramma_core::formatting::SpaceChange;
use fotogramma_core::i18n::tr_str;
use fotogramma_core::media_tools::{ffmpeg_path, ffprobe_path, ffprobe_version, prepare_command};
use fotogramma_core::queue::PendingQueue;
use fotogramma_core::scanner::{
    common_folder, discover_videos_filtered, probe_video, probe_videos_cached, run_captured,
    DiscoveryWarning, ScanFilter, VideoInfo,
};
use fotogramma_core::streams::{container_for, cover_args, read_streams, StreamInfo, StreamPlan};
use fotogramma_core::update::{self, InstallTarget, Release};
use fotogramma_core::verification::{
    check_replaceable, copy_date, is_source_error, read_log, replace_verified_output,
    validate_conversion_output, Expected, FileStamp, Fingerprint, Log, MoveError, Originals,
};
use std::cell::Cell;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[derive(Clone, Debug)]
pub enum ScanMessage {
    Progress {
        processed: usize,
        total: Option<usize>,
        current: String,
    },
    Completed {
        videos: Vec<VideoInfo>,
        warnings: Vec<DiscoveryWarning>,
        cancelled: bool,
        /// Results taken from the cache instead of `ffprobe`.
        from_cache: usize,
        /// Videos to convert that an earlier conversion already made a file for.
        already_converted: Vec<(PathBuf, PathBuf)>,
    },
    Failed(String),
}

/// What a scan is allowed to reuse.
#[derive(Clone, Debug, Default)]
pub struct ScanOptions {
    /// The cache file, or `None` to probe everything.
    pub cache_file: Option<PathBuf>,
    /// The output folder of the settings, to find earlier conversions.
    pub output_dir: String,
    /// The extensions and names the scan leaves out.
    pub filter: ScanFilter,
}

pub fn spawn_scan(
    directory: PathBuf,
    options: ScanOptions,
    cancel: Arc<AtomicBool>,
    ctx: egui::Context,
) -> Receiver<ScanMessage> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        if let Err(message) = run_scan(&directory, &options, &cancel, &sender, &ctx) {
            let _ = sender.send(ScanMessage::Failed(message));
        }
        ctx.request_repaint();
    });
    receiver
}

fn run_scan(
    directory: &std::path::Path,
    options: &ScanOptions,
    cancel: &Arc<AtomicBool>,
    sender: &Sender<ScanMessage>,
    ctx: &egui::Context,
) -> Result<(), String> {
    // Fail before walking a large library when ffprobe is missing.
    ffprobe_path()?;
    let mut warnings = Vec::new();

    let mut discovered = |found: usize, current: &str| {
        let _ = sender.send(ScanMessage::Progress {
            processed: found,
            total: None,
            current: current.to_string(),
        });
        ctx.request_repaint();
    };
    let mut discovery_error = |path: &std::path::Path, message: &str| {
        warnings.push(DiscoveryWarning {
            path: path.to_path_buf(),
            message: message.to_string(),
        });
    };
    let candidates = discover_videos_filtered(
        directory,
        &options.filter,
        Some(cancel),
        &mut discovered,
        &mut discovery_error,
    )?;

    if cancel.load(Ordering::Relaxed) {
        let _ = sender.send(ScanMessage::Completed {
            videos: Vec::new(),
            warnings,
            cancelled: true,
            from_cache: 0,
            already_converted: Vec::new(),
        });
        return Ok(());
    }
    probe_and_send(
        &candidates,
        directory,
        true,
        options,
        cancel,
        warnings,
        sender,
        ctx,
    )
}

/// Probe the videos of an imported list instead of walking a folder. Paths
/// the filter leaves out are skipped; files that are gone show up as errors.
pub fn spawn_import(
    paths: Vec<PathBuf>,
    options: ScanOptions,
    cancel: Arc<AtomicBool>,
    ctx: egui::Context,
) -> Receiver<ScanMessage> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let candidates: Vec<PathBuf> = paths
            .into_iter()
            .filter(|path| options.filter.accepts(path))
            .collect();
        let root = common_folder(&candidates);
        let result = probe_and_send(
            &candidates,
            &root,
            false,
            &options,
            &cancel,
            Vec::new(),
            &sender,
            &ctx,
        );
        if let Err(message) = result {
            let _ = sender.send(ScanMessage::Failed(message));
        }
        ctx.request_repaint();
    });
    receiver
}

/// Probe `candidates` and send the result. `complete_folder` is true for a
/// scan of the whole `root`, the only case where the cache may forget files
/// it did not see.
#[allow(clippy::too_many_arguments)]
fn probe_and_send(
    candidates: &[PathBuf],
    directory: &std::path::Path,
    complete_folder: bool,
    options: &ScanOptions,
    cancel: &Arc<AtomicBool>,
    warnings: Vec<DiscoveryWarning>,
    sender: &Sender<ScanMessage>,
    ctx: &egui::Context,
) -> Result<(), String> {
    let ffprobe = ffprobe_path()?;
    let mut progressed = |processed: usize, total: usize, current: &str, _info: &VideoInfo| {
        let _ = sender.send(ScanMessage::Progress {
            processed,
            total: Some(total),
            current: current.to_string(),
        });
        ctx.request_repaint();
    };
    let cache = options.cache_file.as_deref().map(ScanCache::load);
    let outcome = probe_videos_cached(
        candidates,
        directory,
        &ffprobe,
        Some(cancel),
        cache.as_ref(),
        &mut progressed,
    );
    if let (Some(cache), Some(file)) = (&cache, &options.cache_file) {
        cache.finish(
            directory,
            complete_folder && !outcome.cancelled && warnings.is_empty(),
        );
        // A cache that cannot be written only costs speed next time.
        let _ = cache.save(file);
    }
    let already_converted = earlier_results(
        outcome
            .videos
            .iter()
            .filter(|video| video.category == fotogramma_core::scanner::Category::Convert)
            .map(|video| video.path.as_path()),
        std::path::Path::new(&options.output_dir),
    );

    let _ = sender.send(ScanMessage::Completed {
        videos: outcome.videos,
        warnings,
        cancelled: outcome.cancelled,
        from_cache: outcome.from_cache,
        already_converted,
    });
    Ok(())
}

/// What a conversion run is asked to do beyond the encoder settings.
#[derive(Clone, Debug, Default)]
pub struct ConversionOptions {
    /// Keep the original, and drop the result, when the new file saves less
    /// than this percentage. 0 keeps every result.
    pub min_saving_percent: u8,
    /// Stop a file that is clearly heading for a result too big.
    pub stop_if_larger: bool,
    /// Keep the computer awake while the queue runs.
    pub prevent_sleep: bool,
    /// Where to keep the queue while it runs, so it can be resumed.
    pub queue_file: Option<PathBuf>,
    /// While set, no new file starts (the one in progress finishes).
    pub pause: Arc<AtomicBool>,
    /// What the originals to replace held when they were put in the queue.
    pub originals: Originals,
}

#[derive(Clone, Debug)]
pub struct ConversionResult {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub success: bool,
    pub message: String,
    pub cancelled: bool,
    pub verified: bool,
    pub replaced: bool,
    /// Size of the original before the conversion, and of the result after it.
    pub original_size: Option<u64>,
    pub new_size: Option<u64>,
    /// The result saved too little: it was dropped and the original kept.
    pub skipped: bool,
}

/// Seconds left for `remaining_media` seconds of video, from how fast the
/// current file has been going. `None` until there is something to go on.
fn estimate_seconds_left(done_media: f64, wall_seconds: f64, remaining_media: f64) -> Option<u64> {
    if done_media <= 0.0 || wall_seconds < 2.0 {
        return None;
    }
    let speed = done_media / wall_seconds;
    Some((remaining_media / speed).round() as u64)
}

fn file_size(path: &std::path::Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|metadata| metadata.len())
}

impl ConversionResult {
    fn failure(source: &std::path::Path, destination: &std::path::Path, message: String) -> Self {
        Self {
            source: source.to_path_buf(),
            destination: destination.to_path_buf(),
            success: false,
            message,
            cancelled: false,
            verified: false,
            replaced: false,
            original_size: None,
            new_size: None,
            skipped: false,
        }
    }
}

#[derive(Clone, Debug)]
pub enum ConversionMessage {
    FileStarted {
        index: usize,
        total: usize,
        source: PathBuf,
        destination: PathBuf,
    },
    Progress {
        index: usize,
        total: usize,
        percent: u8,
        current_file: PathBuf,
        /// Rough seconds left for the whole queue, once the speed is known.
        eta: Option<u64>,
    },
    VerificationStarted {
        index: usize,
        current_file: PathBuf,
    },
    /// The full decode before replacement, with the seconds left for it.
    VerificationProgress {
        index: usize,
        percent: u8,
        current_file: PathBuf,
        eta: Option<u64>,
    },
    FileCompleted(Box<ConversionResult>),
    Completed(Vec<ConversionResult>),
    Failed(String),
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_conversion(
    videos: Vec<VideoInfo>,
    profile: ConversionProfile,
    destination_dir: PathBuf,
    container: String,
    replace_original: bool,
    options: ConversionOptions,
    cancel: Arc<AtomicBool>,
    ctx: egui::Context,
) -> Receiver<ConversionMessage> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        if let Err(message) = run_conversion(
            videos,
            profile,
            destination_dir,
            container,
            replace_original,
            options,
            cancel,
            &sender,
            &ctx,
        ) {
            let _ = sender.send(ConversionMessage::Failed(message));
        }
        ctx.request_repaint();
    });
    receiver
}

#[allow(clippy::too_many_arguments)]
fn run_conversion(
    videos: Vec<VideoInfo>,
    profile: ConversionProfile,
    destination_dir: PathBuf,
    container: String,
    replace_original: bool,
    options: ConversionOptions,
    cancel: Arc<AtomicBool>,
    sender: &Sender<ConversionMessage>,
    ctx: &egui::Context,
) -> Result<(), String> {
    let ffmpeg = ffmpeg_path()?;
    let ffprobe = ffprobe_path()?;
    // Held until the queue ends, on this thread (Windows ties it to the thread).
    let _awake = crate::platform::SleepGuard::acquire(options.prevent_sleep);
    // Size and date do not tell every file from another one put in its place
    // while the queue goes on. A copy leaves the original alone: no need.
    let originals = &options.originals;
    if replace_original {
        originals.read_ahead(videos.iter().map(|video| video.path.clone()).collect());
    }
    let queue_file = options.queue_file.clone();
    let save_queue = |remaining: &[VideoInfo]| {
        if let Some(file) = &queue_file {
            if remaining.is_empty() {
                PendingQueue::remove(file);
            } else {
                let queue = PendingQueue::new(
                    remaining.to_vec(),
                    profile.clone(),
                    destination_dir.clone(),
                    container.clone(),
                    replace_original,
                    options.min_saving_percent,
                    options.stop_if_larger,
                )
                .with_fingerprints(&originals.known());
                let _ = queue.save(file);
            }
        }
    };
    // The first files go on while the others are read: once they all are, the
    // saved queue gets them, or it could not be resumed whole.
    let complete = Cell::new(!replace_original);
    let complete_queue = |from: usize| {
        if !complete.get() && originals.all_read() {
            complete.set(true);
            save_queue(&videos[from..]);
        }
    };
    if !replace_original && !destination_dir.as_os_str().is_empty() {
        // One folder for everything: without it nothing can be converted.
        std::fs::create_dir_all(&destination_dir).map_err(|error| error.to_string())?;
    }
    save_queue(&videos);
    let mut results = Vec::new();
    let total = videos.len();

    for (index, video) in videos.iter().enumerate() {
        // Paused: the file in progress was allowed to finish, the next waits.
        while options.pause.load(Ordering::Relaxed) && !cancel.load(Ordering::Relaxed) {
            complete_queue(index);
            thread::sleep(Duration::from_millis(200));
        }
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        // What the scan said may be old by now, above all in a resumed queue.
        let before = FileStamp::of(&video.path);
        let content = replace_original
            .then(|| originals.of(&video.path))
            .flatten();
        let folder = video.path.parent().unwrap_or(&video.path);
        let now = probe_video(&video.path, folder, &ffprobe, Some(&cancel)).ok();
        let video = &match &now {
            Some(now) => VideoInfo {
                // More bits never do harm.
                hdr: video.hdr || now.hdr,
                duration: now.duration,
                error: now.error.clone(),
                ..video.clone()
            },
            None => video.clone(),
        };
        let job = Job {
            ffmpeg: &ffmpeg,
            ffprobe: &ffprobe,
            video,
            before,
            content: content.as_ref(),
            meanwhile: &|| complete_queue(index),
            profile: profile_for_video(&profile, video.hdr),
            destination_dir: &destination_dir,
            container: &container,
            replace_original,
            index: index + 1,
            total,
            remaining_seconds: videos[index + 1..]
                .iter()
                .map(|later| later.duration.unwrap_or(0.0))
                .sum(),
            options: &options,
            cancel: &cancel,
            sender,
            ctx,
        };
        // Every file has a result, also the one that could not start.
        let mut result = job.run().unwrap_or_else(|stop| stop.result(&job));
        if video.hdr && result.success && job.profile.pixel_format != profile.pixel_format {
            let note = tr_str("HDR: elaborato a 10 bit", "HDR: processed in 10 bit");
            result.message = join_notes([note.to_string(), result.message]);
        }
        let _ = sender.send(ConversionMessage::FileCompleted(Box::new(result.clone())));
        ctx.request_repaint();
        results.push(result);
        save_queue(&videos[index + 1..]);
    }
    originals.stop();
    // Finished or stopped on purpose: there is nothing to resume.
    save_queue(&[]);

    let _ = sender.send(ConversionMessage::Completed(results));
    ctx.request_repaint();
    Ok(())
}

fn join_notes(notes: impl IntoIterator<Item = String>) -> String {
    notes
        .into_iter()
        .filter(|note| !note.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// An output still being written. It is deleted when it goes out of scope:
/// a conversion that fails, whatever the reason, leaves nothing behind.
struct PartialOutput(PathBuf);

impl PartialOutput {
    /// It could not take its place. When it cannot be told where the files
    /// are, this one stays as well.
    fn failed(&mut self, error: MoveError) -> Stop {
        if matches!(error, MoveError::Unclear(_)) {
            self.0 = PathBuf::new();
        }
        Stop::Failed(error.to_string())
    }
}

impl Drop for PartialOutput {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Why a file has no result.
enum Stop {
    Cancelled,
    Failed(String),
    /// Too little saved: the sizes before and, when known, after.
    Skipped {
        message: String,
        before: Option<u64>,
        after: Option<u64>,
    },
}

impl From<String> for Stop {
    fn from(message: String) -> Self {
        Stop::Failed(message)
    }
}

impl Stop {
    fn result(self, job: &Job) -> ConversionResult {
        let source = &job.video.path;
        let mut result = ConversionResult::failure(source, source, String::new());
        match self {
            Stop::Failed(message) => result.message = message,
            // Whatever was running failed because it was stopped.
            Stop::Cancelled => {
                result.message = tr_str("Conversione interrotta", "Conversion stopped").to_string();
                result.cancelled = true;
            }
            Stop::Skipped {
                message,
                before,
                after,
            } => {
                result.message = message;
                result.original_size = before;
                result.new_size = after;
                result.skipped = true;
            }
        }
        result
    }
}

/// What the encoder left behind.
struct Encoded {
    frames: Option<u64>,
    dropped: u64,
    /// What FFmpeg said about the original while reading it.
    log: Log,
}

/// One file of the queue.
struct Job<'a> {
    ffmpeg: &'a std::path::Path,
    ffprobe: &'a std::path::Path,
    video: &'a VideoInfo,
    /// The original before anything read it.
    before: Option<FileStamp>,
    /// What it held when the queue started; only for a replacement.
    content: Option<&'a Fingerprint>,
    /// Called now and then during the encoding and the verification.
    meanwhile: &'a dyn Fn(),
    profile: ConversionProfile,
    /// Empty: a folder next to each original.
    destination_dir: &'a std::path::Path,
    container: &'a str,
    replace_original: bool,
    index: usize,
    total: usize,
    /// Seconds of video in the files after this one.
    remaining_seconds: f64,
    options: &'a ConversionOptions,
    cancel: &'a AtomicBool,
    sender: &'a Sender<ConversionMessage>,
    ctx: &'a egui::Context,
}

impl Job<'_> {
    fn send(&self, message: ConversionMessage) {
        let _ = self.sender.send(message);
        self.ctx.request_repaint();
    }

    fn check_cancelled(&self) -> Result<(), Stop> {
        if self.cancel.load(Ordering::Relaxed) {
            Err(Stop::Cancelled)
        } else {
            Ok(())
        }
    }

    fn run(&self) -> Result<ConversionResult, Stop> {
        let source = self.video.path.as_path();
        // Taken before the first read: it has to be the same file at the end.
        let before = self.before;
        self.check_cancelled()?;
        if let Some(error) = &self.video.error {
            return Err(Stop::Failed(error.clone()));
        }
        // Queued hours ago, or before the application was closed: it has to be
        // the file the user chose. A queue of an older version has no date.
        let known = self.video.size.is_some() && self.video.modified.is_some();
        let same = before.is_some_and(|now| {
            self.video.size.is_none_or(|size| size == now.size)
                && (self.video.modified.is_none() || self.video.modified == now.modified)
        });
        let recognised = known && self.content.is_some_and(|content| content.is_at(source));
        if !same || (self.replace_original && !recognised) {
            return Err(Stop::Failed(
                tr_str(
                    "Il file è cambiato dopo l’analisi, o non si può dire: analizza di nuovo la libreria",
                    "The file changed after the scan, or it cannot be told: scan the library again",
                )
                .to_string(),
            ));
        }
        let original_size = before.map(|stamp| stamp.size);
        if self.replace_original {
            check_replaceable(source)?;
        }
        let streams = read_streams(source, self.ffprobe, Some(self.cancel));
        self.check_cancelled()?;
        let streams = streams?;
        let (container, fallback) = if self.replace_original {
            (self.video.extension.as_str(), None)
        } else {
            container_for(self.container, &streams, self.profile.audio_mode)
        };
        let plan = StreamPlan::new(&streams, container, &self.profile.pixel_format);
        if self.replace_original && !plan.lost.is_empty() {
            let lost = plan.lost.join(", ");
            return Err(Stop::Failed(fotogramma_core::tr!(
                "Originale non modificato: il nuovo file perderebbe {lost}",
                "Original left unchanged: the new file would lose {lost}"
            )));
        }
        let folder = if self.replace_original {
            source.parent().unwrap_or(source).to_path_buf()
        } else {
            let folder = output_dir_for(source, self.destination_dir);
            std::fs::create_dir_all(&folder).map_err(|error| error.to_string())?;
            folder
        };
        // The name it will have, for the messages; the file is written under
        // a temporary one.
        let announced = if self.replace_original {
            source.to_path_buf()
        } else {
            allocate_output_path(source, &folder, container)?
        };
        self.send(ConversionMessage::FileStarted {
            index: self.index,
            total: self.total,
            source: source.to_path_buf(),
            destination: announced,
        });

        let mut partial = PartialOutput(allocate_partial_path(source, &folder, container));
        let encoded = self.encode(&plan, &partial.0, original_size)?;
        let new_size = file_size(&partial.0);
        self.check_saving(original_size, new_size)?;

        let mut notes = Vec::new();
        notes.extend(fallback.map(str::to_string));
        notes.extend(plan.summary());
        let mut result = ConversionResult {
            source: source.to_path_buf(),
            destination: source.to_path_buf(),
            success: true,
            message: String::new(),
            cancelled: false,
            verified: false,
            replaced: false,
            original_size,
            new_size,
            skipped: false,
        };

        if let Some(first) = &encoded.log.first_error {
            // The part that could not be read is missing from the new file
            // too. It is for the user to judge, with both files at hand.
            let count = encoded.log.errors;
            notes.push(if self.replace_original {
                fotogramma_core::tr!(
                    "l’originale ha errori di lettura ({count}): non sostituito, il nuovo file è accanto. {first}",
                    "the original has read errors ({count}): not replaced, the new file is next to it. {first}"
                )
            } else {
                fotogramma_core::tr!(
                    "l’originale ha errori di lettura ({count}): controlla il risultato. {first}",
                    "the original has read errors ({count}): check the result. {first}"
                )
            });
        } else if self.replace_original {
            self.verify(&streams, &plan, &encoded, &partial.0)?;
            let replaced =
                replace_verified_output(source, &partial.0, before, self.content, self.ffprobe);
            let message = replaced.map_err(|error| partial.failed(error))?;
            result.verified = true;
            result.replaced = true;
            result.message = join_notes(std::iter::once(message).chain(notes));
            return Ok(result);
        }

        copy_date(source, &partial.0);
        let finished = finish_output(&partial.0, source, &folder, container);
        result.destination = finished.map_err(|error| partial.failed(error))?;
        result.message = join_notes(notes);
        Ok(result)
    }

    /// Run FFmpeg on the file, reporting progress.
    fn encode(
        &self,
        plan: &StreamPlan,
        output: &std::path::Path,
        original_size: Option<u64>,
    ) -> Result<Encoded, Stop> {
        let source = self.video.path.as_path();
        // Matroska wants its covers as files: take them out first.
        let mut covers = Vec::new();
        let mut cover_dir = None;
        if plan.covers_as_files && !plan.covers.is_empty() {
            let directory =
                fotogramma_core::paths::PrivateDir::new("covers").map_err(|e| e.to_string())?;
            covers = (0..plan.covers.len())
                .map(|position| directory.path().join(format!("cover-{position}")))
                .collect();
            let mut command = prepare_command(self.ffmpeg);
            command.args(cover_args(source, plan, &covers));
            let done = run_captured(command, None, Some(self.cancel));
            self.check_cancelled()?;
            if !done.is_ok_and(|output| output.success) {
                return Err(Stop::Failed(
                    tr_str(
                        "Impossibile leggere le copertine",
                        "Cannot read the cover pictures",
                    )
                    .to_string(),
                ));
            }
            cover_dir = Some(directory);
        }

        let started = std::time::Instant::now();
        let mut command = prepare_command(self.ffmpeg);
        command
            .args(build_ffmpeg_args(
                &self.profile,
                source,
                output,
                plan,
                &covers,
            ))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = command.spawn().map_err(|error| {
            fotogramma_core::tr!(
                "Impossibile avviare ffmpeg: {error}",
                "Cannot start ffmpeg: {error}"
            )
        })?;
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let (line_sender, line_receiver) = mpsc::channel::<String>();
        let reader = thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if line_sender.send(line).is_err() {
                    break;
                }
            }
        });
        let error_reader = thread::spawn(move || read_log(stderr, is_source_error));

        let mut frames = None;
        let mut dropped = 0;
        // (percent, projected bytes) when the file is stopped for being too big.
        let mut too_big: Option<(u8, u64)> = None;
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                break;
            }
            (self.meanwhile)();
            match line_receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(line) => {
                    let line = line.trim();
                    if let Some(value) = line.strip_prefix("frame=") {
                        frames = value.trim().parse().ok().or(frames);
                    } else if let Some(value) = line.strip_prefix("drop_frames=") {
                        dropped = value.trim().parse().unwrap_or(dropped);
                    } else if let Some(value) = line.strip_prefix("out_time_ms=") {
                        let seconds = value.parse::<f64>().unwrap_or(0.0) / 1_000_000.0;
                        too_big = self.report(seconds, started, output, original_size);
                        if too_big.is_some() {
                            let _ = child.kill();
                            break;
                        }
                    } else if line == "progress=end" {
                        self.send(ConversionMessage::Progress {
                            index: self.index,
                            total: self.total,
                            percent: 100,
                            current_file: source.to_path_buf(),
                            eta: None,
                        });
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let status = child.wait();
        let _ = reader.join();
        let log = error_reader.join().unwrap_or_default();
        drop(cover_dir);

        self.check_cancelled()?;
        if let Some((percent, projected)) = too_big {
            return Err(Stop::Skipped {
                message: fotogramma_core::tr!(
                    "fermato al {}%: il file finirebbe intorno a {} contro {} dell'originale. Originale tenuto. Prova un CRF più alto.",
                    "stopped at {}%: the file would end around {} against {} for the original. Original kept. Try a higher CRF.",
                    percent,
                    fotogramma_core::formatting::format_bytes(Some(projected)),
                    fotogramma_core::formatting::format_bytes(original_size)
                ),
                before: original_size,
                after: None,
            });
        }
        let status = status.map_err(|error| error.to_string())?;
        if !status.success() {
            return Err(Stop::Failed(if log.tail.is_empty() {
                fotogramma_core::tr!(
                    "ffmpeg è terminato con codice {}",
                    "ffmpeg exited with code {}",
                    status.code().unwrap_or(-1)
                )
            } else {
                log.tail.join("\n")
            }));
        }
        if file_size(output).unwrap_or(0) == 0 {
            return Err(Stop::Failed(
                tr_str("File di output non creato", "Output file not created").to_string(),
            ));
        }
        Ok(Encoded {
            frames,
            dropped,
            log,
        })
    }

    /// Report how far the encoder is. Returns the percentage and the size it
    /// is heading for when that is too big to go on.
    fn report(
        &self,
        seconds: f64,
        started: std::time::Instant,
        output: &std::path::Path,
        original_size: Option<u64>,
    ) -> Option<(u8, u64)> {
        let duration = self.video.duration.filter(|value| *value > 0.0)?;
        let percent = ((seconds / duration) * 100.0).round().clamp(0.0, 99.0) as u8;
        self.send(ConversionMessage::Progress {
            index: self.index,
            total: self.total,
            percent,
            current_file: self.video.path.clone(),
            eta: estimate_seconds_left(
                seconds,
                started.elapsed().as_secs_f64(),
                (duration - seconds).max(0.0) + self.remaining_seconds,
            ),
        });
        if !self.options.stop_if_larger {
            return None;
        }
        let projected = fotogramma_core::conversion::heading_for_too_big(
            original_size?,
            file_size(output)?,
            seconds / duration,
            self.options.min_saving_percent,
        )?;
        Some((percent, projected))
    }

    /// Not worth it: keep the original and drop the result.
    fn check_saving(&self, before: Option<u64>, after: Option<u64>) -> Result<(), Stop> {
        let minimum = self.options.min_saving_percent;
        let (true, Some(original), Some(new)) = (minimum > 0, before, after) else {
            return Ok(());
        };
        let limit = original as f64 * (100.0 - f64::from(minimum)) / 100.0;
        if new as f64 <= limit {
            return Ok(());
        }
        let saved = SpaceChange {
            before: original,
            after: new,
        };
        Err(Stop::Skipped {
            message: fotogramma_core::tr!(
                "risparmio {} sotto la soglia del {}%: originale tenuto, risultato scartato",
                "saving of {} is under the {}% threshold: original kept, result dropped",
                saved.signed_percent(),
                minimum
            ),
            before,
            after,
        })
    }

    fn verify(
        &self,
        streams: &[StreamInfo],
        plan: &StreamPlan,
        encoded: &Encoded,
        output: &std::path::Path,
    ) -> Result<(), Stop> {
        self.send(ConversionMessage::VerificationStarted {
            index: self.index,
            current_file: self.video.path.clone(),
        });
        let started = std::time::Instant::now();
        let mut last_sent: Option<std::time::Instant> = None;
        let valid = validate_conversion_output(
            self.video,
            output,
            &Expected {
                source_streams: streams,
                plan,
                audio: self.profile.audio_mode,
                frames: encoded.frames,
                dropped: encoded.dropped,
            },
            self.ffprobe,
            self.ffmpeg,
            Some(self.cancel),
            &mut |decoded| {
                (self.meanwhile)();
                let Some(duration) = self.video.duration.filter(|value| *value > 0.0) else {
                    return;
                };
                // Decoding is fast: a few updates a second are enough.
                if last_sent.is_some_and(|time| time.elapsed() < Duration::from_millis(250)) {
                    return;
                }
                last_sent = Some(std::time::Instant::now());
                self.send(ConversionMessage::VerificationProgress {
                    index: self.index,
                    percent: ((decoded / duration) * 100.0).round().clamp(0.0, 99.0) as u8,
                    current_file: self.video.path.clone(),
                    eta: estimate_seconds_left(
                        decoded,
                        started.elapsed().as_secs_f64(),
                        (duration - decoded).max(0.0),
                    ),
                });
            },
        );
        self.check_cancelled()?;
        valid.map_err(|message| {
            Stop::Failed(fotogramma_core::tr!(
                "Originale non modificato: {message}",
                "Original left unchanged: {message}"
            ))
        })
    }
}

/// What the top bar says about the bundled ffprobe.
#[derive(Clone, Debug, PartialEq)]
pub enum EngineStatus {
    Checking,
    Ready(String),
    Unavailable,
    Missing,
}

impl EngineStatus {
    fn read(ffprobe: Result<PathBuf, String>, cancel: &AtomicBool) -> Self {
        let Ok(path) = ffprobe else {
            return Self::Missing;
        };
        // "ffprobe version 8.0 Copyright ..."
        ffprobe_version(&path, Some(cancel))
            .and_then(|line| line.split_whitespace().nth(2).map(str::to_string))
            .map_or(Self::Unavailable, Self::Ready)
    }

    /// Built at every frame, so it follows a change of language.
    pub fn label(&self) -> String {
        match self {
            Self::Checking => "ffprobe …".to_string(),
            Self::Ready(version) => format!("ffprobe {version}"),
            Self::Unavailable => {
                tr_str("ffprobe non disponibile", "ffprobe unavailable").to_string()
            }
            Self::Missing => tr_str("ffprobe mancante", "ffprobe missing").to_string(),
        }
    }
}

/// The question to ffprobe while its answer is awaited.
pub struct EngineCheck {
    pub receiver: Receiver<EngineStatus>,
    cancel: Arc<AtomicBool>,
}

impl EngineCheck {
    #[cfg(test)]
    pub fn fake(receiver: Receiver<EngineStatus>) -> Self {
        let cancel = Arc::default();
        Self { receiver, cancel }
    }

    /// Kill ffprobe: the application is closing. The thread needs a moment to
    /// do it, and the process must not end before; a stuck one is not waited
    /// for longer than anyone would notice.
    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        let _ = self.receiver.recv_timeout(Duration::from_millis(300));
    }
}

/// Ask ffprobe its version, off the GUI thread: a stuck disk must not hold
/// the window while it opens.
pub fn spawn_engine_check(ctx: egui::Context) -> EngineCheck {
    engine_check(ffprobe_path, ctx)
}

fn engine_check(
    ffprobe: impl FnOnce() -> Result<PathBuf, String> + Send + 'static,
    ctx: egui::Context,
) -> EngineCheck {
    let (sender, receiver) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let stopped = cancel.clone();
    thread::spawn(move || {
        let _ = sender.send(EngineStatus::read(ffprobe(), &stopped));
        ctx.request_repaint();
    });
    EngineCheck { receiver, cancel }
}

pub enum CheckMessage {
    Available(Box<Release>),
    UpToDate,
    Failed(String),
}

/// Ask GitHub whether a newer release exists. Runs once, off the GUI thread.
pub fn spawn_update_check(current: &'static str, ctx: egui::Context) -> Receiver<CheckMessage> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let message = match update::check(current) {
            Ok(Some(release)) => CheckMessage::Available(Box::new(release)),
            Ok(None) => CheckMessage::UpToDate,
            Err(error) => CheckMessage::Failed(error),
        };
        let _ = sender.send(message);
        ctx.request_repaint();
    });
    receiver
}

pub enum InstallMessage {
    Progress {
        done: u64,
        total: u64,
    },
    /// The new copy is unpacked and verified, waiting for the restart.
    Staged(std::path::PathBuf),
    Failed(String),
}

/// Download, verify and unpack a release next to the installed copy.
pub fn spawn_update_install(
    release: Release,
    target: InstallTarget,
    cancel: Arc<AtomicBool>,
    ctx: egui::Context,
) -> Receiver<InstallMessage> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut last_percent = u64::MAX;
        let mut report = |done: u64, total: u64| {
            let percent = (done * 100).checked_div(total).unwrap_or(0);
            if percent != last_percent {
                last_percent = percent;
                let _ = sender.send(InstallMessage::Progress { done, total });
                ctx.request_repaint();
            }
        };
        // A folder of its own for every attempt, removed at the end: one that
        // was cancelled cannot touch the files of the next.
        let result = fotogramma_core::paths::PrivateDir::new("update")
            .map_err(|error| error.to_string())
            .and_then(|directory| {
                let archive = update::download(&release, directory.path(), &cancel, &mut report)?;
                update::stage(&archive, &target)
            });
        let _ = sender.send(match result {
            Ok(staged) => InstallMessage::Staged(staged),
            Err(error) => InstallMessage::Failed(error),
        });
        ctx.request_repaint();
    });
    receiver
}

#[cfg(test)]
mod tests {
    use super::*;
    use fotogramma_core::conversion::builtin_profiles;
    use fotogramma_core::scanner::{probe_video, Category};
    use std::process::Stdio;
    use std::time::Duration;

    /// Converts a real clip and checks that both sizes reach the result.
    /// Skipped when FFmpeg is not installed.
    #[test]
    fn a_real_conversion_reports_both_sizes() {
        let (Ok(ffmpeg), Ok(ffprobe)) = (ffmpeg_path(), ffprobe_path()) else {
            eprintln!("skipped: ffmpeg and ffprobe are not available");
            return;
        };
        let directory = std::env::temp_dir().join(format!("foto-size-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let raw = directory.join("source.yuv");
        std::fs::write(&raw, vec![0u8; 64 * 64 * 3 / 2 * 10]).unwrap();
        let source = directory.join("clip.mp4");
        let made = prepare_command(&ffmpeg)
            .args(["-y", "-hide_banner", "-loglevel", "error"])
            .args(["-f", "rawvideo", "-pixel_format", "yuv420p"])
            .args(["-video_size", "64x64", "-framerate", "5", "-i"])
            .arg(&raw)
            .args(["-c:v", "mpeg4"])
            .arg(&source)
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(made.success());

        let video = probe_video(&source, &directory, &ffprobe, None).unwrap();
        assert_eq!(video.category, Category::Convert);
        let profile = builtin_profiles()
            .into_iter()
            .find(|p| p.key == "fast")
            .unwrap();
        let receiver = spawn_conversion(
            vec![video],
            profile,
            directory.join("out"),
            "mkv".to_string(),
            false,
            ConversionOptions::default(),
            Arc::new(AtomicBool::new(false)),
            egui::Context::default(),
        );
        let mut results = None;
        while let Ok(message) = receiver.recv_timeout(Duration::from_secs(120)) {
            if let ConversionMessage::Completed(done) = message {
                results = Some(done);
                break;
            }
        }
        let results = results.expect("the conversion finishes");
        let result = &results[0];
        assert!(result.success, "{}", result.message);
        let before = std::fs::metadata(&source).unwrap().len();
        let after = std::fs::metadata(&result.destination).unwrap().len();
        assert_eq!(result.original_size, Some(before));
        assert_eq!(result.new_size, Some(after));

        // Replacing the original: the size before is read before the swap.
        let second = directory.join("second.mp4");
        let made = prepare_command(&ffmpeg)
            .args(["-y", "-hide_banner", "-loglevel", "error"])
            .args(["-f", "rawvideo", "-pixel_format", "yuv420p"])
            .args(["-video_size", "64x64", "-framerate", "5", "-i"])
            .arg(&raw)
            .args(["-c:v", "mpeg4"])
            .arg(&second)
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(made.success());
        let before = std::fs::metadata(&second).unwrap().len();
        let video = probe_video(&second, &directory, &ffprobe, None).unwrap();
        let profile = builtin_profiles()
            .into_iter()
            .find(|p| p.key == "fast")
            .unwrap();
        let receiver = spawn_conversion(
            vec![video],
            profile,
            directory.clone(),
            "mp4".to_string(),
            true,
            ConversionOptions::default(),
            Arc::new(AtomicBool::new(false)),
            egui::Context::default(),
        );
        let mut results = None;
        while let Ok(message) = receiver.recv_timeout(Duration::from_secs(120)) {
            if let ConversionMessage::Completed(done) = message {
                results = Some(done);
                break;
            }
        }
        let results = results.expect("the replacement finishes");
        let result = &results[0];
        assert!(result.replaced, "{}", result.message);
        assert_eq!(result.original_size, Some(before));
        assert_eq!(
            result.new_size,
            std::fs::metadata(&second).ok().map(|m| m.len())
        );
        assert_ne!(
            result.new_size,
            Some(before),
            "the file was really replaced"
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    // ---- real conversions with the new options (skipped without FFmpeg) ----

    fn tools() -> Option<(PathBuf, PathBuf)> {
        let found = ffmpeg_path().ok().zip(ffprobe_path().ok());
        assert!(
            found.is_some() || std::env::var_os("FOTOGRAMMA_REQUIRE_TOOLS").is_none(),
            "FFmpeg not found, but FOTOGRAMMA_REQUIRE_TOOLS is set"
        );
        found
    }

    /// Run a whole batch with the fast profile and return its results.
    fn batch(videos: Vec<VideoInfo>, replace: bool) -> Vec<ConversionResult> {
        let receiver = spawn_conversion(
            videos,
            fotogramma_core::conversion::profile("fast").unwrap(),
            PathBuf::new(),
            "mkv".to_string(),
            replace,
            ConversionOptions::default(),
            Arc::new(AtomicBool::new(false)),
            egui::Context::default(),
        );
        while let Ok(message) = receiver.recv_timeout(Duration::from_secs(120)) {
            if let ConversionMessage::Completed(done) = message {
                return done;
            }
        }
        panic!("the conversion did not finish");
    }

    fn names(directory: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn core_fixture(name: &str) -> PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures")
            .join(name)
    }

    #[test]
    fn the_engine_check_reads_the_version_of_ffprobe() {
        if tools().is_none() {
            return;
        }
        let status = spawn_engine_check(egui::Context::default())
            .receiver
            .recv_timeout(Duration::from_secs(30))
            .unwrap();
        let EngineStatus::Ready(version) = status else {
            panic!("{status:?}");
        };
        assert!(!version.is_empty());
    }

    /// A tool that answers nothing for half a minute, and its process number.
    #[cfg(unix)]
    fn stuck_tool(directory: &std::path::Path) -> (PathBuf, impl Fn() -> Option<u32>) {
        use std::os::unix::fs::PermissionsExt;
        let tool = directory.join("ffprobe");
        let script = "#!/bin/sh\necho $$ > \"${0%/*}/pid\"\nexec sleep 30\n";
        std::fs::write(&tool, script).unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let pid = directory.join("pid");
        (tool, move || {
            std::fs::read_to_string(&pid).ok()?.trim().parse().ok()
        })
    }

    /// Whether a process runs; one that was killed can wait to be collected.
    #[cfg(unix)]
    fn is_running(pid: u32) -> bool {
        let output = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&output.stdout).trim().to_string();
        !state.is_empty() && !state.starts_with('Z')
    }

    #[cfg(unix)]
    #[test]
    fn closing_kills_an_engine_check_that_has_no_answer_yet() {
        let directory = scratch("engine-stop");
        let (tool, pid) = stuck_tool(&directory);
        let check = engine_check(move || Ok(tool), egui::Context::default());
        let started = std::time::Instant::now();
        let pid = loop {
            if let Some(pid) = pid() {
                break pid;
            }
            assert!(started.elapsed() < Duration::from_secs(20));
            thread::sleep(Duration::from_millis(10));
        };
        assert!(is_running(pid));
        let closing = std::time::Instant::now();
        check.stop();
        assert!(closing.elapsed() < Duration::from_millis(400));
        assert!(!is_running(pid), "ffprobe outlives the application");
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// The queue waits, and another film with the same name, size and date
    /// takes the place of the original.
    fn swapped_while_waiting(replace: bool, is_resumed: bool) {
        let Some((ffmpeg, ffprobe)) = tools() else {
            return;
        };
        let directory = scratch(&format!("swapped-{replace}-{is_resumed}"));
        let source = clip(&ffmpeg, &directory, "a.mp4");
        // An MP4 can end with a part that nobody reads.
        let mut film = std::fs::read(&source).unwrap();
        film.extend(b"\x00\x00\x00\x0cfreeAAAA");
        std::fs::write(&source, &film).unwrap();
        let date = std::fs::metadata(&source).unwrap().modified().unwrap();
        let video = probe_video(&source, &directory, &ffprobe, None).unwrap();
        let queue_file = directory.join("queue.json");
        let pause = Arc::new(AtomicBool::new(true));
        // A queue of an older version has nothing about its originals.
        let originals = match is_resumed {
            true => Originals::resumed([&source], &Default::default()),
            false => Originals::default(),
        };
        let receiver = spawn_conversion(
            vec![video],
            fotogramma_core::conversion::profile("fast").unwrap(),
            directory.join("out"),
            "mkv".to_string(),
            replace,
            ConversionOptions {
                queue_file: Some(queue_file.clone()),
                pause: pause.clone(),
                originals,
                ..ConversionOptions::default()
            },
            Arc::new(AtomicBool::new(false)),
            egui::Context::default(),
        );
        let started = std::time::Instant::now();
        // The queue is saved again once the original has been read.
        while !PendingQueue::load(&queue_file)
            .is_some_and(|queue| is_resumed || queue.fingerprints.len() == usize::from(replace))
        {
            assert!(started.elapsed() < Duration::from_secs(20));
            thread::sleep(Duration::from_millis(10));
        }
        if !is_resumed {
            film.truncate(film.len() - 4);
            film.extend(b"BBBB");
            std::fs::write(&source, &film).unwrap();
            let file = std::fs::File::options().write(true).open(&source);
            file.unwrap().set_modified(date).unwrap();
        }
        pause.store(false, Ordering::Relaxed);
        let mut results = Vec::new();
        while let Ok(message) = receiver.recv_timeout(Duration::from_secs(60)) {
            if let ConversionMessage::Completed(done) = message {
                results = done;
                break;
            }
        }
        assert_eq!(results[0].success, !replace, "{}", results[0].message);
        assert_eq!(std::fs::read(&source).unwrap(), film, "it stays as it is");
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn another_film_with_the_same_size_and_date_is_not_replaced() {
        swapped_while_waiting(true, false);
    }

    /// A queue saved by an older version converts, but replaces nothing.
    #[test]
    fn a_resumed_queue_without_fingerprints_replaces_nothing() {
        swapped_while_waiting(true, true);
        swapped_while_waiting(false, true);
    }

    /// The case that lost subtitles for good: a track compressed by mkvmerge
    /// in an original that gets replaced.
    #[test]
    fn replacing_keeps_compressed_subtitles_fonts_and_covers() {
        let Some((_, ffprobe)) = tools() else {
            return;
        };
        let directory = scratch("replace-compressed");
        let source = directory.join("film.mkv");
        std::fs::copy(core_fixture("compressed-tracks.mkv"), &source).unwrap();
        let before = read_streams(&source, &ffprobe, None).unwrap();
        let video = probe_video(&source, &directory, &ffprobe, None).unwrap();
        let results = batch(vec![video], true);
        assert!(results[0].replaced, "{}", results[0].message);
        assert_eq!(names(&directory), ["film.mkv"]);
        let after = read_streams(&source, &ffprobe, None).unwrap();
        assert_eq!(after.len(), before.len());
        assert_eq!(after[0].codec, "hevc");
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// FFmpeg ends well also when it could not read a part of the original.
    #[test]
    fn a_damaged_original_is_never_replaced() {
        let Some((ffmpeg, ffprobe)) = tools() else {
            return;
        };
        let directory = scratch("replace-damaged");
        let source = directory.join("film.mp4");
        // Without its second timecode track, which stops a replacement before
        // anything is read.
        let made = prepare_command(&ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(core_fixture("mp4-extras.mp4"))
            .args(["-map", "0:v:0", "-map", "0:a", "-c", "copy"])
            .arg(&source)
            .status()
            .unwrap();
        assert!(made.success());
        let mut bytes = std::fs::read(&source).unwrap();
        let middle = bytes.len() / 2;
        for byte in &mut bytes[middle..middle + 2000] {
            *byte ^= 0x5a;
        }
        std::fs::write(&source, &bytes).unwrap();
        let video = probe_video(&source, &directory, &ffprobe, None).unwrap();
        let result = batch(vec![video], true).remove(0);
        assert!(result.success && !result.replaced, "{}", result.message);
        assert!(result.message.contains("errori"), "{}", result.message);
        assert_eq!(std::fs::read(&source).unwrap(), bytes);
        assert_eq!(names(&directory), ["film.h265.mp4", "film.mp4"]);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// A file that cannot be converted leaves nothing behind that a later
    /// scan could take for its result, and is in the results like the others.
    #[test]
    fn failures_leave_no_file_and_are_all_reported() {
        let Some((ffmpeg, ffprobe)) = tools() else {
            return;
        };
        let directory = scratch("failures");
        let good = probe_video(
            &clip(&ffmpeg, &directory, "good.mp4"),
            &directory,
            &ffprobe,
            None,
        )
        .unwrap();
        let mut webm = good.clone();
        webm.path = directory.join("other.webm");
        std::fs::copy(&good.path, &webm.path).unwrap();
        // Not every system keeps the date of a copy.
        webm.modified = std::fs::metadata(&webm.path).unwrap().modified().ok();
        let mut gone = good.clone();
        gone.path = directory.join("gone.mp4");
        // The header is there, the video is not.
        let mut empty = good.clone();
        empty.path = directory.join("empty.mp4");
        std::fs::write(&empty.path, b"nothing in here").unwrap();

        let results = batch(
            vec![webm.clone(), gone.clone(), empty.clone(), good.clone()],
            true,
        );
        let replaced: Vec<bool> = results.iter().map(|result| result.replaced).collect();
        assert_eq!(replaced, [false, false, false, true]);
        assert!(results
            .iter()
            .take(3)
            .all(|result| !result.message.is_empty()));
        std::fs::remove_file(directory.join("raw.yuv")).unwrap();
        assert_eq!(names(&directory), ["empty.mp4", "good.mp4", "other.webm"]);

        let results = batch(vec![gone, empty, webm], false);
        let success: Vec<bool> = results.iter().map(|result| result.success).collect();
        assert_eq!(success, [false, false, true]);
        assert_eq!(
            names(&directory.join("Fotogramma-H265")),
            ["other.h265.mkv"]
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_stopped_conversion_leaves_no_file() {
        let Some((ffmpeg, ffprobe)) = tools() else {
            return;
        };
        let directory = scratch("stopped");
        let source = clip(&ffmpeg, &directory, "a.mp4");
        let video = probe_video(&source, &directory, &ffprobe, None).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let receiver = spawn_conversion(
            vec![video],
            fotogramma_core::conversion::profile("max_quality").unwrap(),
            PathBuf::new(),
            "mkv".to_string(),
            false,
            ConversionOptions::default(),
            cancel.clone(),
            egui::Context::default(),
        );
        let mut results = Vec::new();
        while let Ok(message) = receiver.recv_timeout(Duration::from_secs(60)) {
            match message {
                ConversionMessage::FileStarted { .. } => cancel.store(true, Ordering::Relaxed),
                ConversionMessage::Completed(done) => {
                    results = done;
                    break;
                }
                _ => {}
            }
        }
        assert!(results[0].cancelled);
        assert!(names(&directory.join("Fotogramma-H265")).is_empty());
        let _ = std::fs::remove_dir_all(&directory);
    }

    fn scratch(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!("foto-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    /// A tiny mpeg4 clip made with the tools under test.
    fn clip(ffmpeg: &std::path::Path, directory: &std::path::Path, name: &str) -> PathBuf {
        let raw = directory.join("raw.yuv");
        std::fs::write(&raw, vec![0u8; 64 * 64 * 3 / 2 * 10]).unwrap();
        let path = directory.join(name);
        let made = prepare_command(ffmpeg)
            .args(["-y", "-hide_banner", "-loglevel", "error"])
            .args(["-f", "rawvideo", "-pixel_format", "yuv420p"])
            .args(["-video_size", "64x64", "-framerate", "5", "-i"])
            .arg(&raw)
            .args(["-c:v", "mpeg4"])
            .arg(&path)
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(made.success());
        path
    }

    fn convert(
        video: VideoInfo,
        profile_key: &str,
        container: &str,
        destination: PathBuf,
        replace: bool,
        options: ConversionOptions,
    ) -> ConversionResult {
        let profile = builtin_profiles()
            .into_iter()
            .find(|p| p.key == profile_key)
            .unwrap();
        let receiver = spawn_conversion(
            vec![video],
            profile,
            destination,
            container.to_string(),
            replace,
            options,
            Arc::new(AtomicBool::new(false)),
            egui::Context::default(),
        );
        while let Ok(message) = receiver.recv_timeout(Duration::from_secs(120)) {
            if let ConversionMessage::Completed(mut done) = message {
                return done.remove(0);
            }
        }
        panic!("the conversion did not finish");
    }

    #[test]
    fn a_file_with_subtitles_goes_into_mkv_when_mp4_was_asked_for() {
        let Some((_, ffprobe)) = tools() else {
            eprintln!("skipped: no ffmpeg");
            return;
        };
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/subtitles.mkv");
        let directory = scratch("subs");
        let source = directory.join("subtitles.mkv");
        std::fs::copy(&fixture, &source).unwrap();
        let video = probe_video(&source, &directory, &ffprobe, None).unwrap();
        let result = convert(
            video,
            "fast",
            "mp4",
            directory.join("out"),
            false,
            ConversionOptions::default(),
        );
        assert!(result.success, "{}", result.message);
        assert_eq!(result.destination.extension().unwrap(), "mkv");
        assert!(result.message.contains("MKV"), "{}", result.message);
        let streams = read_streams(&result.destination, &ffprobe, None).unwrap();
        assert!(
            streams.iter().any(|stream| stream.codec == "subrip"),
            "the subtitles are kept"
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_result_that_saves_too_little_is_dropped_and_the_original_kept() {
        let Some((ffmpeg, ffprobe)) = tools() else {
            eprintln!("skipped: no ffmpeg");
            return;
        };
        let directory = scratch("small");
        let source = clip(&ffmpeg, &directory, "a.mp4");
        let video = probe_video(&source, &directory, &ffprobe, None).unwrap();
        let out = directory.join("out");
        // 99% is a threshold no encode of a blank clip reaches.
        let result = convert(
            video,
            "fast",
            "mkv",
            out.clone(),
            false,
            ConversionOptions {
                min_saving_percent: 99,
                ..ConversionOptions::default()
            },
        );
        assert!(result.skipped && !result.success, "{}", result.message);
        assert!(source.exists(), "the original is untouched");
        assert!(
            std::fs::read_dir(&out)
                .map(|mut d| d.next().is_none())
                .unwrap_or(true),
            "the dropped result is deleted"
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_file_that_cannot_save_enough_is_dropped_with_the_early_stop_on() {
        let Some((ffmpeg, ffprobe)) = tools() else {
            eprintln!("skipped: no ffmpeg");
            return;
        };
        let directory = scratch("early");
        let source = clip(&ffmpeg, &directory, "a.mp4");
        let video = probe_video(&source, &directory, &ffprobe, None).unwrap();
        let out = directory.join("out");
        // Whether it is stopped on the way or judged at the end, the outcome is
        // the same: the original stays and nothing is left in the output folder.
        let result = convert(
            video,
            "fast",
            "mkv",
            out.clone(),
            false,
            ConversionOptions {
                min_saving_percent: 99,
                stop_if_larger: true,
                ..ConversionOptions::default()
            },
        );
        assert!(result.skipped && !result.success, "{}", result.message);
        assert!(source.exists());
        assert!(std::fs::read_dir(&out)
            .map(|mut d| d.next().is_none())
            .unwrap_or(true));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn the_converted_file_keeps_the_date_of_the_original() {
        let Some((ffmpeg, ffprobe)) = tools() else {
            eprintln!("skipped: no ffmpeg");
            return;
        };
        let directory = scratch("mtime");
        let source = clip(&ffmpeg, &directory, "a.mp4");
        let long_ago = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&source)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        let video = probe_video(&source, &directory, &ffprobe, None).unwrap();
        let result = convert(
            video.clone(),
            "fast",
            "mkv",
            directory.join("out"),
            false,
            ConversionOptions::default(),
        );
        assert!(result.success, "{}", result.message);
        let modified = std::fs::metadata(&result.destination)
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(modified, long_ago, "a new file");

        // And when the original is replaced.
        let replaced = convert(
            video,
            "fast",
            "mp4",
            directory.clone(),
            true,
            ConversionOptions::default(),
        );
        assert!(replaced.replaced, "{}", replaced.message);
        let modified = std::fs::metadata(&source).unwrap().modified().unwrap();
        assert_eq!(modified, long_ago, "the replaced original");
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn an_hdr_source_is_processed_in_ten_bits_even_with_the_8_bit_preset() {
        let Some((ffmpeg, ffprobe)) = tools() else {
            eprintln!("skipped: no ffmpeg");
            return;
        };
        let directory = scratch("hdr");
        let source = clip(&ffmpeg, &directory, "a.mp4");
        let mut video = probe_video(&source, &directory, &ffprobe, None).unwrap();
        video.hdr = true;
        let result = convert(
            video,
            "fast",
            "mkv",
            directory.join("out"),
            false,
            ConversionOptions::default(),
        );
        assert!(result.success, "{}", result.message);
        let output = std::process::Command::new(&ffprobe)
            .args(["-v", "error", "-select_streams", "v:0"])
            .args(["-show_entries", "stream=pix_fmt", "-of", "csv=p=0"])
            .arg(&result.destination)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "yuv420p10le"
        );
        assert!(result.message.contains("10"), "{}", result.message);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn the_time_left_follows_the_speed() {
        // 10 s of video in 5 s of work is 2x: 60 s of video left is 30 s.
        assert_eq!(estimate_seconds_left(10.0, 5.0, 60.0), Some(30));
        assert_eq!(estimate_seconds_left(0.0, 5.0, 60.0), None);
        assert_eq!(
            estimate_seconds_left(10.0, 1.0, 60.0),
            None,
            "too early to tell"
        );
    }

    #[test]
    fn a_scan_finds_earlier_conversions_and_reuses_its_cache() {
        let Some((ffmpeg, _)) = tools() else {
            eprintln!("skipped: no ffmpeg");
            return;
        };
        let directory = scratch("scan");
        let library = directory.join("library");
        std::fs::create_dir_all(library.join("Fotogramma-H265")).unwrap();
        clip(&ffmpeg, &library, "done.mp4");
        clip(&ffmpeg, &library, "todo.mp4");
        // `done.mp4` already has a result next to it.
        std::fs::write(
            library.join("Fotogramma-H265").join("done.h265.mkv"),
            b"converted",
        )
        .unwrap();

        let scan = |cache: &std::path::Path| {
            let receiver = spawn_scan(
                library.clone(),
                ScanOptions {
                    cache_file: Some(cache.to_path_buf()),
                    output_dir: String::new(),
                    filter: ScanFilter::default(),
                },
                Arc::new(AtomicBool::new(false)),
                egui::Context::default(),
            );
            while let Ok(message) = receiver.recv_timeout(Duration::from_secs(60)) {
                if let ScanMessage::Completed {
                    videos,
                    from_cache,
                    already_converted,
                    ..
                } = message
                {
                    return (videos, from_cache, already_converted);
                }
            }
            panic!("the scan did not finish");
        };
        let cache = directory.join("scan-cache.json");
        let (videos, from_cache, done) = scan(&cache);
        // The result in `Fotogramma-H265` is a video of the library too (here an
        // unreadable one, since it is not a real video).
        assert_eq!(videos.len(), 3);
        assert_eq!(from_cache, 0);
        assert_eq!(done.len(), 1);
        assert!(done[0].0.ends_with("done.mp4") && done[0].1.ends_with("done.h265.mkv"));
        assert!(cache.exists(), "the cache was written");

        let (_, from_cache, done) = scan(&cache);
        assert_eq!(
            from_cache, 2,
            "the two readable files come from the cache, the unreadable one is probed again"
        );
        assert_eq!(done.len(), 1, "the earlier conversion is still recognised");
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_running_queue_is_saved_and_removed_when_it_ends() {
        let Some((ffmpeg, ffprobe)) = tools() else {
            eprintln!("skipped: no ffmpeg");
            return;
        };
        let directory = scratch("queue");
        let first = probe_video(
            &clip(&ffmpeg, &directory, "a.mp4"),
            &directory,
            &ffprobe,
            None,
        )
        .unwrap();
        let second = probe_video(
            &clip(&ffmpeg, &directory, "b.mp4"),
            &directory,
            &ffprobe,
            None,
        )
        .unwrap();
        let queue_file = directory.join("queue.json");
        let profile = builtin_profiles()
            .into_iter()
            .find(|p| p.key == "fast")
            .unwrap();
        let receiver = spawn_conversion(
            vec![first, second],
            profile,
            directory.join("out"),
            "mkv".to_string(),
            false,
            ConversionOptions {
                queue_file: Some(queue_file.clone()),
                ..ConversionOptions::default()
            },
            Arc::new(AtomicBool::new(false)),
            egui::Context::default(),
        );
        let mut saw_the_queue = false;
        while let Ok(message) = receiver.recv_timeout(Duration::from_secs(120)) {
            match message {
                ConversionMessage::FileStarted { index: 1, .. } => {
                    let queue = PendingQueue::load(&queue_file).expect("saved when it starts");
                    assert_eq!(queue.videos.len(), 2);
                    saw_the_queue = true;
                }
                ConversionMessage::FileStarted { index: 2, .. } => {
                    let queue = PendingQueue::load(&queue_file).expect("still saved");
                    assert_eq!(
                        queue.videos.len(),
                        1,
                        "the finished file is gone from the queue"
                    );
                }
                ConversionMessage::Completed(_) => break,
                _ => {}
            }
        }
        assert!(saw_the_queue);
        assert!(!queue_file.exists(), "nothing to resume once it ended");
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_paused_queue_waits_and_then_goes_on() {
        let Some((ffmpeg, ffprobe)) = tools() else {
            eprintln!("skipped: no ffmpeg");
            return;
        };
        let directory = scratch("pause");
        let video = probe_video(
            &clip(&ffmpeg, &directory, "a.mp4"),
            &directory,
            &ffprobe,
            None,
        )
        .unwrap();
        let pause = Arc::new(AtomicBool::new(true));
        let profile = builtin_profiles()
            .into_iter()
            .find(|p| p.key == "fast")
            .unwrap();
        let receiver = spawn_conversion(
            vec![video],
            profile,
            directory.join("out"),
            "mkv".to_string(),
            false,
            ConversionOptions {
                pause: pause.clone(),
                ..ConversionOptions::default()
            },
            Arc::new(AtomicBool::new(false)),
            egui::Context::default(),
        );
        // Paused: nothing starts.
        assert!(receiver.recv_timeout(Duration::from_millis(800)).is_err());
        pause.store(false, Ordering::Relaxed);
        let mut finished = false;
        while let Ok(message) = receiver.recv_timeout(Duration::from_secs(120)) {
            if matches!(message, ConversionMessage::Completed(_)) {
                finished = true;
                break;
            }
        }
        assert!(finished, "it goes on once resumed");
        let _ = std::fs::remove_dir_all(&directory);
    }
}
