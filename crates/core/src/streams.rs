//! What is inside a file, stream by stream, and what a conversion does with
//! each one.
//!
//! Only the first video stream is encoded. Everything else is copied, or
//! named in the notes when the target cannot hold it: nothing is left out in
//! silence.

use crate::conversion::AudioMode;
use crate::i18n::tr_str;
use crate::media_tools::prepare_command;
use crate::scanner::{run_captured, RunError, PROBE_TIMEOUT_SECONDS};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamKind {
    Video,
    /// A picture attached to the file (a poster), not a video track.
    Cover,
    Audio,
    Subtitle,
    Attachment,
    /// The timecode and chapter tracks of an MP4. FFmpeg reads both as
    /// metadata and writes them again, so they are never mapped.
    Rebuilt,
    Data,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamInfo {
    pub index: u32,
    pub kind: StreamKind,
    pub codec: String,
    /// The four-letter tag of an MP4 track.
    pub tag: String,
    pub pixel_format: String,
    pub filename: String,
    pub mimetype: String,
    pub timecode: String,
    /// The samples of an MP4 track, when the file says it.
    pub samples: Option<u64>,
    /// Hash of the codec's private data; for an attachment, of its content.
    pub extradata_hash: String,
}

/// Read every stream of a file. `cancel` stops it, and so does a disk that
/// does not answer.
pub fn read_streams(
    path: &Path,
    ffprobe: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<StreamInfo>, String> {
    let mut command = prepare_command(ffprobe);
    command
        .args(["-v", "error", "-show_data_hash", "md5", "-show_entries"])
        .arg(
            "stream=index,codec_type,codec_name,codec_tag_string,pix_fmt,nb_frames,extradata_hash\
             :stream_disposition=attached_pic:stream_tags=filename,mimetype,timecode",
        )
        .args(["-of", "json"])
        .arg(path);
    let limit = Duration::from_secs(PROBE_TIMEOUT_SECONDS);
    let output = run_captured(command, Some(limit), cancel).map_err(|error| match error {
        RunError::Cancelled => tr_str("Lettura interrotta", "Reading stopped").to_string(),
        RunError::TimedOut => crate::tr!(
            "ffprobe non ha risposto entro {PROBE_TIMEOUT_SECONDS} secondi.",
            "ffprobe did not answer within {PROBE_TIMEOUT_SECONDS} seconds."
        ),
        RunError::Io(error) => crate::tr!(
            "Impossibile leggere gli stream: {error}",
            "Cannot read the streams: {error}"
        ),
    })?;
    if !output.success {
        let details = output.stderr.trim();
        return Err(if details.is_empty() {
            tr_str("Impossibile leggere gli stream", "Cannot read the streams").to_string()
        } else {
            details.to_string()
        });
    }
    parse_streams(&output.stdout)
}

pub fn parse_streams(json: &str) -> Result<Vec<StreamInfo>, String> {
    let value: serde_json::Value = serde_json::from_str(json).map_err(|error| error.to_string())?;
    let streams = value.get("streams").and_then(|value| value.as_array());
    Ok(streams
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(position, stream)| {
            let text = |value: Option<&serde_json::Value>| {
                value
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_string()
            };
            // Matroska writes the tag names of a copied stream in capitals.
            let tag_value = |name: &str| {
                text(
                    stream
                        .get("tags")
                        .and_then(|tags| tags.as_object())
                        .and_then(|tags| {
                            tags.iter()
                                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                                .map(|(_, value)| value)
                        }),
                )
            };
            let tag = text(stream.get("codec_tag_string"));
            let codec = text(stream.get("codec_name"));
            let cover = stream
                .pointer("/disposition/attached_pic")
                .and_then(|value| value.as_u64())
                == Some(1);
            let kind = match stream.get("codec_type").and_then(|value| value.as_str()) {
                Some("video") if cover => StreamKind::Cover,
                Some("video") => StreamKind::Video,
                Some("audio") => StreamKind::Audio,
                Some("subtitle") => StreamKind::Subtitle,
                Some("attachment") => StreamKind::Attachment,
                Some("data") if tag == "tmcd" || (tag == "text" && codec == "bin_data") => {
                    StreamKind::Rebuilt
                }
                _ => StreamKind::Data,
            };
            StreamInfo {
                index: stream
                    .get("index")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(position as u64) as u32,
                kind,
                codec,
                tag,
                pixel_format: text(stream.get("pix_fmt")),
                filename: tag_value("filename"),
                mimetype: tag_value("mimetype"),
                timecode: tag_value("timecode"),
                samples: text(stream.get("nb_frames")).parse().ok(),
                extradata_hash: text(stream.get("extradata_hash")),
            }
        })
        .collect())
}

/// What a file says about its time line.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Timeline {
    /// Where the first stream starts, in seconds.
    pub start: f64,
    /// The titles of the chapters, empty for one without.
    pub chapters: Vec<String>,
}

