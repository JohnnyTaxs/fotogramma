//! Full validation and atomic replacement for verified H.265 outputs.

use crate::conversion::{can_replace, AudioMode};
use crate::i18n::tr_str;
use crate::identity::{
    is_gone, link_or_move, name_too_long, name_too_long_error, unclear, Disk, DISK,
};
pub use crate::identity::{FileStamp, Fingerprint, MoveError, Originals};
use crate::media_tools::prepare_command;
use crate::scanner::{probe_video, run_captured, RunError, VideoInfo, BACKUP_SUFFIX};
use crate::streams::{
    main_video, read_streams, read_timeline, timecode_numbers, StreamInfo, StreamKind, StreamPlan,
};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// What the conversion was asked to do, so the result can be held against it.
pub struct Expected<'a> {
    pub source_streams: &'a [StreamInfo],
    pub plan: &'a StreamPlan,
    pub audio: AudioMode,
    /// The frames the encoder wrote, when FFmpeg said it.
    pub frames: Option<u64>,
    /// The frames read from the original and not given to the encoder.
    pub dropped: u64,
}

/// Whether a line of FFmpeg's log speaks of the file being read. FFmpeg ends
/// with success even when it could not decode part of a file, so its messages
/// have to be read. What the writing side says is left out: the result is
/// checked on its own.
pub fn is_source_error(line: &str) -> bool {
    const WRITER: [&str; 6] = [
        "[mp4 @",
        "[matroska @",
        "[out#",
        "[vost#",
        "[libx265 @",
        "x265 [",
    ];
    let line = line.trim();
    !line.is_empty()
        && !WRITER.iter().any(|prefix| line.starts_with(prefix))
        && !line.starts_with("Last message repeated")
}

fn failed(details: &str) -> String {
    crate::tr!(
        "Decodifica completa non riuscita: {details}",
        "Full decode failed: {details}"
    )
}

fn interrupted() -> String {
    tr_str("Verifica interrotta", "Verification interrupted").to_string()
}

/// Check that a conversion holds everything it should, before it takes the
/// place of the original: codec, duration, one stream for each expected one,
/// copied streams equal bit by bit, and a full decode without a single error
/// and with every frame. `on_progress` gets the seconds decoded so far;
/// setting `cancel` stops the check, which then fails.
pub fn validate_conversion_output(
    original: &VideoInfo,
    output: &Path,
    expected: &Expected,
    ffprobe: &Path,
    ffmpeg: &Path,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(f64),
) -> Result<(), String> {
    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    let metadata = probe_video(output, parent, ffprobe, cancel).map_err(|_| interrupted())?;
    if let Some(error) = metadata.error {
        return Err(error);
    }
    if metadata.codec.as_deref() != Some("hevc") {
        return Err(tr_str(
            "Il codec di output non è HEVC",
            "The output codec is not HEVC",
        )
        .to_string());
    }
    if expected.dropped > 0 {
        return Err(crate::tr!(
            "Fotogrammi scartati durante la conversione: {}",
            "Frames dropped during the conversion: {}",
            expected.dropped
        ));
    }
    let before = read_timeline(&original.path, ffprobe, cancel)?;
    check_duration(original.duration, before.start, metadata.duration)?;

    let streams = read_streams(output, ffprobe, cancel)?;
    check_streams(expected, &streams)?;
    check_timecode(expected.source_streams, &streams)?;
    if before.chapters != read_timeline(output, ffprobe, cancel)?.chapters {
        return Err(tr_str(
            "I capitoli non coincidono con l’originale",
            "The chapters do not match the original",
        )
        .to_string());
    }

    let source = expected.plan.copied(expected.audio);
    let copied = stream_hashes(&original.path, &source, ffmpeg, cancel)?;
    let written = stream_hashes(output, &output_copies(expected, &streams), ffmpeg, cancel)?;
    if copied != written {
        return Err(tr_str(
            "Audio, sottotitoli o copertine non coincidono con l’originale",
            "Audio, subtitles or covers do not match the original",
        )
        .to_string());
    }

    let frames = decode_everything(output, &streams, ffmpeg, cancel, on_progress)?;
    match (expected.frames, frames) {
        (Some(encoded), decoded) if decoded != Some(encoded) => Err(crate::tr!(
            "Fotogrammi mancanti: scritti {encoded}, letti {}",
            "Missing frames: {encoded} written, {} read",
            decoded.unwrap_or(0)
        )),
        _ => Ok(()),
    }
}

