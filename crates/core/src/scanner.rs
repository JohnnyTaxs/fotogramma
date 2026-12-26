//! Discovery and metadata scanning, including ffprobe process control.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const VIDEO_EXTENSIONS: [&str; 3] = ["mp4", "mkv", "webm"];
pub const COMPATIBLE_CODECS: [&str; 2] = ["hevc", "av1"];
pub const PROBE_TIMEOUT_SECONDS: u64 = 45;

/// Classify a codec against the codecs the user accepts. The probe itself
/// always uses [`COMPATIBLE_CODECS`]; the application re-applies the user's
/// list afterwards so changing it never requires a new scan.
pub fn classify_codec(codec: &str, accepted: &[String]) -> Category {
    if accepted
        .iter()
        .any(|value| value.eq_ignore_ascii_case(codec))
    {
        Category::Compatible
    } else {
        Category::Convert
    }
}

/// Re-classify readable videos with the accepted codec list. Unreadable files
/// stay errors.
pub fn reclassify(videos: &mut [VideoInfo], accepted: &[String]) {
    for video in videos {
        if video.category == Category::Error {
            continue;
        }
        if let Some(codec) = &video.codec {
            video.category = classify_codec(codec, accepted);
        }
    }
}

/// Classification follows the original application: a readable video is
/// compatible only when its first stream is HEVC or AV1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    Convert,
    Compatible,
    Error,
}