pub fn read_timeline(
    path: &Path,
    ffprobe: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<Timeline, String> {
    let mut command = prepare_command(ffprobe);
    command
        .args(["-v", "error", "-show_chapters", "-show_entries"])
        .args(["format=start_time:chapter_tags=title", "-of", "json"])
        .arg(path);
    let limit = Duration::from_secs(PROBE_TIMEOUT_SECONDS);
    let output = run_captured(command, Some(limit), cancel)
        .ok()
        .filter(|output| output.success);
    let value: serde_json::Value = output
        .and_then(|output| serde_json::from_str(&output.stdout).ok())
        .ok_or_else(|| {
            tr_str("Impossibile leggere i capitoli", "Cannot read the chapters").to_string()
        })?;
    let title = |chapter: &serde_json::Value| {
        let title = chapter.pointer("/tags/title").and_then(|v| v.as_str());
        title.unwrap_or_default().trim().to_string()
    };
    Ok(Timeline {
        start: value
            .pointer("/format/start_time")
            .and_then(|value| value.as_str()?.parse().ok())
            .unwrap_or(0.0),
        chapters: value["chapters"]
            .as_array()
            .map(|chapters| chapters.iter().map(title).collect())
            .unwrap_or_default(),
    })
}

/// A timecode as numbers: it is written as `01:00:00:00` or `01:00:00;0`.
pub fn timecode_numbers(text: &str) -> Vec<u32> {
    text.split([':', ';', '.'])
        .filter_map(|part| part.trim().parse().ok())
        .collect()
}

/// Audio that the MP4 muxer takes without experimental options.
const MP4_AUDIO: [&str; 10] = [
    "aac", "ac3", "eac3", "mp3", "mp2", "alac", "flac", "opus", "dts", "vorbis",
];
const MP4_VIDEO: [&str; 8] = [
    "h264",
    "hevc",
    "av1",
    "vp9",
    "mpeg4",
    "mpeg2video",
    "mpeg1video",
    "mjpeg",
];
const MP4_COVERS: [&str; 3] = ["mjpeg", "png", "bmp"];

/// The container that can hold the whole file, and why when it is not the one
/// asked for. MP4 takes no subtitles but its own, no fonts and only some
/// audio, so such a file goes into MKV. `audio` is what happens to the audio:
/// once it becomes AAC it fits everywhere.
pub fn container_for<'a>(
    requested: &'a str,
    streams: &[StreamInfo],
    audio: AudioMode,
) -> (&'a str, Option<&'static str>) {
    if requested != "mp4" {
        return (requested, None);
    }
    let main = main_video(streams).map(|stream| stream.index);
    let any = |test: &dyn Fn(&StreamInfo) -> bool| streams.iter().any(test);
    let reason = if any(&|s| s.kind == StreamKind::Subtitle && s.codec != "mov_text") {
        tr_str(
            "sottotitoli non adatti a MP4: salvato come MKV",
            "subtitles do not fit MP4: saved as MKV",
        )
    } else if audio == AudioMode::Copy
        && any(&|s| s.kind == StreamKind::Audio && !MP4_AUDIO.contains(&s.codec.as_str()))
    {
        tr_str(
            "audio non adatto a MP4: salvato come MKV",
            "audio does not fit MP4: saved as MKV",
        )
    } else if any(&|s| match s.kind {
        StreamKind::Attachment => true,
        StreamKind::Cover => !MP4_COVERS.contains(&s.codec.as_str()),
        StreamKind::Video => Some(s.index) != main && !MP4_VIDEO.contains(&s.codec.as_str()),
        _ => false,
    }) {
        tr_str(
            "allegati non adatti a MP4: salvato come MKV",
            "attachments do not fit MP4: saved as MKV",
        )
    } else {
        return (requested, None);
    };
    ("mkv", Some(reason))
}