/// `start` is where the original begins. The new file begins at zero, and MKV
/// counts the empty time before the first frame as part of the duration.
fn check_duration(original: Option<f64>, start: f64, output: Option<f64>) -> Result<(), String> {
    match (original, output) {
        (Some(original), Some(output)) => {
            // 1% of a long film would be more than a minute.
            let tolerance = (original * 0.01).clamp(1.0, 5.0);
            let far = |length: f64| (length - output).abs() > tolerance;
            if far(original) && far(original - start.max(0.0)) {
                return Err(crate::tr!(
                    "Durata non coerente: originale {original:.2}s, output {output:.2}s",
                    "Duration mismatch: original {original:.2}s, output {output:.2}s"
                ));
            }
            Ok(())
        }
        (Some(_), None) => Err(tr_str(
            "Durata del file convertito non disponibile",
            "Duration of the converted file not available",
        )
        .to_string()),
        _ => Ok(()),
    }
}

/// The timecode of the main video, wherever the new file keeps it.
fn check_timecode(source: &[StreamInfo], output: &[StreamInfo]) -> Result<(), String> {
    let wanted = main_video(source)
        .map(|video| timecode_numbers(&video.timecode))
        .unwrap_or_default();
    if wanted.is_empty()
        || output
            .iter()
            .any(|stream| timecode_numbers(&stream.timecode) == wanted)
    {
        return Ok(());
    }
    Err(tr_str(
        "Il timecode non coincide con l’originale",
        "The timecode does not match the original",
    )
    .to_string())
}

fn of_kind(streams: &[StreamInfo], kind: StreamKind) -> Vec<&StreamInfo> {
    streams
        .iter()
        .filter(|stream| stream.kind == kind)
        .collect()
}

/// One stream of the right kind and codec for each one of the plan.
fn check_streams(expected: &Expected, output: &[StreamInfo]) -> Result<(), String> {
    let source = |index: &u32| {
        expected
            .source_streams
            .iter()
            .find(|stream| stream.index == *index)
    };
    let codecs = |kind| -> Vec<String> {
        of_kind(output, kind)
            .into_iter()
            .map(|stream| stream.codec.clone())
            .collect()
    };
    let wanted = |indexes: &[u32]| -> Vec<String> {
        indexes
            .iter()
            .filter_map(source)
            .map(|stream| stream.codec.clone())
            .collect()
    };
    let plan = expected.plan;
    let mut videos = vec!["hevc".to_string()];
    videos.extend(wanted(&plan.other_videos));
    let audio = match expected.audio {
        AudioMode::Copy => wanted(&plan.audio),
        AudioMode::Aac => vec!["aac".to_string(); plan.audio.len()],
    };
    let subtitles: Vec<String> = plan
        .subtitles
        .iter()
        .filter_map(|(index, converted)| {
            if *converted {
                Some("subrip".to_string())
            } else {
                source(index).map(|stream| stream.codec.clone())
            }
        })
        .collect();
    let covers: Vec<u32> = plan.covers.iter().map(|cover| cover.index).collect();
    // The content of an attachment is its private data, not packets.
    let attached = |streams: Vec<&StreamInfo>| -> Vec<String> {
        streams
            .into_iter()
            .map(|stream| stream.extradata_hash.clone())
            .collect()
    };
    let same = codecs(StreamKind::Video) == videos
        && codecs(StreamKind::Audio) == audio
        && codecs(StreamKind::Subtitle) == subtitles
        && codecs(StreamKind::Cover) == wanted(&covers)
        && of_kind(output, StreamKind::Data).len() == plan.data.len()
        && attached(of_kind(output, StreamKind::Attachment))
            == attached(plan.attachments.iter().filter_map(source).collect());
    if same {
        Ok(())
    } else {
        Err(tr_str(
            "Il numero o il tipo di stream non coincide con l’originale",
            "The number or type of streams does not match the original",
        )
        .to_string())
    }
}

/// The streams of the output that correspond to [`StreamPlan::copied`].
fn output_copies(expected: &Expected, output: &[StreamInfo]) -> Vec<u32> {
    let indexes = |kind| -> Vec<u32> {
        of_kind(output, kind)
            .into_iter()
            .map(|stream| stream.index)
            .collect()
    };
    let mut copies: Vec<u32> = indexes(StreamKind::Video).into_iter().skip(1).collect();
    if expected.audio == AudioMode::Copy {
        copies.extend(indexes(StreamKind::Audio));
    }
    copies.extend(
        indexes(StreamKind::Subtitle)
            .into_iter()
            .zip(&expected.plan.subtitles)
            .filter(|(_, (_, converted))| !converted)
            .map(|(index, _)| index),
    );
    copies.extend(indexes(StreamKind::Data));
    copies.extend(indexes(StreamKind::Cover));
    copies
}

