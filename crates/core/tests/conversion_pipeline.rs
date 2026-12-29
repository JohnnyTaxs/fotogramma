//! End-to-end checks of the conversion safety rules with real FFmpeg binaries.
//!
//! These tests are skipped when FFmpeg is not installed, unless
//! `FOTOGRAMMA_REQUIRE_TOOLS` is set (CI): then its absence is a failure. They
//! never touch a user file: every fixture lives in a private temporary
//! directory.

use fotogramma_core::conversion::{
    allocate_output_path, allocate_partial_path, build_ffmpeg_args, profile, AudioMode,
    ConversionProfile,
};
use fotogramma_core::media_tools::{ffmpeg_path, ffprobe_path, prepare_command};
use fotogramma_core::scanner::{probe_video, Category};
use fotogramma_core::streams::{cover_args, read_streams, StreamInfo, StreamKind, StreamPlan};
use fotogramma_core::verification::{
    is_source_error, replace_verified_output, validate_conversion_output, Expected, FileStamp,
    Fingerprint,
};
use std::path::{Path, PathBuf};
use std::process::Stdio;

fn tools() -> Option<(PathBuf, PathBuf)> {
    let found = ffmpeg_path().ok().zip(ffprobe_path().ok());
    assert!(
        found.is_some() || std::env::var_os("FOTOGRAMMA_REQUIRE_TOOLS").is_none(),
        "FFmpeg not found, but FOTOGRAMMA_REQUIRE_TOOLS is set"
    );
    found
}

fn temp_dir(name: &str) -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("fotogramma-pipeline-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("temporary directory");
    directory
}

fn run(command: &mut std::process::Command, what: &str) {
    let output = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|error| panic!("{what}: {error}"));
    assert!(
        output.status.success(),
        "{what}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Pick an encoder the tested build actually provides. Development machines
/// have libx264; the packaged minimal FFmpeg ships the tiny mpeg4 encoder
/// instead, so the same safety pipeline can be exercised in a clean install.
fn video_encoder(ffmpeg: &Path) -> (&'static str, &'static str) {
    let output = prepare_command(ffmpeg)
        .args(["-hide_banner", "-encoders"])
        .output()
        .expect("ffmpeg -encoders");
    let text = String::from_utf8_lossy(&output.stdout);
    if text.contains(" libx264 ") {
        ("libx264", "h264")
    } else {
        ("mpeg4", "mpeg4")
    }
}

/// Create a two-second H.264 (or fallback) MP4 used by the conversion tests.
///
/// The source is written as raw YUV so the packaged minimal FFmpeg does not
/// need the `lavfi` device or any test-source filter to run this check.
fn make_source(ffmpeg: &Path, directory: &Path) -> (PathBuf, &'static str) {
    let (encoder, codec) = video_encoder(ffmpeg);
    let (width, height, frames) = (320usize, 240usize, 50usize);
    let mut raw = Vec::with_capacity(width * height * 3 / 2 * frames);
    for _ in 0..frames {
        raw.extend(std::iter::repeat_n(16u8, width * height)); // limited-range black
        raw.extend(std::iter::repeat_n(128u8, width * height / 2)); // neutral chroma
    }
    let raw_path = directory.join("source.yuv");
    std::fs::write(&raw_path, raw).expect("raw fixture");

    let source = directory.join("original.mp4");
    let mut command = prepare_command(ffmpeg);
    command
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            "320x240",
            "-framerate",
            "25",
            "-i",
        ])
        .arg(&raw_path)
        .args(["-c:v", encoder, "-pix_fmt", "yuv420p"])
        .arg(&source);
    run(&mut command, "generate fixture");
    (source, codec)
}

/// A conversion done with the commands of the application.
struct Converted {
    streams: Vec<StreamInfo>,
    plan: StreamPlan,
    profile: ConversionProfile,
    source: PathBuf,
    log: Vec<String>,
    /// The frames given to the encoder, and those left out.
    frames: Option<u64>,
    dropped: u64,
}

impl Converted {
    /// Hold `output` against the source, as before a replacement.
    fn check(&self, output: &Path) -> Result<(), String> {
        self.check_with(output, None, &mut |_| {})
    }

    fn check_with(
        &self,
        output: &Path,
        cancel: Option<&std::sync::atomic::AtomicBool>,
        on_progress: &mut dyn FnMut(f64),
    ) -> Result<(), String> {
        let (ffmpeg, ffprobe) = tools().unwrap();
        let info = probe_video(&self.source, Path::new("/"), &ffprobe, None).unwrap();
        let expected = Expected {
            source_streams: &self.streams,
            plan: &self.plan,
            audio: self.profile.audio_mode,
            frames: self.frames,
            dropped: self.dropped,
        };
        validate_conversion_output(
            &info,
            output,
            &expected,
            &ffprobe,
            &ffmpeg,
            cancel,
            on_progress,
        )
    }
}