/// The stream the application analyses and encodes.
pub fn main_video(streams: &[StreamInfo]) -> Option<&StreamInfo> {
    streams
        .iter()
        .find(|stream| stream.kind == StreamKind::Video)
}

/// What a conversion does with every stream, in the order of the output.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamPlan {
    /// The first video stream, the only one that is encoded.
    pub main: u32,
    pub other_videos: Vec<u32>,
    pub audio: Vec<u32>,
    /// The stream, and whether it becomes SubRip.
    pub subtitles: Vec<(u32, bool)>,
    pub data: Vec<u32>,
    /// Fonts and other files; only Matroska has them.
    pub attachments: Vec<u32>,
    pub covers: Vec<Cover>,
    /// MKV keeps a cover as an attached file, so it is first taken out into a
    /// file of its own.
    pub covers_as_files: bool,
    /// What the target cannot hold. An original is never replaced when this
    /// is not empty.
    pub lost: Vec<String>,
    /// Changes worth telling, although nothing is missing.
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cover {
    pub index: u32,
    pub filename: String,
    pub mimetype: String,
}

impl StreamPlan {
    pub fn new(streams: &[StreamInfo], container: &str, pixel_format: &str) -> Self {
        let mkv = container != "mp4";
        let main = main_video(streams);
        let mut plan = StreamPlan {
            main: main.map(|stream| stream.index).unwrap_or(0),
            covers_as_files: mkv,
            ..StreamPlan::default()
        };
        let mut text_converted = false;
        for stream in streams {
            match stream.kind {
                StreamKind::Video if stream.index == plan.main => {}
                StreamKind::Video => plan.other_videos.push(stream.index),
                StreamKind::Audio => plan.audio.push(stream.index),
                StreamKind::Subtitle if mkv && stream.codec == "mov_text" => {
                    text_converted = true;
                    plan.subtitles.push((stream.index, true));
                }
                StreamKind::Subtitle if mkv && stream.codec.starts_with("eia_") => {
                    plan.lost.push(crate::tr!(
                        "sottotitoli {} (traccia {})",
                        "{} subtitles (track {})",
                        stream.codec,
                        stream.index
                    ));
                }
                StreamKind::Subtitle => plan.subtitles.push((stream.index, false)),
                StreamKind::Cover => plan.covers.push(cover(stream, plan.covers.len())),
                StreamKind::Attachment => plan.attachments.push(stream.index),
                StreamKind::Rebuilt => {}
                // The telemetry of a GoPro is the one data track MP4 takes.
                StreamKind::Data if !mkv && stream.tag == "gpmd" => plan.data.push(stream.index),
                StreamKind::Data => plan.lost.push(crate::tr!(
                    "dati {} (traccia {})",
                    "{} data (track {})",
                    if stream.tag.is_empty() || stream.tag.starts_with('[') {
                        &stream.codec
                    } else {
                        &stream.tag
                    },
                    stream.index
                )),
            }
        }
        // FFmpeg writes one timecode again, that of the main video, and only
        // where it starts: a track that jumps on the way has more samples, and
        // a second track is lost even when it says the same.
        let jumps = |stream: &StreamInfo| stream.tag == "tmcd" && stream.samples != Some(1);
        let mut timecodes: Vec<Vec<u32>> = streams
            .iter()
            .filter(|stream| stream.tag == "tmcd" || Some(stream.index) == main.map(|m| m.index))
            .map(|stream| timecode_numbers(&stream.timecode))
            .filter(|numbers| !numbers.is_empty())
            .collect();
        timecodes.sort();
        timecodes.dedup();
        let tracks = streams.iter().filter(|s| s.tag == "tmcd").count();
        if tracks > 1 || timecodes.len() > 1 || streams.iter().any(jumps) {
            plan.lost
                .push(tr_str("parte del timecode", "part of the timecode").to_string());
        }
        if text_converted {
            plan.notes.push(
                tr_str(
                    "sottotitoli convertiti in SRT",
                    "subtitles converted to SRT",
                )
                .to_string(),
            );
        }
        if !plan.other_videos.is_empty() {
            plan.notes.push(
                tr_str(
                    "altre tracce video copiate senza convertirle",
                    "other video tracks copied, not converted",
                )
                .to_string(),
            );
        }
        if let Some(note) = main.and_then(|main| depth_note(&main.pixel_format, pixel_format)) {
            plan.notes.push(note.to_string());
        }
        plan
    }