impl Category {
    pub fn as_str(self) -> &'static str {
        match self {
            Category::Convert => "convert",
            Category::Compatible => "compatible",
            Category::Error => "error",
        }
    }

    pub fn order(self) -> u8 {
        match self {
            Category::Convert => 0,
            Category::Compatible => 1,
            Category::Error => 2,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VideoInfo {
    pub path: PathBuf,
    pub relative_path: String,
    pub name: String,
    pub folder: String,
    pub extension: String,
    pub category: Category,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// HDR10 or HLG: a 10-bit pipeline is needed to keep it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub hdr: bool,
    /// The date of the file when it was read: with the size, it tells later
    /// whether it is still the same one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<std::time::SystemTime>,
}

/// The date of a file, if it can be stored: not one before 1970.
fn modified_of(path: &Path) -> Option<std::time::SystemTime> {
    let time = fs::metadata(path).ok()?.modified().ok()?;
    (time >= std::time::UNIX_EPOCH).then_some(time)
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl VideoInfo {
    pub fn status_label(&self) -> &'static str {
        match self.category {
            Category::Convert => crate::i18n::tr_str("Converti in H.265", "Convert to H.265"),
            Category::Compatible => crate::i18n::tr_str("Pronto", "Ready"),
            Category::Error => crate::i18n::tr_str("Verifica file", "Check file"),
        }
    }

    pub fn folder_label(&self) -> &str {
        if self.folder.is_empty() {
            crate::i18n::tr_str("Cartella principale", "Main folder")
        } else {
            &self.folder
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeError {
    Cancelled,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Summary {
    pub total: usize,
    pub to_convert: usize,
    pub compatible: usize,
    pub errors: usize,
    pub total_bytes: u64,
    pub to_convert_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveryWarning {
    pub path: PathBuf,
    pub message: String,
}

/// Which files a scan looks at: the extensions to include, and words that
/// leave a file out when its name contains them (openings, endings, trailers).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanFilter {
    pub extensions: Vec<String>,
    pub excluded_names: Vec<String>,
}

impl Default for ScanFilter {
    fn default() -> Self {
        Self {
            extensions: VIDEO_EXTENSIONS
                .iter()
                .map(|value| value.to_string())
                .collect(),
            excluded_names: Vec::new(),
        }
    }
}

impl ScanFilter {
    /// Only the file name counts, so a folder called `Intro` does not hide
    /// everything inside it. Both checks ignore case.
    pub fn accepts(&self, path: &Path) -> bool {
        let extension = extension_of(path);
        if !VIDEO_EXTENSIONS.contains(&extension.as_str())
            || !self
                .extensions
                .iter()
                .any(|value| value.eq_ignore_ascii_case(&extension))
        {
            return false;
        }
        let name = file_name(path).to_lowercase();
        !self
            .excluded_names
            .iter()
            .map(|word| word.trim().to_lowercase())
            .any(|word| !word.is_empty() && name.contains(&word))
    }

    /// Split a comma-separated list of words, as typed in the settings.
    pub fn parse_words(text: &str) -> Vec<String> {
        text.split([',', ';', '\n'])
            .map(str::trim)
            .filter(|word| !word.is_empty())
            .map(str::to_string)
            .collect()
    }
}

/// Recursively discover videos without following symbolic links.
/// Directory read failures are reported and the scan continues, unless the
/// root directory itself cannot be read.
pub fn discover_videos(
    directory: &Path,
    cancel: Option<&AtomicBool>,
    on_progress: impl FnMut(usize, &str),
    on_error: impl FnMut(&Path, &str),
) -> Result<Vec<PathBuf>, String> {
    discover_videos_filtered(
        directory,
        &ScanFilter::default(),
        cancel,
        on_progress,
        on_error,
    )
}

/// [`discover_videos`], keeping only the files `filter` accepts.
pub fn discover_videos_filtered(
    directory: &Path,
    filter: &ScanFilter,
    cancel: Option<&AtomicBool>,
    mut on_progress: impl FnMut(usize, &str),
    mut on_error: impl FnMut(&Path, &str),
) -> Result<Vec<PathBuf>, String> {
    let root = fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
    let mut candidates = Vec::new();
    walk(
        directory,
        &root,
        filter,
        cancel,
        &mut candidates,
        &mut on_progress,
        &mut on_error,
    )?;
    Ok(candidates)
}

fn walk(
    directory: &Path,
    root: &Path,
    filter: &ScanFilter,
    cancel: Option<&AtomicBool>,
    candidates: &mut Vec<PathBuf>,
    on_progress: &mut impl FnMut(usize, &str),
    on_error: &mut impl FnMut(&Path, &str),
) -> Result<(), String> {
    if is_cancelled(cancel) {
        return Ok(());
    }
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            on_error(directory, &error.to_string());
            if same_path(directory, root) {
                return Err(format!("{}: {error}", directory.display()));
            }
            return Ok(());
        }
    };

    let mut directories = Vec::new();
    let mut files = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                on_error(directory, &error.to_string());
                continue;
            }
        };
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        if file_type.is_dir() {
            directories.push(path);
        } else if file_type.is_symlink() {
            // A link to a file is left out like a link to a folder: replacing
            // it would put the new film in place of the link.
            continue;
        } else if let Some(original) = unfinished_replacement(&path) {
            let name = file_name(&original);
            let message = if original.exists() {
                crate::tr!(
                    "Sostituzione interrotta: questa è la copia dell’originale. Controlla {name}, poi eliminala.",
                    "Interrupted replacement: this is the copy of the original. Check {name}, then delete it."
                )
            } else {
                crate::tr!(
                    "Sostituzione interrotta: questo è l’originale. Rinominalo in {name} per riaverlo.",
                    "Interrupted replacement: this is the original. Rename it to {name} to have it back."
                )
            };
            on_error(&path, &message);
        } else if file_type.is_file() && !is_own_or_system_file(&path) {
            files.push(path);
        }
    }

    directories.sort_by_key(|path| path.to_string_lossy().to_lowercase());
    files.sort_by_key(|path| path.to_string_lossy().to_lowercase());

    for path in directories {
        if is_cancelled(cancel) {
            return Ok(());
        }
        walk(
            &path,
            root,
            filter,
            cancel,
            candidates,
            on_progress,
            on_error,
        )?;
    }

    for path in files {
        if is_cancelled(cancel) {
            return Ok(());
        }
        if !filter.accepts(&path) {
            continue;
        }
        candidates.push(path.clone());
        let relative = relative_path(&path, root);
        on_progress(candidates.len(), &relative);
    }
    Ok(())
}

/// The suffix of an original set aside while its replacement is checked.
pub const BACKUP_SUFFIX: &str = ".fotogramma-backup";
/// In the name of every output that is not finished yet.
pub const PARTIAL_MARK: &str = ".h265.partial";

/// The original's own path, when `path` is a backup left by a crash.
fn unfinished_replacement(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?.strip_suffix(BACKUP_SUFFIX)?;
    Some(path.with_file_name(name))
}

/// An output that a crash left half written, or one of the `._name` files
/// macOS writes next to the real ones on foreign disks.
fn is_own_or_system_file(path: &Path) -> bool {
    let name = file_name(path);
    name.starts_with("._") || name.contains(PARTIAL_MARK)
}

fn same_path(left: &Path, right: &Path) -> bool {
    left == right || fs::canonicalize(left).ok() == fs::canonicalize(right).ok()
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel
        .map(|flag| flag.load(Ordering::Relaxed))
        .unwrap_or(false)
}

/// The deepest folder that holds every path, so the videos of an imported
/// list get short relative paths.
pub fn common_folder(paths: &[PathBuf]) -> PathBuf {
    let mut common: Option<PathBuf> = None;
    for path in paths {
        let parent = path.parent().unwrap_or(path).to_path_buf();
        common = Some(match common {
            None => parent,
            Some(current) => current
                .ancestors()
                .find(|ancestor| parent.starts_with(ancestor))
                .map(Path::to_path_buf)
                .unwrap_or_default(),
        });
    }
    common.unwrap_or_default()
}

pub fn relative_path(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn parent_label(relative: &str) -> String {
    match Path::new(relative).parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            parent.to_string_lossy().replace('\\', "/")
        }
        _ => String::new(),
    }
}