fn convert_with(source: &Path, destination: &Path, profile: ConversionProfile) -> Converted {
    let (ffmpeg, ffprobe) = tools().unwrap();
    let container = destination.extension().unwrap().to_str().unwrap();
    let streams = read_streams(source, &ffprobe, None).expect("streams");
    let plan = StreamPlan::new(&streams, container, &profile.pixel_format);
    let directory = destination.parent().unwrap();
    let mut covers = Vec::new();
    if plan.covers_as_files {
        covers = (0..plan.covers.len())
            .map(|index| directory.join(format!("cover-{index}")))
            .collect();
    }
    if !covers.is_empty() {
        let mut command = prepare_command(&ffmpeg);
        run(
            command.args(cover_args(source, &plan, &covers)),
            "read the covers",
        );
    }
    let output = prepare_command(&ffmpeg)
        .args(build_ffmpeg_args(
            &profile,
            source,
            destination,
            &plan,
            &covers,
        ))
        .stdin(Stdio::null())
        .output()
        .expect("ffmpeg");
    let log = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "ffmpeg conversion: {log}");
    let progress = String::from_utf8_lossy(&output.stdout).into_owned();
    let last = |key: &str| {
        let value = progress
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix(key));
        value.and_then(|value| value.trim().parse().ok())
    };
    Converted {
        frames: last("frame="),
        dropped: last("drop_frames=").unwrap_or(0),
        streams,
        plan,
        profile,
        source: source.to_path_buf(),
        log: log.lines().map(str::to_string).collect(),
    }
}

fn convert(source: &Path, destination: &Path) -> Converted {
    convert_with(source, destination, profile("fast").unwrap())
}

fn source_errors(log: &[String]) -> Vec<&String> {
    log.iter().filter(|line| is_source_error(line)).collect()
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn kinds(path: &Path) -> Vec<(StreamKind, String)> {
    let (_, ffprobe) = tools().unwrap();
    read_streams(path, &ffprobe, None)
        .unwrap()
        .into_iter()
        .map(|stream| (stream.kind, stream.codec))
        .collect()
}

macro_rules! need_tools {
    () => {
        match tools() {
            Some(tools) => tools,
            None => {
                eprintln!("FFmpeg not found: skipping media pipeline test");
                return;
            }
        }
    };
}

#[test]
fn converts_a_short_h264_to_hevc_without_touching_the_original() {
    let (ffmpeg, ffprobe) = need_tools!();
    let directory = temp_dir("copy");
    let (source, source_codec) = make_source(&ffmpeg, &directory);
    let original_bytes = std::fs::read(&source).expect("source bytes");

    let info = probe_video(&source, &directory, &ffprobe, None).expect("probe source");
    assert_eq!(info.category, Category::Convert);
    assert_eq!(info.codec.as_deref(), Some(source_codec));

    let output = allocate_output_path(&source, &directory, "mp4").expect("output path");
    let converted = convert(&source, &output);

    // The full decode reports how far it is, for the time left.
    let mut decoded = Vec::new();
    converted
        .check_with(&output, None, &mut |seconds| decoded.push(seconds))
        .expect("validation");
    assert!(
        decoded.last().is_some_and(|seconds| *seconds > 1.5),
        "decode progress: {decoded:?}"
    );

    // Stopped before it starts: the check fails and says so.
    let stop = std::sync::atomic::AtomicBool::new(true);
    let stopped = converted.check_with(&output, Some(&stop), &mut |_| {});
    assert!(stopped.is_err());

    let result = probe_video(&output, &directory, &ffprobe, None).expect("probe output");
    assert_eq!(result.category, Category::Compatible);
    assert_eq!(result.codec.as_deref(), Some("hevc"));

    assert_eq!(
        std::fs::read(&source).expect("original still readable"),
        original_bytes,
        "the original must stay byte-identical in copy mode"
    );
    let _ = std::fs::remove_dir_all(&directory);
}

/// 24 frames a second and then 120, starting after nine seconds, with audio
/// that the packaged FFmpeg copies but cannot decode.
#[test]
fn every_frame_of_a_variable_rate_video_survives() {
    let _ = need_tools!();
    let directory = temp_dir("variable");
    let source = fixture("variable-rate.mkv");
    let output = directory.join("out.mkv");
    let converted = convert(&source, &output);
    assert_eq!(converted.frames, Some(192));
    converted.check(&output).expect("validation");

    let mut lossy = converted;
    lossy.dropped = 1;
    assert!(lossy.check(&output).is_err(), "a dropped frame is seen");
    let _ = std::fs::remove_dir_all(&directory);
}

/// Some frames have the time of the one before.
#[test]
fn frames_with_the_same_time_are_all_kept_and_accepted() {
    let _ = need_tools!();
    let directory = temp_dir("same-times");
    for container in ["mkv", "mp4"] {
        let output = directory.join(format!("out.{container}"));
        let converted = convert(&fixture("same-times.mkv"), &output);
        assert_eq!(converted.frames, Some(48));
        converted.check(&output).expect(container);
    }
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn replaces_the_original_only_after_full_verification() {
    let (ffmpeg, ffprobe) = need_tools!();
    let directory = temp_dir("replace");
    let (source, _) = make_source(&ffmpeg, &directory);
    let before = FileStamp::of(&source);
    let content = Fingerprint::of(&source).ok();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o640)).unwrap();
    }

    let partial = allocate_partial_path(&source, &directory, "mp4");
    convert(&source, &partial)
        .check(&partial)
        .expect("validation");
    let replaced = replace_verified_output(&source, &partial, before, content.as_ref(), &ffprobe);
    assert!(replaced.is_ok(), "replacement failed: {replaced:?}");
    assert!(!partial.exists(), "the partial file must be gone");
    let backup = directory.join("original.mp4.fotogramma-backup");
    assert!(!backup.exists(), "the backup must be removed after success");

    let result = probe_video(&source, &directory, &ffprobe, None).expect("probe final");
    assert_eq!(result.codec.as_deref(), Some("hevc"));
    let after = std::fs::metadata(&source).unwrap();
    assert_eq!(after.modified().ok(), before.unwrap().modified);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(after.permissions().mode() & 0o777, 0o640);
    }
    let _ = std::fs::remove_dir_all(&directory);
}