/// The hash of the packets of each stream in `indexes`, in that order.
fn stream_hashes(
    path: &Path,
    indexes: &[u32],
    ffmpeg: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<String>, String> {
    if indexes.is_empty() {
        return Ok(Vec::new());
    }
    let mut command = prepare_command(ffmpeg);
    command.args(["-v", "error", "-i"]).arg(path);
    for index in indexes {
        command.args(["-map", &format!("0:{index}")]);
    }
    command.args(["-c", "copy", "-f", "streamhash", "-hash", "md5", "-"]);
    let output = run_captured(command, None, cancel).map_err(|error| match error {
        RunError::Io(error) => failed(&error),
        _ => interrupted(),
    })?;
    if !output.success {
        return Err(failed(output.stderr.lines().last().unwrap_or_default()));
    }
    // `0,a,MD5=…`; a stream without a single packet still has its line.
    let hashes: Vec<String> = output
        .stdout
        .lines()
        .filter_map(|line| line.split_once("MD5=").map(|(_, hash)| hash.to_string()))
        .collect();
    if hashes.len() != indexes.len() {
        return Err(failed(tr_str("dati mancanti", "missing data")));
    }
    Ok(hashes)
}

/// Audio the packaged FFmpeg can decode. A copied track of another kind is
/// covered by its hash alone.
const DECODABLE_AUDIO: [&str; 22] = [
    "aac",
    "ac3",
    "eac3",
    "dts",
    "truehd",
    "mlp",
    "opus",
    "vorbis",
    "flac",
    "alac",
    "mp3",
    "mp2",
    "pcm_s16le",
    "pcm_s24le",
    "pcm_s32le",
    "pcm_f32le",
    "pcm_s16be",
    "pcm_s24be",
    "pcm_s32be",
    "pcm_u8",
    "pcm_alaw",
    "pcm_mulaw",
];

/// Decode the video and every audio track, and return the number of frames.
/// One line of error is a failure, whatever the exit code says.
fn decode_everything(
    output: &Path,
    streams: &[StreamInfo],
    ffmpeg: &Path,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(f64),
) -> Result<Option<u64>, String> {
    let mut command = prepare_command(ffmpeg);
    command
        .args(["-v", "error", "-xerror", "-nostats"])
        .args(["-progress", "pipe:1", "-i"])
        .arg(output);
    let video = main_video(streams);
    if let Some(video) = video {
        command.args(["-map", &format!("0:{}", video.index)]);
    }
    for stream in of_kind(streams, StreamKind::Audio) {
        if DECODABLE_AUDIO.contains(&stream.codec.as_str()) {
            command.args(["-map", &format!("0:{}", stream.index)]);
        }
    }
    command
        .args(["-fps_mode", "passthrough", "-enc_time_base:v", "demux"])
        .args(["-f", "null", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| failed(&error.to_string()))?;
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
    let has_video = video.is_some();
    let error_reader =
        thread::spawn(move || read_log(stderr, |line| !(has_video && same_time_twice(line))));
    let mut frames = None;
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(interrupted());
        }
        match line_receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => {
                let line = line.trim();
                // FFmpeg names it out_time_ms, but the value is in microseconds.
                if let Some(value) = line.strip_prefix("out_time_ms=") {
                    if let Ok(micros) = value.parse::<f64>() {
                        on_progress((micros / 1_000_000.0).max(0.0));
                    }
                } else if let Some(value) = line.strip_prefix("frame=") {
                    frames = value.trim().parse().ok().or(frames);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let status = child.wait();
    let _ = reader.join();
    let log = error_reader.join().unwrap_or_default();
    let status = status.map_err(|error| failed(&error.to_string()))?;
    match (status.success(), log.first_error) {
        (true, None) => Ok(frames),
        (_, Some(line)) => Err(failed(line.trim())),
        (false, None) => Err(failed(tr_str("errore sconosciuto", "unknown error"))),
    }
}

/// Two frames with one time, as some originals have, are a complaint of the
/// `null` output of the check, not of the decoder. The frames are counted.
/// Only that very message, about the video (the first stream the check maps)
/// and with twice the same time: one that goes back is an error.
fn same_time_twice(line: &str) -> bool {
    const MESSAGE: &str =
        "Application provided invalid, non monotonically increasing dts to muxer in stream 0: ";
    let times = line
        .strip_prefix("[null @ ")
        .and_then(|rest| rest.split_once("] "))
        .filter(|(address, _)| {
            let digits = address.strip_prefix("0x").unwrap_or(address);
            !digits.is_empty() && digits.chars().all(|c| c.is_ascii_hexdigit())
        })
        .and_then(|(_, message)| message.strip_prefix(MESSAGE))
        .and_then(|times| times.split_once(" >= "));
    times.is_some_and(|(last, next)| {
        matches!((last.parse::<i64>(), next.parse::<i64>()), (Ok(a), Ok(b)) if a == b)
    })
}

/// What is worth keeping of a process's log.
#[derive(Debug, Default)]
pub struct Log {
    /// The first line that is an error, and how many there are.
    pub first_error: Option<String>,
    pub errors: usize,
    /// The last lines that are not empty, whatever they say.
    pub tail: Vec<String>,
}

/// Read everything a process writes to its log. A badly damaged file can give
/// one line for every frame, so little is kept, but every line is judged by
/// `is_error` as it comes: a limit before that would hide what follows it. The
/// pipe is always read to its end, or the process would block. File names in
/// it may not be UTF-8.
pub fn read_log(pipe: impl std::io::Read, is_error: impl Fn(&str) -> bool) -> Log {
    const TAIL: usize = 8;
    let mut log = Log::default();
    for line in BufReader::new(pipe).split(b'\n').map_while(Result::ok) {
        let line = String::from_utf8_lossy(&line).trim_end().to_string();
        if line.trim().is_empty() {
            continue;
        }
        if is_error(&line) {
            log.errors += 1;
            log.first_error.get_or_insert_with(|| line.clone());
        }
        if log.tail.len() == TAIL {
            log.tail.remove(0);
        }
        log.tail.push(line);
    }
    log
}

/// Give a converted file the modification date of the original, so media
/// servers that sort by date do not see the whole library as new, and a later
/// scan can tell which file it was made from.
pub fn copy_date(source: &Path, output: &Path) {
    let time = fs::metadata(source).and_then(|metadata| metadata.modified());
    let file = fs::OpenOptions::new().write(true).open(output);
    if let (Ok(time), Ok(file)) = (time, file) {
        let _ = file.set_modified(time);
    }
}

fn backup_path(source: &Path) -> Option<PathBuf> {
    let mut name = source.file_name()?.to_os_string();
    name.push(BACKUP_SUFFIX);
    Some(source.with_file_name(name))
}

/// What would stop [`replace_verified_output`], asked before the hours of
/// encoding rather than after them.
pub fn check_replaceable(source: &Path) -> Result<(), String> {
    if !can_replace(source) {
        return Err(tr_str(
            "La sostituzione è disponibile solo per file MKV e MP4",
            "Replacement is only available for MKV and MP4 files",
        )
        .to_string());
    }
    if fs::symlink_metadata(source).is_ok_and(|data| data.file_type().is_symlink()) {
        return Err(tr_str(
            "È un collegamento a un altro file: converti quello.",
            "This is a link to another file: convert that one.",
        )
        .to_string());
    }
    match backup_path(source) {
        Some(backup) if backup.exists() => Err(crate::tr!(
            "Backup già presente: {}. Spostalo o eliminalo prima di riprovare.",
            "Backup already present: {}. Move or delete it before trying again.",
            backup.display()
        )),
        // Known now, not after hours of work.
        Some(backup) if name_too_long(&backup) => Err(name_too_long_error(source)),
        Some(_) => Ok(()),
        None => Err(tr_str("Percorso originale non valido", "Invalid original path").to_string()),
    }
}

/// Keep the original under the backup name. A second link leaves the original
/// in its place, so that there is no moment without it; where the disk has no
/// links the file is renamed. A backup that is already there, perhaps of
/// another copy of the application, is never touched.
fn set_aside(disk: &Disk, source: &Path, backup: &Path) -> Result<(), MoveError> {
    link_or_move(disk, source, backup)
}

/// Wait until a file, or a folder's list of names, is really on the disk.
fn sync(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        // Windows cannot open a folder this way, and some shares refuse it.
        if let Ok(folder) = fs::File::open(path) {
            let _ = folder.sync_all();
        }
        return Ok(());
    }
    match fs::OpenOptions::new().write(true).open(path)?.sync_all() {
        // Some network shares have no such request.
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::InvalidInput
            ) =>
        {
            Ok(())
        }
        result => result,
    }
}

/// Give the new file the date, permissions, group and extended attributes
/// (Finder tags, for one) of the original. What the disk refuses is left as it is.
fn copy_attributes(source: &Path, output: &Path) {
    let Ok(metadata) = fs::metadata(source) else {
        return;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        for name in xattr::list(source).into_iter().flatten() {
            if let Ok(Some(value)) = xattr::get(source, &name) {
                let _ = xattr::set(output, &name, &value);
            }
        }
        let _ = std::os::unix::fs::chown(output, None, Some(metadata.gid()));
    }
    copy_date(source, output);
    // Last: a read-only file takes no other change.
    let _ = fs::set_permissions(output, metadata.permissions());
}

fn changed_meanwhile() -> std::io::Error {
    std::io::Error::other(tr_str(
        "il file è cambiato durante la conversione",
        "the file changed during the conversion",
    ))
}

fn unchanged(error: impl std::fmt::Display) -> MoveError {
    MoveError::Failed(std::io::Error::other(crate::tr!(
        "Originale non modificato: {error}",
        "Original left unchanged: {error}"
    )))
}

/// Atomically replace the original, restoring a backup on any failure.
/// `before` and `content` are what the original looked like when its
/// conversion started: a file that changed since then is not the one that was
/// converted. Returns what to tell the user. After [`MoveError::Unclear`] the
/// new file must be kept as well.
pub fn replace_verified_output(
    original_path: &Path,
    output: &Path,
    before: Option<FileStamp>,
    content: Option<&Fingerprint>,
    ffprobe: &Path,
) -> Result<String, MoveError> {
    replace_on(&DISK, original_path, output, before, content, ffprobe)
}

fn replace_on(
    disk: &Disk,
    source: &Path,
    output: &Path,
    before: Option<FileStamp>,
    content: Option<&Fingerprint>,
    ffprobe: &Path,
) -> Result<String, MoveError> {
    check_replaceable(source).map_err(std::io::Error::other)?;
    let same = |path: &Path| {
        before.is_some()
            && FileStamp::of(path) == before
            && content.is_some_and(|content| content.is_at(path))
    };
    if !same(source) {
        return Err(unchanged(changed_meanwhile()));
    }
    let backup = backup_path(source).expect("checked above");
    let parent = source.parent().unwrap_or_else(|| Path::new("."));
    // Before anything moves, the new file has to be on the disk for good.
    sync(output).map_err(unchanged)?;
    let new = Fingerprint::of(output).map_err(unchanged)?;
    copy_attributes(source, output);
    // Only a backup made here may be put back or deleted.
    match set_aside(disk, source, &backup) {
        Err(MoveError::Failed(error)) => return Err(unchanged(error)),
        result => result?,
    }
    // What the backup holds: a file saved over the original a moment ago too.
    let held = Fingerprint::of(&backup).map_err(|error| unclear(error, source, &backup))?;
    let result = (|| -> Result<(), String> {
        if !same(&backup) {
            return Err(changed_meanwhile().to_string());
        }
        // On failure the backup goes back in place below.
        let moved = (disk.rename)(output, source);
        // The answer can be lost, and be about a file of someone else: what
        // counts is what is there.
        if !new.is_at(source) {
            return Err(match moved {
                Err(error) => error.to_string(),
                Ok(()) => tr_str(
                    "il nuovo file non è al suo posto",
                    "the new file is not in its place",
                )
                .to_string(),
            });
        }
        let _ = sync(parent);
        let final_info = probe_video(source, parent, ffprobe, None).map_err(|_| {
            tr_str("Controllo finale interrotto", "Final check interrupted").to_string()
        })?;
        if final_info.category != crate::scanner::Category::Compatible {
            return Err(final_info.error.unwrap_or_else(|| {
                tr_str(
                    "Controllo finale del codec non riuscito",
                    "Final codec check failed",
                )
                .to_string()
            }));
        }
        // A program that had the original open can have written to it since.
        if !same(&backup) {
            return Err(changed_meanwhile().to_string());
        }
        match fs::remove_file(&backup) {
            Err(error) if !is_gone(&backup) => Err(error.to_string()),
            _ => Ok(()),
        }
    })();
    let Err(error) = result else {
        return Ok(tr_str(
            "Originale sostituito dopo verifica completa",
            "Original replaced after full verification",
        )
        .to_string());
    };
    // The backup goes over nothing but the original itself or the new file,
    // and only while it is the file that was set aside.
    let free = is_gone(source) || held.is_at(source) || new.is_at(source);
    if !free || !held.is_at(&backup) {
        return Err(unclear(error, source, &backup));
    }
    match restore_backup(disk, &backup, source, &held) {
        Ok(()) => Err(unchanged(error)),
        Err(restore_error) => Err(MoveError::Unclear(crate::tr!(
            "{error}. Ripristino non riuscito: {restore_error}. Backup: {}",
            "{error}. Restore failed: {restore_error}. Backup: {}",
            backup.display()
        ))),
    }
}

/// Put the backup back in place, over the failed output if it is there.
fn restore_backup(
    disk: &Disk,
    backup: &Path,
    source: &Path,
    held: &Fingerprint,
) -> std::io::Result<()> {
    let moved = (disk.rename)(backup, source);
    if !held.is_at(source) {
        return Err(moved.err().unwrap_or_else(changed_meanwhile));
    }
    // Renaming one link over another of the same file does nothing on Unix:
    // the original is in its place, only the second name is left.
    if !is_gone(backup) {
        fs::remove_file(backup)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::VideoInfo;

    fn video(path: &Path) -> VideoInfo {
        VideoInfo {
            hdr: false,
            modified: None,
            path: path.to_path_buf(),
            relative_path: "one.mkv".into(),
            name: "one.mkv".into(),
            folder: String::new(),
            extension: "mkv".into(),
            category: crate::scanner::Category::Convert,
            codec: Some("h264".into()),
            size: None,
            duration: Some(10.0),
            width: Some(1920),
            height: Some(1080),
            error: None,
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!("foto-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    /// An original and its conversion, and the outcome of the replacement.
    /// ffprobe is missing, so the final check always fails.
    fn replace(directory: &Path, before: Option<FileStamp>) -> (bool, String) {
        let content = Fingerprint::of(&directory.join("one.mkv")).ok();
        let original = directory.join("one.mkv");
        let output = directory.join("one.h265.partial.mkv");
        fs::write(&output, b"converted").unwrap();
        let missing = Path::new("/missing/ffprobe");
        match replace_verified_output(&original, &output, before, content.as_ref(), missing) {
            Ok(message) => (true, message),
            Err(error) => (false, error.to_string()),
        }
    }

    #[test]
    fn a_stale_backup_stops_the_replacement() {
        let directory = scratch("replace");
        let original = directory.join("one.mkv");
        fs::write(&original, b"original").unwrap();
        let backup = directory.join("one.mkv.fotogramma-backup");
        fs::write(&backup, b"stale").unwrap();
        assert!(check_replaceable(&original).is_err(), "known beforehand");
        let (replaced, message) = replace(&directory, FileStamp::of(&original));
        assert!(!replaced);
        assert!(message.contains("Backup già presente"));
        assert_eq!(fs::read(&original).unwrap(), b"original");
        assert_eq!(fs::read(&backup).unwrap(), b"stale");
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn failed_final_check_restores_the_original() {
        let directory = scratch("restore");
        let original = directory.join("one.mkv");
        fs::write(&original, b"original").unwrap();
        let (replaced, _) = replace(&directory, FileStamp::of(&original));
        assert!(!replaced);
        assert_eq!(fs::read(&original).unwrap(), b"original");
        assert!(!directory.join("one.mkv.fotogramma-backup").exists());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn an_original_that_changed_meanwhile_is_kept() {
        let directory = scratch("changed");
        let original = directory.join("one.mkv");
        fs::write(&original, b"original").unwrap();
        let before = FileStamp::of(&original);
        fs::write(&original, b"a newer and longer version").unwrap();
        let (replaced, message) = replace(&directory, before);
        assert!(!replaced && message.contains("cambiato"), "{message}");
        assert_eq!(fs::read(&original).unwrap(), b"a newer and longer version");
        let _ = fs::remove_dir_all(&directory);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_never_replaced() {
        let directory = scratch("link");
        let target = directory.join("target.mkv");
        let link = directory.join("one.mkv");
        fs::write(&target, b"original").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let (replaced, _) = replace(&directory, FileStamp::of(&link));
        assert!(!replaced);
        assert!(link.is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"original");
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_backup_made_by_someone_else_is_left_alone() {
        let directory = scratch("backup-race");
        let original = directory.join("one.mkv");
        let backup = directory.join("one.mkv.fotogramma-backup");
        fs::write(&original, b"original").unwrap();
        fs::write(&backup, b"of another program").unwrap();
        // Between the check and the move.
        let MoveError::Failed(error) = set_aside(&DISK, &original, &backup).unwrap_err() else {
            panic!("it is known that nothing moved");
        };
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&backup).unwrap(), b"of another program");
        assert_eq!(fs::read(&original).unwrap(), b"original");
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn duration_tolerance_is_one_percent_between_one_and_five_seconds() {
        let check_duration = |original, output| super::check_duration(original, 0.0, output);
        assert!(check_duration(Some(10.0), Some(10.9)).is_ok());
        assert!(check_duration(Some(10.0), Some(11.1)).is_err());
        assert!(check_duration(Some(300.0), Some(297.5)).is_ok());
        assert!(check_duration(Some(7200.0), Some(7190.0)).is_err());
        assert!(check_duration(Some(10.0), None).is_err());
        assert!(check_duration(None, Some(10.0)).is_ok());
        // The empty time before the first frame, counted by MKV.
        assert!(super::check_duration(Some(12.0), 9.0, Some(3.0)).is_ok());
        assert!(super::check_duration(Some(12.0), 9.0, Some(6.0)).is_err());
    }

    #[test]
    fn replacing_a_path_without_a_file_name_is_refused() {
        let missing = Path::new("/missing");
        let replaced =
            replace_verified_output(Path::new("/"), Path::new("/tmp/x"), None, None, missing);
        assert!(replaced.is_err());
    }

    #[test]
    fn validation_fails_when_the_output_cannot_be_probed() {
        let directory = scratch("validate");
        let output = directory.join("one.h265.partial.mkv");
        fs::write(&output, b"not a video").unwrap();
        let valid = validate_conversion_output(
            &video(&directory.join("one.mkv")),
            &output,
            &Expected {
                source_streams: &[],
                plan: &StreamPlan::default(),
                audio: AudioMode::Copy,
                frames: None,
                dropped: 0,
            },
            Path::new("/missing/ffprobe"),
            Path::new("/missing/ffmpeg"),
            None,
            &mut |_| {},
        );
        assert!(valid.is_err());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn only_messages_about_the_source_count_as_its_errors() {
        let log = [
            "[mp4 @ 0x1] Valid timecode frame rate must be specified.",
            "    Last message repeated 1 times",
            "",
            "[matroska,webm @ 0x2] Unsupported encoding type",
            "[h264 @ 0x3] error while decoding MB 1 2",
            "x265 [warning]: something",
        ];
        let log = read_log(log.join("\n").as_bytes(), is_source_error);
        assert_eq!(log.errors, 2, "{log:?}");
        assert!(log.first_error.unwrap().contains("Unsupported"));
        // Not even after more messages than anyone would keep.
        let long = "x265 [warning]: something\n".repeat(2000) + "[h264 @ 0x3] error";
        let log = read_log(long.as_bytes(), is_source_error);
        assert_eq!((log.errors, log.tail.len()), (1, 8));
    }

    /// What the check makes of a decoder that says `log` and ends well.
    #[cfg(unix)]
    fn decode_with(log: &str) -> Result<Option<u64>, String> {
        use std::os::unix::fs::PermissionsExt;
        let directory = scratch(&format!("decode-{}", log.len()));
        fs::write(directory.join("log"), log).unwrap();
        let tool = directory.join("ffmpeg");
        let script = "#!/bin/sh\necho frame=1100\ncat \"${0%/*}/log\" >&2\n";
        fs::write(&tool, script).unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        let streams = crate::streams::parse_streams(
            r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"hevc"}]}"#,
        );
        let streams = streams.unwrap();
        let result = decode_everything(Path::new("/x"), &streams, &tool, None, &mut |_| {});
        let _ = fs::remove_dir_all(&directory);
        result
    }

    #[cfg(unix)]
    const TWICE: &str = "[null @ 0x1f] Application provided invalid, non monotonically increasing dts to muxer in stream 0: 40 >= 40\n";

    #[cfg(unix)]
    #[test]
    fn a_decoding_error_is_seen_after_any_number_of_permitted_messages() {
        assert_eq!(decode_with(&TWICE.repeat(540)), Ok(Some(1100)));
        let error = "[hevc @ 0x2] Too many default refs in PPS: 33/33.";
        let result = decode_with(&(TWICE.repeat(540) + error));
        assert!(result.unwrap_err().contains(error));
    }

    #[cfg(unix)]
    #[test]
    fn only_two_equal_times_of_the_video_are_permitted() {
        assert!(decode_with(TWICE).is_ok());
        for (from, to) in [
            ("40 >= 40", "40 >= 20"),
            ("40 >= 40", "20 >= 40"),
            ("40 >= 40", "40 >= 40 and more"),
            ("40 >= 40", "NOPTS >= NOPTS"),
            ("stream 0", "stream 1"),
            ("[null @", "[mp4 @"),
            ("0x1f]", "0x1f] [hevc @ 0x2]"),
        ] {
            assert!(decode_with(&TWICE.replace(from, to)).is_err(), "{to}");
        }
    }

    #[test]
    fn a_file_with_the_same_size_and_date_is_told_apart() {
        let directory = scratch("twin");
        let original = directory.join("one.mkv");
        let output = directory.join("out.mkv");
        fs::write(&original, b"original").unwrap();
        fs::write(&output, b"converted").unwrap();
        let before = FileStamp::of(&original).unwrap();
        let content = Fingerprint::of(&original).unwrap();
        fs::write(&original, b"another!").unwrap();
        let file = fs::File::options().write(true).open(&original).unwrap();
        file.set_modified(before.modified.unwrap()).unwrap();
        assert_eq!(FileStamp::of(&original), Some(before));
        for content in [Some(&content), None] {
            let missing = Path::new("/missing/ffprobe");
            let result =
                replace_verified_output(&original, &output, Some(before), content, missing);
            assert!(result.unwrap_err().to_string().contains("cambiato"));
        }
        assert_eq!(fs::read(&original).unwrap(), b"another!");
        let _ = fs::remove_dir_all(&directory);
    }

    /// A share without links, where `rename` is what the test says.
    fn on_a_share(
        directory: &Path,
        rename: &dyn Fn(&Path, &Path) -> std::io::Result<()>,
    ) -> Result<String, MoveError> {
        replace_with(directory, rename, Path::new("/missing/ffprobe"))
    }

    fn replace_with(
        directory: &Path,
        rename: &dyn Fn(&Path, &Path) -> std::io::Result<()>,
        ffprobe: &Path,
    ) -> Result<String, MoveError> {
        let original = directory.join("one.mkv");
        let output = directory.join("out.mkv");
        fs::write(&original, b"original").unwrap();
        fs::write(&output, b"converted").unwrap();
        let disk = Disk {
            link: &|_, _| Err(std::io::ErrorKind::Unsupported.into()),
            rename,
        };
        let before = FileStamp::of(&original);
        let content = Fingerprint::of(&original).ok();
        replace_on(&disk, &original, &output, before, content.as_ref(), ffprobe)
    }

    /// Another program had the original open, and saves it during the last
    /// check: that work is only in the backup.
    #[cfg(unix)]
    #[test]
    fn a_backup_written_to_during_the_final_check_stays() {
        use std::os::unix::fs::PermissionsExt;
        let directory = scratch("late-write");
        let backup = directory.join("one.mkv.fotogramma-backup");
        let ffprobe = directory.join("ffprobe");
        let answer = r#"{"streams":[{"codec_type":"video","codec_name":"hevc"}],"format":{}}"#;
        for late in ["", " edited"] {
            let script = format!(
                "#!/bin/sh\nprintf '{late}' >>'{}'\necho '{answer}'\n",
                backup.display()
            );
            fs::write(&ffprobe, script).unwrap();
            fs::set_permissions(&ffprobe, fs::Permissions::from_mode(0o755)).unwrap();
            let result = replace_with(&directory, &|from, to| fs::rename(from, to), &ffprobe);
            if late.is_empty() {
                assert!(result.is_ok(), "{result:?}");
                assert!(!backup.exists());
            } else {
                assert!(matches!(result, Err(MoveError::Unclear(_))), "{result:?}");
                assert_eq!(fs::read(&backup).unwrap(), b"original edited");
            }
            assert_eq!(fs::read(directory.join("one.mkv")).unwrap(), b"converted");
        }
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn answers_lost_by_a_share_do_not_lose_the_original() {
        let directory = scratch("share-lost");
        // Every move is done and reported as failed. The final check fails
        // too (no ffprobe), so the original has to come back.
        let result = on_a_share(&directory, &|from, to| {
            fs::rename(from, to)?;
            Err(std::io::ErrorKind::TimedOut.into())
        });
        assert!(matches!(result, Err(MoveError::Failed(_))), "{result:?}");
        assert_eq!(fs::read(directory.join("one.mkv")).unwrap(), b"original");
        assert!(!directory.join("one.mkv.fotogramma-backup").exists());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn the_backup_never_goes_over_a_file_of_someone_else() {
        let directory = scratch("share-foreign");
        let source = directory.join("one.mkv");
        let result = on_a_share(&directory, &|from, to| {
            if from.ends_with("out.mkv") {
                // Another program saves a film there, and the move fails.
                fs::write(to, b"a film of someone else")?;
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            fs::rename(from, to)
        });
        let Err(MoveError::Unclear(message)) = result else {
            panic!("{result:?}");
        };
        let backup = directory.join("one.mkv.fotogramma-backup");
        for path in [&source, &backup] {
            assert!(message.contains(&path.display().to_string()), "{message}");
        }
        assert_eq!(fs::read(&source).unwrap(), b"a film of someone else");
        assert_eq!(fs::read(&backup).unwrap(), b"original");
        assert_eq!(fs::read(directory.join("out.mkv")).unwrap(), b"converted");
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_name_without_room_for_the_backup_is_refused_beforehand() {
        let directory = scratch("long-backup");
        let original = directory.join("n".repeat(240) + ".mkv");
        fs::write(&original, b"original").unwrap();
        let error = check_replaceable(&original).unwrap_err();
        assert!(error.contains("troppo lungo"), "{error}");
        let _ = fs::remove_dir_all(&directory);
    }
}