    /// The streams of the source that reach the output bit by bit, in the
    /// order of the output. Attachments have no packets: they are compared
    /// apart.
    pub fn copied(&self, audio: AudioMode) -> Vec<u32> {
        let mut copied = self.other_videos.clone();
        if audio == AudioMode::Copy {
            copied.extend(&self.audio);
        }
        copied.extend(
            self.subtitles
                .iter()
                .filter(|(_, converted)| !converted)
                .map(|(index, _)| index),
        );
        copied.extend(&self.data);
        copied.extend(self.covers.iter().map(|cover| cover.index));
        copied
    }

    /// `notes` and `lost` as one line for the results.
    pub fn summary(&self) -> Vec<String> {
        let mut lines = self.notes.clone();
        if !self.lost.is_empty() {
            let lost = self.lost.join(", ");
            lines.push(crate::tr!(
                "non conservati nel nuovo file: {lost}",
                "not kept in the new file: {lost}"
            ));
        }
        lines
    }
}

fn cover(stream: &StreamInfo, position: usize) -> Cover {
    let (extension, mimetype) = match stream.codec.as_str() {
        "png" => ("png", "image/png"),
        "gif" => ("gif", "image/gif"),
        "bmp" => ("bmp", "image/bmp"),
        _ => ("jpg", "image/jpeg"),
    };
    let name = match position {
        0 => format!("cover.{extension}"),
        _ => format!("cover{}.{extension}", position + 1),
    };
    let or = |value: &str, fallback: String| {
        if value.is_empty() {
            fallback
        } else {
            value.to_string()
        }
    };
    Cover {
        index: stream.index,
        filename: or(&stream.filename, name),
        mimetype: or(&stream.mimetype, mimetype.to_string()),
    }
}

/// What the encoder's pixel format takes away from the source, if anything.
fn depth_note(source: &str, target: &str) -> Option<&'static str> {
    let deep = |format: &str| {
        ["10", "12", "14", "16"]
            .iter()
            .any(|bits| format.contains(&format!("p{bits}")))
    };
    let chroma = |format: &str| {
        format.contains("422") || format.contains("444") || format.starts_with("gbr")
    };
    let less_depth = deep(source) && !deep(target);
    let less_chroma = chroma(source) && !chroma(target);
    match (less_depth, less_chroma) {
        (true, true) => Some(tr_str(
            "colore ridotto a 8 bit e 4:2:0",
            "colour reduced to 8 bits and 4:2:0",
        )),
        (true, false) => Some(tr_str(
            "colore ridotto da 10 a 8 bit",
            "colour reduced from 10 to 8 bits",
        )),
        (false, true) => Some(tr_str("colore ridotto a 4:2:0", "colour reduced to 4:2:0")),
        (false, false) => None,
    }
}