#[cfg(test)]
fn file_stem(path: &Path) -> String {
    path.file_stem()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn extension_of(path: &Path) -> String {
    path.extension()
        .map(|value| value.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn error_video(path: &Path, root: &Path, message: String, size: Option<u64>) -> VideoInfo {
    let relative = relative_path(path, root);
    VideoInfo {
        hdr: false,
        modified: modified_of(path),
        path: absolute(path),
        relative_path: relative.clone(),
        name: file_name(path),
        folder: parent_label(&relative),
        extension: extension_of(path),
        category: Category::Error,
        codec: None,
        size,
        duration: None,
        width: None,
        height: None,
        error: Some(message),
    }
}

pub fn absolute_path(path: &Path) -> PathBuf {
    absolute(path)
}

/// The folder label of a relative path, as shown in the table.
pub fn folder_of(relative: &str) -> String {
    parent_label(relative)
}

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

/// What a short command printed.
pub struct Captured {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunError {
    Cancelled,
    TimedOut,
    Io(String),
}

/// Run a command to its end and collect its output. It is killed when
/// `cancel` is set or when it takes longer than `limit`: a disk that stopped
/// answering must not hang the application.
pub fn run_captured(
    mut command: Command,
    limit: Option<Duration>,
    cancel: Option<&AtomicBool>,
) -> Result<Captured, RunError> {
    if is_cancelled(cancel) {
        return Err(RunError::Cancelled);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| RunError::Io(error.to_string()))?;
    fn collect(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = pipe.read_to_end(&mut buffer);
            buffer
        })
    }
    let stdout = collect(child.stdout.take().expect("piped stdout"));
    let stderr = collect(child.stderr.take().expect("piped stderr"));
    let deadline = limit.map(|limit| Instant::now() + limit);
    let outcome = loop {
        if is_cancelled(cancel) {
            break Err(RunError::Cancelled);
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break Err(RunError::TimedOut);
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status.success()),
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => break Err(RunError::Io(error.to_string())),
        }
    };
    let success = match outcome {
        Ok(success) => success,
        Err(error) => {
            // A process stuck in a disk read cannot be killed at once, so
            // nobody waits for it here.
            let _ = child.kill();
            std::thread::spawn(move || child.wait());
            return Err(error);
        }
    };
    let text = |reader: std::thread::JoinHandle<Vec<u8>>| {
        String::from_utf8_lossy(&reader.join().unwrap_or_default()).into_owned()
    };
    Ok(Captured {
        success,
        stdout: text(stdout),
        stderr: text(stderr),
    })
}

/// Read the first video stream (`v:0`) and stop ffprobe promptly on cancellation.
pub fn probe_video(
    file_path: &Path,
    root: &Path,
    ffprobe: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<VideoInfo, ProbeError> {
    let size = fs::metadata(file_path).ok().map(|metadata| metadata.len());
    let modified = modified_of(file_path);
    if is_cancelled(cancel) {
        return Err(ProbeError::Cancelled);
    }

    let mut command = process_command(ffprobe);
    command
        .arg("-v")
        .arg("error")
        .arg("-select_streams")
        .arg("v:0")
        .arg("-show_entries")
        .arg("stream=codec_name,width,height,color_transfer:format=duration,size")
        .arg("-of")
        .arg("json")
        .arg(file_path);

    let limit = Duration::from_secs(PROBE_TIMEOUT_SECONDS);
    let output = match run_captured(command, Some(limit), cancel) {
        Ok(output) => output,
        Err(RunError::Cancelled) => return Err(ProbeError::Cancelled),
        Err(RunError::TimedOut) => {
            return Ok(error_video(
                file_path,
                root,
                crate::tr!(
                    "ffprobe non ha risposto entro {PROBE_TIMEOUT_SECONDS} secondi.",
                    "ffprobe did not answer within {PROBE_TIMEOUT_SECONDS} seconds."
                ),
                size,
            ));
        }
        Err(RunError::Io(error)) => return Ok(error_video(file_path, root, error, size)),
    };
    let (stdout, stderr) = (output.stdout, output.stderr);

    if !output.success {
        let details = if stderr.trim().is_empty() {
            if stdout.trim().is_empty() {
                crate::i18n::tr_str(
                    "File non leggibile da ffprobe.",
                    "File not readable by ffprobe.",
                )
                .to_string()
            } else {
                stdout.trim().to_string()
            }
        } else {
            stderr.trim().to_string()
        };
        let last = details.lines().last().unwrap_or_default();
        let last = truncate_chars(last.trim(), 400);
        return Ok(error_video(file_path, root, last, size));
    }

    let metadata: serde_json::Value = match serde_json::from_str(&stdout) {
        Ok(value) => value,
        Err(error) => {
            return Ok(error_video(file_path, root, error.to_string(), size));
        }
    };

    let streams = metadata
        .get("streams")
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();
    if streams.is_empty() {
        return Ok(error_video(
            file_path,
            root,
            crate::i18n::tr_str("Nessun flusso video trovato.", "No video stream found.")
                .to_string(),
            size,
        ));
    }
    let stream = &streams[0];
    let codec = stream
        .get("codec_name")
        .and_then(|value| value.as_str())
        .map(|value| value.to_lowercase())
        .filter(|value| !value.is_empty());
    let Some(codec) = codec else {
        return Ok(error_video(
            file_path,
            root,
            crate::i18n::tr_str("Codec video non disponibile.", "Video codec not available.")
                .to_string(),
            size,
        ));
    };

    let relative = relative_path(file_path, root);
    let format = metadata.get("format");
    let duration = format
        .and_then(|value| value.get("duration"))
        .and_then(number);
    let format_size = format
        .and_then(|value| value.get("size"))
        .and_then(byte_count);
    let category = if COMPATIBLE_CODECS.contains(&codec.as_str()) {
        Category::Compatible
    } else {
        Category::Convert
    };

    let hdr = matches!(
        stream
            .get("color_transfer")
            .and_then(|value| value.as_str()),
        Some("smpte2084") | Some("arib-std-b67")
    );

    Ok(VideoInfo {
        hdr,
        modified,
        path: absolute(file_path),
        relative_path: relative.clone(),
        name: file_name(file_path),
        folder: parent_label(&relative),
        extension: extension_of(file_path),
        category,
        codec: Some(codec),
        size: format_size.or(size),
        duration,
        width: stream.get("width").and_then(integer),
        height: stream.get("height").and_then(integer),
        error: None,
    })
}

/// Probe a batch of candidates at a time so cancellation never leaves a long queue.
/// Results keep discovery order and are finally sorted by relative path.
/// The probing threads never wait for a slow file: each takes the next one.
const MAX_PROBE_THREADS: usize = 8;

pub struct ProbeOutcome {
    pub videos: Vec<VideoInfo>,
    pub cancelled: bool,
    /// How many results came from the cache instead of `ffprobe`.
    pub from_cache: usize,
}

pub fn probe_videos(
    candidates: &[PathBuf],
    root: &Path,
    ffprobe: &Path,
    cancel: Option<&AtomicBool>,
    on_progress: impl FnMut(usize, usize, &str, &VideoInfo),
) -> (Vec<VideoInfo>, bool) {
    let outcome = probe_videos_cached(candidates, root, ffprobe, cancel, None, on_progress);
    (outcome.videos, outcome.cancelled)
}

/// Probe every candidate on a pool of threads, reusing `cache` for files that
/// have not changed. Results come back sorted by path; `on_progress` runs on
/// the calling thread, in completion order.
pub fn probe_videos_cached(
    candidates: &[PathBuf],
    root: &Path,
    ffprobe: &Path,
    cancel: Option<&AtomicBool>,
    cache: Option<&crate::cache::ScanCache>,
    mut on_progress: impl FnMut(usize, usize, &str, &VideoInfo),
) -> ProbeOutcome {
    let worker_count = std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(2)
        .clamp(1, MAX_PROBE_THREADS);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut slots: Vec<Option<VideoInfo>> = vec![None; candidates.len()];
    let (mut processed, mut from_cache, mut cancelled) = (0, 0, false);

    std::thread::scope(|scope| {
        let (sender, receiver) = std::sync::mpsc::channel();
        for _ in 0..worker_count {
            let sender = sender.clone();
            let next = &next;
            scope.spawn(move || loop {
                if is_cancelled(cancel) {
                    break;
                }
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(path) = candidates.get(index) else {
                    break;
                };
                let result = match cache.and_then(|cache| cache.lookup(path, root)) {
                    Some(video) => Ok((video, true)),
                    None => probe_video(path, root, ffprobe, cancel).map(|video| {
                        if let Some(cache) = cache {
                            cache.insert(&video);
                        }
                        (video, false)
                    }),
                };
                if sender.send((index, result)).is_err() {
                    break;
                }
            });
        }
        drop(sender);
        for (index, result) in receiver {
            match result {
                Ok((video, hit)) => {
                    processed += 1;
                    from_cache += usize::from(hit);
                    on_progress(processed, candidates.len(), &video.relative_path, &video);
                    slots[index] = Some(video);
                }
                Err(_) => cancelled = true,
            }
        }
    });

    let mut videos: Vec<VideoInfo> = slots.into_iter().flatten().collect();
    videos.sort_by(|left, right| {
        left.relative_path
            .to_lowercase()
            .cmp(&right.relative_path.to_lowercase())
    });
    ProbeOutcome {
        videos,
        cancelled: cancelled || is_cancelled(cancel),
        from_cache,
    }
}

pub fn summarize(videos: &[VideoInfo], total: Option<usize>) -> Summary {
    let mut summary = Summary {
        total: total.unwrap_or(videos.len()),
        ..Summary::default()
    };
    for video in videos {
        match video.category {
            Category::Convert => {
                summary.to_convert += 1;
                summary.to_convert_bytes += video.size.unwrap_or(0);
            }
            Category::Compatible => summary.compatible += 1,
            Category::Error => summary.errors += 1,
        }
        summary.total_bytes += video.size.unwrap_or(0);
    }
    summary
}

fn number(value: &serde_json::Value) -> Option<f64> {
    let parsed = match value {
        serde_json::Value::Number(number) => number.as_f64(),
        serde_json::Value::String(text) => text.parse::<f64>().ok(),
        _ => None,
    }?;
    if parsed.is_finite() && parsed >= 0.0 {
        Some(parsed)
    } else {
        None
    }
}

fn integer(value: &serde_json::Value) -> Option<u32> {
    number(value).map(|value| value as u32)
}

/// A size in bytes. It is 64 bits on purpose: as a `u32` every file of 4 GiB
/// or more came out as exactly 4 GiB, and with it its bitrate, the totals and
/// the advice.
fn byte_count(value: &serde_json::Value) -> Option<u64> {
    match value {
        serde_json::Value::Number(number) => number.as_u64(),
        serde_json::Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn truncate_chars(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

/// Spawn a command without a console window on Windows.
pub fn process_command(program: &Path) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_size_over_four_gib_is_not_cut_to_four_gib() {
        // The real size of a 1080p remux, as ffprobe prints it (a string).
        let size = serde_json::json!("19798415637");
        assert_eq!(super::byte_count(&size), Some(19_798_415_637));
        assert_eq!(
            super::byte_count(&serde_json::json!(19_798_415_637u64)),
            Some(19_798_415_637)
        );
        assert_eq!(super::byte_count(&serde_json::json!("not a number")), None);
        assert_eq!(super::byte_count(&serde_json::json!(-5)), None);
    }

    use super::*;

    #[test]
    fn reclassify_follows_the_accepted_codecs() {
        let video = |codec: &str, category| VideoInfo {
            hdr: false,
            modified: None,
            path: PathBuf::from(format!("/v/{codec}.mkv")),
            relative_path: format!("{codec}.mkv"),
            name: format!("{codec}.mkv"),
            folder: String::new(),
            extension: "mkv".to_string(),
            category,
            codec: Some(codec.to_string()),
            size: Some(1),
            duration: None,
            width: None,
            height: None,
            error: None,
        };
        let mut videos = vec![
            video("hevc", Category::Compatible),
            video("h264", Category::Convert),
            video("broken", Category::Error),
        ];
        let accepted = vec!["h264".to_string(), "av1".to_string()];
        reclassify(&mut videos, &accepted);
        assert_eq!(videos[0].category, Category::Convert);
        assert_eq!(videos[1].category, Category::Compatible);
        assert_eq!(videos[2].category, Category::Error);
        reclassify(&mut videos, &[]);
        assert_eq!(videos[1].category, Category::Convert);
    }

    #[test]
    fn the_filter_leaves_out_extensions_and_names() {
        let filter = ScanFilter {
            extensions: vec!["MKV".to_string(), "mp4".to_string()],
            excluded_names: ScanFilter::parse_words(" NCOP, nced ;; "),
        };
        assert_eq!(filter.excluded_names, vec!["NCOP", "nced"]);
        assert!(filter.accepts(Path::new("/a/Intro/Show - 01.mkv")));
        assert!(filter.accepts(Path::new("/a/b.MP4")));
        assert!(!filter.accepts(Path::new("/a/opening.webm")));
        assert!(!filter.accepts(Path::new("/a/Show - ncop1.mkv")));
        assert!(!filter.accepts(Path::new("/a/Show NCED.mp4")));
        assert!(!filter.accepts(Path::new("/a/notes.txt")));
        assert!(ScanFilter::default().accepts(Path::new("/a/x.webm")));
    }

    #[test]
    fn the_common_folder_holds_every_path() {
        let paths: Vec<PathBuf> = [
            "/media/shows/a/1.mkv",
            "/media/shows/b/2.mkv",
            "/media/shows/3.mp4",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        assert_eq!(common_folder(&paths), PathBuf::from("/media/shows"));
        assert_eq!(common_folder(&paths[..1]), PathBuf::from("/media/shows/a"));
        assert_eq!(common_folder(&[]), PathBuf::new());
    }

    #[test]
    fn discovery_applies_the_filter() {
        let root = std::env::temp_dir().join(format!("fotogramma-filter-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Intro")).unwrap();
        for name in ["a.mkv", "b.webm", "Show NCOP.mp4", "Intro/c.mp4"] {
            fs::write(root.join(name), "").unwrap();
        }
        let filter = ScanFilter {
            extensions: vec!["mkv".to_string(), "mp4".to_string()],
            excluded_names: vec!["ncop".to_string()],
        };
        let found = discover_videos_filtered(&root, &filter, None, |_, _| {}, |_, _| {}).unwrap();
        let names: Vec<String> = found.iter().map(|path| file_name(path)).collect();
        assert_eq!(names, vec!["c.mp4", "a.mkv"]);
        assert_eq!(
            discover_videos(&root, None, |_, _| {}, |_, _| {})
                .unwrap()
                .len(),
            4
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn classifies_compatible_codecs() {
        for codec in COMPATIBLE_CODECS {
            assert!(codec == "hevc" || codec == "av1");
        }
    }

    #[test]
    fn category_labels_match_the_interface() {
        assert_eq!(Category::Convert.as_str(), "convert");
        assert_eq!(Category::Compatible.order(), 1);
        assert_eq!(Category::Error.order(), 2);
    }

    #[test]
    fn summarizes_categories_and_bytes() {
        let base = VideoInfo {
            hdr: false,
            modified: None,
            path: PathBuf::from("/videos/a.mp4"),
            relative_path: "a.mp4".into(),
            name: "a.mp4".into(),
            folder: String::new(),
            extension: "mp4".into(),
            category: Category::Convert,
            codec: Some("h264".into()),
            size: Some(100),
            duration: Some(10.0),
            width: Some(1920),
            height: Some(1080),
            error: None,
        };
        let mut compatible = base.clone();
        compatible.category = Category::Compatible;
        compatible.size = Some(50);
        let mut error = base.clone();
        error.category = Category::Error;
        error.size = None;

        let summary = summarize(&[base, compatible, error], None);
        assert_eq!(summary.total, 3);
        assert_eq!(summary.to_convert, 1);
        assert_eq!(summary.compatible, 1);
        assert_eq!(summary.errors, 1);
        assert_eq!(summary.to_convert_bytes, 100);
        assert_eq!(summary.total_bytes, 150);
    }

    #[test]
    fn derives_folder_and_name() {
        let path = Path::new("/root/Vacanze/Tramonto.mkv");
        let relative = relative_path(path, Path::new("/root"));
        assert_eq!(relative, "Vacanze/Tramonto.mkv");
        assert_eq!(parent_label(&relative), "Vacanze");
        assert_eq!(extension_of(path), "mkv");
        assert_eq!(file_stem(path), "Tramonto");
    }
}