/// The packets of a subtitle track, as ffprobe reads them.
fn subtitle_packets(path: &Path, codec: &str) -> usize {
    let (_, ffprobe) = tools().unwrap();
    let streams = read_streams(path, &ffprobe, None).unwrap();
    let index = streams
        .iter()
        .find(|stream| stream.codec == codec)
        .map(|stream| stream.index)
        .expect(codec);
    let output = prepare_command(&ffprobe)
        .args(["-v", "error", "-select_streams", &index.to_string()])
        .args(["-show_entries", "packet=size", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count()
}

/// mkvmerge compresses PGS by default. An FFmpeg without zlib copies nothing
/// of it, or copies it still compressed, and ends with success.
#[test]
fn compressed_subtitles_fonts_and_covers_survive() {
    need_tools!();
    let directory = temp_dir("compressed");
    let source = fixture("compressed-tracks.mkv");
    let output = directory.join("out.mkv");
    let converted = convert(&source, &output);
    assert!(
        source_errors(&converted.log).is_empty(),
        "{:?}",
        converted.log
    );
    converted.check(&output).expect("validation");
    assert_eq!(subtitle_packets(&output, "hdmv_pgs_subtitle"), 6);
    assert_eq!(subtitle_packets(&output, "subrip"), 2);
    let expected: Vec<(StreamKind, String)> = kinds(&source)
        .into_iter()
        .map(|(kind, codec)| match kind {
            StreamKind::Video => (kind, "hevc".to_string()),
            _ => (kind, codec),
        })
        .collect();
    assert_eq!(kinds(&output), expected);
    assert_eq!(expected.len(), 7);
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn a_result_without_the_subtitles_of_the_original_is_refused() {
    let (ffmpeg, _) = need_tools!();
    let directory = temp_dir("missing-subtitles");
    let source = fixture("compressed-tracks.mkv");
    let good = directory.join("good.mkv");
    let converted = convert(&source, &good);
    // One track less, and then the right number with another content.
    let less = directory.join("less.mkv");
    let mut command = prepare_command(&ffmpeg);
    command.args(["-v", "error", "-i"]).arg(&good);
    command.args(["-map", "0", "-map", "-0:s:0", "-c", "copy"]);
    run(command.arg(&less), "drop a track");
    assert!(converted.check(&less).is_err());
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn an_mp4_with_subtitles_chapters_timecode_and_cover_goes_into_both_containers() {
    let (_, ffprobe) = need_tools!();
    let directory = temp_dir("extras");
    let source = fixture("mp4-extras.mp4");
    for container in ["mkv", "mp4"] {
        let output = directory.join(format!("out.{container}"));
        let converted = convert(&source, &output);
        converted.check(&output).expect(container);
        // The fixture has two timecode tracks (FFmpeg gave the cover one too),
        // and only the one of the video is written again.
        assert_eq!(converted.plan.lost, ["parte del timecode"]);
        let codecs: Vec<String> = kinds(&output)
            .into_iter()
            .filter(|(kind, _)| *kind != StreamKind::Rebuilt)
            .map(|(_, codec)| codec)
            .collect();
        let subtitle = if container == "mkv" {
            "subrip"
        } else {
            "mov_text"
        };
        assert_eq!(codecs, ["hevc", "aac", subtitle, "mjpeg"]);
        let text = prepare_command(&ffprobe)
            .args(["-v", "error", "-show_chapters", "-show_streams"])
            .arg(&output)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&text.stdout).to_lowercase();
        assert!(text.contains("title=two"), "chapters in {container}");
        assert!(
            text.contains("timecode=01:00:00"),
            "timecode in {container}"
        );
    }
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn aac_audio_passes_the_verification() {
    need_tools!();
    let directory = temp_dir("aac");
    let output = directory.join("out.mkv");
    let mut selected = profile("fast").unwrap();
    selected.audio_mode = AudioMode::Aac;
    convert_with(&fixture("compressed-tracks.mkv"), &output, selected)
        .check(&output)
        .expect("validation");
    let _ = std::fs::remove_dir_all(&directory);
}

/// Overwrite some bytes in the middle of a file.
fn damage(path: &Path, output: &Path) {
    let mut bytes = std::fs::read(path).unwrap();
    let middle = bytes.len() / 2;
    for byte in &mut bytes[middle..middle + 2000] {
        *byte ^= 0x5a;
    }
    std::fs::write(output, bytes).unwrap();
}

/// FFmpeg ends with success after decoding errors: the messages decide.
#[test]
fn damage_is_seen_in_the_source_and_in_the_result() {
    need_tools!();
    let directory = temp_dir("damage");
    let source = fixture("mp4-extras.mp4");
    let good = directory.join("good.mp4");
    let converted = convert(&source, &good);
    assert!(source_errors(&converted.log).is_empty());

    let broken = directory.join("broken.mp4");
    damage(&good, &broken);
    assert!(converted.check(&broken).is_err());

    let broken_source = directory.join("source.mp4");
    damage(&source, &broken_source);
    let converted = convert(&broken_source, &directory.join("from-broken.mp4"));
    assert!(
        !source_errors(&converted.log).is_empty(),
        "the damage is told"
    );
    let _ = std::fs::remove_dir_all(&directory);
}

/// The place, length and name of every part of an MP4 between two places.
fn mp4_parts(bytes: &[u8], mut at: usize, end: usize) -> Vec<(usize, usize, [u8; 4])> {
    let mut parts = Vec::new();
    while at + 8 <= end {
        let length = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        assert!(length >= 8, "a small file has no other lengths");
        parts.push((at, length, bytes[at + 4..at + 8].try_into().unwrap()));
        at += length;
    }
    parts
}

/// FFmpeg writes one timecode track again: the second one is lost, also when
/// it says the same as the first.
#[test]
fn a_second_timecode_track_is_a_loss() {
    let (ffmpeg, ffprobe) = need_tools!();
    let directory = temp_dir("two-timecodes");
    let (video, _) = make_source(&ffmpeg, &directory);
    let source = directory.join("two.mp4");
    let mut command = prepare_command(&ffmpeg);
    command.args(["-v", "error", "-i"]).arg(&video);
    command.args(["-map", "0:v", "-map", "0:v", "-c", "copy"]);
    command.args(["-timecode", "01:00:00:00"]).arg(&source);
    run(&mut command, "two videos, each with its timecode");
    // Take the second video out, and leave its timecode.
    let mut bytes = std::fs::read(&source).unwrap();
    let parts = mp4_parts(&bytes, 0, bytes.len());
    let (moov, length, _) = *parts.iter().find(|part| part.2 == *b"moov").unwrap();
    let tracks = mp4_parts(&bytes, moov + 8, moov + length);
    let second = tracks.iter().filter(|part| part.2 == *b"trak").nth(1);
    let at = second.unwrap().0;
    bytes[at + 4..at + 8].copy_from_slice(b"free");
    std::fs::write(&source, bytes).unwrap();

    let timecodes = |path: &Path| {
        let streams = read_streams(path, &ffprobe, None).unwrap();
        streams.iter().filter(|stream| stream.tag == "tmcd").count()
    };
    assert_eq!(timecodes(&source), 2);
    let output = directory.join("out.mp4");
    let converted = convert(&source, &output);
    assert_eq!(timecodes(&output), 1);
    assert_eq!(
        converted.plan.lost.len(),
        1,
        "it is told, and stops a replacement"
    );
    let _ = std::fs::remove_dir_all(&directory);
}