/// The command that writes the covers of `plan` into `files`, as they are.
pub fn cover_args(source: &Path, plan: &StreamPlan, files: &[PathBuf]) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-n", "-v", "error", "-nostdin", "-i"]
        .map(OsString::from)
        .to_vec();
    args.push(source.into());
    for (cover, file) in plan.covers.iter().zip(files) {
        args.push("-map".into());
        args.push(format!("0:{}", cover.index).into());
        args.extend(["-c", "copy", "-f", "data"].map(OsString::from));
        args.push(file.into());
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(index: u32, kind: StreamKind, codec: &str) -> StreamInfo {
        StreamInfo {
            index,
            kind,
            codec: codec.into(),
            tag: String::new(),
            pixel_format: String::new(),
            filename: String::new(),
            mimetype: String::new(),
            timecode: String::new(),
            samples: None,
            extradata_hash: String::new(),
        }
    }

    #[test]
    fn streams_are_read_from_ffprobe_json() {
        let json = r#"{"streams":[
            {"index":0,"codec_name":"h264","codec_type":"video","codec_tag_string":"avc1","pix_fmt":"yuv420p","disposition":{"attached_pic":0}},
            {"index":1,"codec_name":"mov_text","codec_type":"subtitle","codec_tag_string":"tx3g"},
            {"index":2,"codec_name":"bin_data","codec_type":"data","codec_tag_string":"text"},
            {"index":3,"codec_type":"data","codec_tag_string":"tmcd","nb_frames":"1"},
            {"index":4,"codec_name":"bin_data","codec_type":"data","codec_tag_string":"gpmd"},
            {"index":5,"codec_name":"png","codec_type":"video","disposition":{"attached_pic":1},"tags":{"FILENAME":"poster.png"}}
        ]}"#;
        let streams = parse_streams(json).unwrap();
        let kinds: Vec<_> = streams.iter().map(|stream| stream.kind).collect();
        assert_eq!(
            kinds,
            [
                StreamKind::Video,
                StreamKind::Subtitle,
                StreamKind::Rebuilt,
                StreamKind::Rebuilt,
                StreamKind::Data,
                StreamKind::Cover
            ]
        );
        assert_eq!(streams[5].filename, "poster.png");
        assert!(parse_streams("{}").unwrap().is_empty());
        assert!(parse_streams("not json").is_err());

        let mkv = StreamPlan::new(&streams, "mkv", "yuv420p10le");
        assert_eq!(mkv.subtitles, [(1, true)]);
        assert_eq!(mkv.lost.len(), 1, "MKV has no telemetry track");
        assert_eq!(mkv.covers[0].mimetype, "image/png");
        assert_eq!(mkv.copied(AudioMode::Copy), [5]);
        let mp4 = StreamPlan::new(&streams, "mp4", "yuv420p10le");
        assert!(mp4.lost.is_empty());
        assert_eq!(mp4.copied(AudioMode::Copy), [1, 4, 5]);
        // A timecode that jumps on the way: only its start is written again.
        let jumping = json.replace(r#""nb_frames":"1""#, r#""nb_frames":"2""#);
        let plan = StreamPlan::new(&parse_streams(&jumping).unwrap(), "mp4", "yuv420p10le");
        assert_eq!(plan.lost.len(), 1);
        // Two tracks that say the same: FFmpeg writes one.
        let track = r#"{"index":3,"codec_type":"data","codec_tag_string":"tmcd","nb_frames":"1","tags":{"timecode":"01:00:00:00"}}"#;
        let with = |tracks: &str| {
            let json = format!(r#"{{"streams":[{{"index":0,"codec_type":"video"}},{tracks}]}}"#);
            StreamPlan::new(&parse_streams(&json).unwrap(), "mp4", "yuv420p").lost
        };
        assert!(with(track).is_empty());
        assert_eq!(with(&format!("{track},{track}")).len(), 1);
    }

    #[test]
    fn mp4_gives_way_to_mkv_when_it_cannot_hold_a_stream() {
        let video = stream(0, StreamKind::Video, "h264");
        let with = |extra: StreamInfo, audio| {
            container_for("mp4", &[video.clone(), extra], audio)
                .0
                .to_string()
        };
        let copy = AudioMode::Copy;
        assert_eq!(with(stream(1, StreamKind::Audio, "aac"), copy), "mp4");
        assert_eq!(with(stream(1, StreamKind::Audio, "truehd"), copy), "mkv");
        assert_eq!(
            with(stream(1, StreamKind::Audio, "truehd"), AudioMode::Aac),
            "mp4"
        );
        assert_eq!(with(stream(1, StreamKind::Subtitle, "ass"), copy), "mkv");
        assert_eq!(
            with(stream(1, StreamKind::Subtitle, "mov_text"), copy),
            "mp4"
        );
        assert_eq!(with(stream(1, StreamKind::Attachment, "ttf"), copy), "mkv");
        assert_eq!(with(stream(1, StreamKind::Cover, "png"), copy), "mp4");
        let plain = container_for("mkv", &[video], copy);
        assert_eq!(plain, ("mkv", None));
    }

    #[test]
    fn a_loss_of_depth_or_chroma_is_told() {
        assert!(depth_note("yuv420p10le", "yuv420p").is_some());
        assert!(depth_note("yuv422p10le", "yuv420p10le").is_some());
        assert!(depth_note("yuv420p10le", "yuv420p10le").is_none());
        assert!(depth_note("yuv420p", "yuv420p").is_none());
        assert!(depth_note("", "yuv420p").is_none());
    }

    #[test]
    fn only_the_first_video_is_encoded() {
        let streams = [
            stream(0, StreamKind::Cover, "mjpeg"),
            stream(1, StreamKind::Video, "h264"),
            stream(2, StreamKind::Video, "hevc"),
        ];
        let plan = StreamPlan::new(&streams, "mkv", "yuv420p");
        assert_eq!((plan.main, plan.other_videos.as_slice()), (1, &[2][..]));
        assert_eq!(plan.copied(AudioMode::Aac), [2, 0]);
        assert_eq!(plan.notes.len(), 1);
    }
}
