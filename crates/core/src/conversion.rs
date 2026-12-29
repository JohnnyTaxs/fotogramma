//! Safe H.265 conversion profiles, output allocation and command generation.

use crate::i18n::tr_str;
use crate::identity::{link_or_move, name_too_long, name_too_long_error, MoveError, DISK};
use crate::streams::StreamPlan;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioMode {
    Copy,
    Aac,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConversionProfile {
    pub key: String,
    pub label: String,
    pub description: String,
    pub crf: u8,
    pub preset: String,
    pub pixel_format: String,
    pub tune: Option<String>,
    pub aq_mode: Option<u8>,
    pub audio_mode: AudioMode,
    pub audio_bitrate: u32,
}

impl ConversionProfile {
    fn new(
        key: &str,
        label: &str,
        description: &str,
        crf: u8,
        preset: &str,
        pixel_format: &str,
    ) -> Self {
        Self {
            key: key.to_string(),
            label: label.to_string(),
            description: description.to_string(),
            crf,
            preset: preset.to_string(),
            pixel_format: pixel_format.to_string(),
            tune: None,
            aq_mode: None,
            audio_mode: AudioMode::Copy,
            audio_bitrate: 160,
        }
    }
}

pub const PRESETS: [&str; 9] = [
    "ultrafast",
    "superfast",
    "veryfast",
    "faster",
    "fast",
    "medium",
    "slow",
    "slower",
    "veryslow",
];

/// What a video is, as far as the encoder settings go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    /// Animation: flat areas and sharp lines, where `-tune animation` helps.
    Anime,
    /// Live action (films and series): x265's own defaults are tuned for it.
    Live,
}

impl MediaKind {
    /// The x265 tune for this kind. x265 has no "film" tune, so live action
    /// uses none.
    pub fn tune(self) -> Option<&'static str> {
        match self {
            MediaKind::Anime => Some("animation"),
            MediaKind::Live => None,
        }
    }

    /// `anime`, `live`, anything else (`auto`) → `None`.
    pub fn from_setting(value: &str) -> Option<MediaKind> {
        match value {
            "anime" => Some(MediaKind::Anime),
            "live" => Some(MediaKind::Live),
            _ => None,
        }
    }
}

const ANIME_WORDS: [&str; 6] = [
    "anime",
    "animes",
    "animazione",
    "animation",
    "cartoni",
    "cartoon",
];
const LIVE_WORDS: [&str; 13] = [
    "film",
    "films",
    "movie",
    "movies",
    "serie",
    "series",
    "tv",
    "telefilm",
    "show",
    "shows",
    "documentari",
    "documentary",
    "documentaries",
];

/// Guess the kind from the folders above a file. Any folder that names anime
/// makes it anime (so `Anime/Frieren The Movie/` stays anime even though the
/// title says "movie"); otherwise a folder that names films or series makes it
/// live action. The file name is ignored: both worlds use `S01E02`.
pub fn detect_kind(path: &Path) -> Option<MediaKind> {
    let mut live = false;
    for folder in path.parent()?.ancestors() {
        let Some(name) = folder.file_name() else {
            continue;
        };
        let name = name.to_string_lossy().to_lowercase();
        for token in name
            .split(|c: char| !c.is_alphanumeric())
            .filter(|token| !token.is_empty())
        {
            if ANIME_WORDS.contains(&token) {
                return Some(MediaKind::Anime);
            }
            live |= LIVE_WORDS.contains(&token);
        }
    }
    live.then_some(MediaKind::Live)
}

/// The kind of a whole selection: the kinds found must agree. Videos with no
/// hint are ignored; a mixed selection gives `None`.
pub fn detect_selection<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Option<MediaKind> {
    let mut found = None;
    for path in paths {
        match (found, detect_kind(path)) {
            (_, None) => {}
            (None, Some(kind)) => found = Some(kind),
            (Some(a), Some(b)) if a == b => {}
            _ => return None,
        }
    }
    found
}

/// HDR needs more than 8 bits, so an 8-bit preset is raised to 10 bits for an
/// HDR source: the HDR tags and mastering data are kept by FFmpeg, but not
/// meaningfully in 8 bits.
pub fn profile_for_video(profile: &ConversionProfile, hdr: bool) -> ConversionProfile {
    let mut profile = profile.clone();
    if hdr && profile.pixel_format == "yuv420p" {
        profile.pixel_format = "yuv420p10le".to_string();
    }
    profile
}

pub fn builtin_profiles() -> Vec<ConversionProfile> {
    let mut maximum = ConversionProfile::new(
        "max_quality",
        tr_str("Massima qualità e compressione", "Maximum quality and compression"),
        tr_str(
            "La massima cura del dettaglio (CRF 20, preset veryslow, AQ mode 3, 10 bit). Non dà un file più piccolo di Alta qualità: con lo stesso CRF il preset veryslow conserva più dettaglio e grana, e il file può venire più grande. È molto lento, indicativamente il triplo di Alta qualità: un film lungo può richiedere ore.",
            "The most care for detail (CRF 20, veryslow preset, AQ mode 3, 10-bit). It does not make a smaller file than High quality: at the same CRF the veryslow preset keeps more detail and grain, and the file can come out larger. It is very slow, roughly three times High quality: a long film can take hours.",
        ),
        20,
        "veryslow",
        "yuv420p10le",
    );
    maximum.aq_mode = Some(3);

    let mut high = ConversionProfile::new(
        "high_quality",
        tr_str("Alta qualità · consigliato per l'archivio", "High quality · recommended for the archive"),
        tr_str(
            "Qualità quasi identica alla massima in molto meno tempo (CRF 20, preset slow, AQ mode 3, 10 bit). È il compromesso giusto per un archivio.",
            "Quality almost identical to Maximum in much less time (CRF 20, slow preset, AQ mode 3, 10-bit). The right compromise for an archive.",
        ),
        20,
        "slow",
        "yuv420p10le",
    );
    high.aq_mode = Some(3);

    vec![
        maximum,
        high,
        ConversionProfile::new(
            "balanced",
            tr_str("Intermedio · buona qualità", "Intermediate · good quality"),
            tr_str(
                "Buon equilibrio tra qualità, spazio e tempo (CRF 22, preset medium, 10 bit): file più piccolo di Alta qualità, con un po' meno qualità.",
                "A good balance of quality, size and time (CRF 22, medium preset, 10-bit): a smaller file than High quality, with a little less quality.",
            ),
            22,
            "medium",
            "yuv420p10le",
        ),
        ConversionProfile::new(
            "fast",
            tr_str("Veloce · transcode rapido", "Fast · quick transcode"),
            tr_str(
                "Massima velocità (CRF 26, preset ultrafast, 8 bit): molto più rapido, ma la qualità è più bassa e il file si comprime poco.",
                "Maximum speed (CRF 26, ultrafast preset, 8-bit): much faster, but quality is lower and the file is compressed less.",
            ),
            26,
            "ultrafast",
            "yuv420p",
        ),
    ]
}

pub fn profile(key: &str) -> Option<ConversionProfile> {
    builtin_profiles().into_iter().find(|item| item.key == key)
}

#[allow(clippy::too_many_arguments)]
pub fn custom_profile(
    crf: u8,
    preset: &str,
    pixel_format: &str,
    tune: Option<&str>,
    aq_mode: Option<u8>,
    audio_mode: AudioMode,
    audio_bitrate: u32,
) -> ConversionProfile {
    ConversionProfile {
        key: "custom".to_string(),
        label: tr_str("Personalizzato", "Custom").to_string(),
        description: tr_str(
            "Impostazioni scelte manualmente.",
            "Settings chosen manually.",
        )
        .to_string(),
        crf,
        preset: preset.to_string(),
        pixel_format: pixel_format.to_string(),
        tune: tune
            .map(|value| value.to_string())
            .filter(|value| !value.is_empty()),
        aq_mode,
        audio_mode,
        audio_bitrate,
    }
}

/// The conversion command. Every stream of `plan` is mapped by name: the
/// first video is encoded, the rest is copied. `covers` are the files written
/// by [`crate::streams::cover_args`], empty when the target is an MP4.
pub fn build_ffmpeg_args(
    profile: &ConversionProfile,
    source: &Path,
    destination: &Path,
    plan: &StreamPlan,
    covers: &[PathBuf],
) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    let add = |args: &mut Vec<OsString>, values: &[&str]| {
        args.extend(values.iter().map(OsString::from));
    };
    add(
        &mut args,
        &["-n", "-hide_banner", "-loglevel", "error", "-nostats", "-i"],
    );
    args.push(source.into());
    for cover in covers {
        args.push("-attach".into());
        args.push(cover.into());
    }
    let direct_covers = plan.covers.iter().filter(|_| !plan.covers_as_files);
    let subtitles = plan.subtitles.iter().map(|(index, _)| index);
    for index in std::iter::once(&plan.main)
        .chain(&plan.other_videos)
        .chain(&plan.audio)
        .chain(subtitles)
        .chain(&plan.data)
        .chain(&plan.attachments)
        .chain(direct_covers.map(|cover| &cover.index))
    {
        add(&mut args, &["-map", &format!("0:{index}")]);
    }
    add(&mut args, &["-c", "copy", "-c:v:0", "libx265"]);
    // Every frame, at its own time. On its own FFmpeg works in steps of the
    // average frame rate, and drops what falls in between when the rate varies.
    add(
        &mut args,
        &[
            "-fps_mode:v:0",
            "passthrough",
            "-enc_time_base:v:0",
            "demux",
        ],
    );
    add(&mut args, &["-preset:v:0", &profile.preset]);
    add(&mut args, &["-crf:v:0", &profile.crf.to_string()]);
    add(&mut args, &["-pix_fmt:v:0", &profile.pixel_format]);
    if let Some(tune) = profile.tune.as_deref().filter(|value| !value.is_empty()) {
        add(&mut args, &["-tune:v:0", tune]);
    }
    if let Some(aq_mode) = profile.aq_mode {
        add(
            &mut args,
            &["-x265-params:v:0", &format!("aq-mode={aq_mode}")],
        );
    }
    if profile.audio_mode == AudioMode::Aac {
        add(
            &mut args,
            &[
                "-c:a",
                "aac",
                "-b:a",
                &format!("{}k", profile.audio_bitrate),
            ],
        );
    }
    for (position, (_, converted)) in plan.subtitles.iter().enumerate() {
        if *converted {
            add(&mut args, &[&format!("-c:s:{position}"), "subrip"]);
        }
    }
    add(&mut args, &["-map_metadata", "0", "-map_chapters", "0"]);
    for (position, cover) in plan.covers.iter().take(covers.len()).enumerate() {
        let option = format!("-metadata:s:t:{}", plan.attachments.len() + position);
        add(
            &mut args,
            &[&option, &format!("filename={}", cover.filename)],
        );
        add(
            &mut args,
            &[&option, &format!("mimetype={}", cover.mimetype)],
        );
    }
    if extension_of(destination) == "mp4" {
        // `hev1` is what FFmpeg writes by default; QuickTime and Safari only
        // play HEVC in MP4 when it is tagged `hvc1`.
        add(&mut args, &["-tag:v:0", "hvc1", "-movflags", "+faststart"]);
    }
    add(&mut args, &["-progress", "pipe:1"]);
    args.push(destination.into());
    args
}

fn extension_of(path: &Path) -> String {
    path.extension()
        .map(|value| value.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// Where a conversion of `source` puts its result: the folder chosen in the
/// settings, or a `Fotogramma-H265` folder next to the original.
pub fn output_dir_for(source: &Path, configured: &Path) -> PathBuf {
    let configured = configured
        .to_str()
        .map(|text| Path::new(text.trim()))
        .unwrap_or(configured);
    if configured.as_os_str().is_empty() {
        source
            .parent()
            .unwrap_or(Path::new(""))
            .join("Fotogramma-H265")
    } else {
        configured.to_path_buf()
    }
}

/// What earlier conversions made from `sources`, with the output folder of the
/// settings: each original with its result. See [`EarlierResults::look_for`].
pub fn earlier_results<'a>(
    sources: impl Iterator<Item = &'a Path>,
    configured: &Path,
) -> Vec<(PathBuf, PathBuf)> {
    let mut earlier = EarlierResults::default();
    let mut originals: HashMap<PathBuf, Vec<(&Path, PathBuf, bool)>> = HashMap::new();
    for source in sources {
        if let Some((result, twin)) = earlier.look_for(source, &output_dir_for(source, configured))
        {
            // As the disk writes it: `Film.h265.mkv` can be `film.h265.mkv`.
            let file = result.canonicalize().unwrap_or_else(|_| result.clone());
            let claims = originals.entry(file).or_default();
            claims.push((source, result, twin));
        }
    }
    // With one folder for everything, `a/film.mp4` and `b/film.mp4` can point
    // to one result. It has one original, and nobody can say which.
    let found = originals
        .into_values()
        .filter_map(|mut claims| match claims.pop() {
            Some((source, result, false)) if claims.is_empty() => {
                Some((source.to_path_buf(), result))
            }
            _ => None,
        });
    found.collect()
}

/// Finds what earlier conversions made. It keeps the names of the folders it
/// had to look into, so one is made for a whole scan: a folder is listed once,
/// not once for every video in it.
#[derive(Default)]
struct EarlierResults {
    /// The names of the videos of each folder, by their lowercase stem.
    folders: HashMap<PathBuf, HashMap<String, Vec<OsString>>>,
}

/// Whether two files can have one date. FAT keeps it in steps of two seconds.
fn same_date(one: Option<SystemTime>, other: Option<SystemTime>) -> bool {
    match (one, other) {
        (Some(a), Some(b)) => a
            .duration_since(b)
            .or_else(|_| b.duration_since(a))
            .is_ok_and(|gap| gap <= Duration::from_secs(2)),
        _ => false,
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

impl EarlierResults {
    /// The file an earlier conversion made from `source`, if it is still in
    /// `output_dir`. The name is not enough: two shows can both have an
    /// `S01E01`, a folder can hold `film.mp4` and `film.mkv`, and the original
    /// can be a newer edition by now. The date has to match too: a converted
    /// file always gets the one of its original.
    ///
    /// Also says whether another video of the folder could have made it.
    fn look_for(&mut self, source: &Path, output_dir: &Path) -> Option<(PathBuf, bool)> {
        let source_time = modified(source);
        let result = ["mkv", "mp4"].iter().find_map(|extension| {
            (0..)
                .map(|counter| output_name(source, output_dir, counter, extension))
                .take_while(|candidate| candidate.is_file())
                .find(|candidate| {
                    std::fs::metadata(candidate).is_ok_and(|data| data.len() > 0)
                        && same_date(source_time, modified(candidate))
                })
        })?;
        // `film.mp4` and `film.mkv` with one date: whose result is it? Nobody
        // can say, and calling an original converted when it is not is the
        // worse error.
        let result_time = modified(&result);
        let twin = self.siblings(source).iter().any(|other| {
            let time = modified(other);
            same_date(time, source_time) || same_date(time, result_time)
        });
        Some((result, twin))
    }

    /// The other videos of the folder that would give their result the same
    /// name: only the extension differs, or how it is written.
    fn siblings(&mut self, source: &Path) -> Vec<PathBuf> {
        let (Some(folder), Some(own)) = (source.parent(), source.file_name()) else {
            return Vec::new();
        };
        let stem = |name: &OsStr| Path::new(name).file_stem().map(lowercase);
        let names = self.folders.entry(folder.to_path_buf()).or_insert_with(|| {
            let mut names: HashMap<String, Vec<OsString>> = HashMap::new();
            let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
            for name in entries.map(|entry| entry.file_name()) {
                let extension = extension_of(Path::new(&name));
                if crate::scanner::VIDEO_EXTENSIONS.contains(&extension.as_str()) {
                    let stem = stem(&name).unwrap_or_default();
                    names.entry(stem).or_default().push(name);
                }
            }
            names
        });
        let names = stem(own).and_then(|stem| names.get(&stem));
        let names = names.map(Vec::as_slice).unwrap_or_default();
        // An imported list can write the name in another way than the disk,
        // where capitals do not count: that entry is the source too.
        let listed = names.iter().any(|name| name == own);
        let is_source =
            |name: &OsStr| name == own || (!listed && lowercase(name) == lowercase(own));
        names
            .iter()
            .filter(|name| !is_source(name))
            .map(|name| folder.join(name))
            .filter(|path| path.is_file())
            .collect()
    }
}

fn lowercase(name: &OsStr) -> String {
    name.to_string_lossy().to_lowercase()
}

/// [`EarlierResults::find`] for a single file.
pub fn existing_output(source: &Path, output_dir: &Path) -> Option<PathBuf> {
    let found = EarlierResults::default().look_for(source, output_dir);
    found.and_then(|(result, twin)| (!twin).then_some(result))
}

/// `name.h265.mkv`, then `name (1).h265.mkv` and so on. The name is kept as
/// the system gives it, also when it is not valid Unicode.
fn output_name(source: &Path, folder: &Path, counter: usize, extension: &str) -> PathBuf {
    let mut name = source
        .file_stem()
        .unwrap_or(OsStr::new("video"))
        .to_os_string();
    if counter > 0 {
        name.push(format!(" ({counter})"));
    }
    name.push(format!(".h265.{extension}"));
    folder.join(name)
}

/// Never overwrite: choose `name.h265.<container>` and add a counter on collisions.
pub fn allocate_output_path(
    source: &Path,
    destination_dir: &Path,
    container: &str,
) -> Result<PathBuf, String> {
    if container != "mkv" && container != "mp4" {
        return Err(tr_str("Contenitore non supportato", "Unsupported container").to_string());
    }
    let free = (0..)
        .map(|counter| output_name(source, destination_dir, counter, container))
        .find(|candidate| !taken(candidate))
        .expect("a free name");
    // Said before the conversion, not when hours of work get their name.
    if name_too_long(&free) {
        return Err(name_too_long_error(source));
    }
    Ok(free)
}

/// Whether a name is in use, also by a link that leads nowhere.
fn taken(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// Whether the application can put a conversion in the place of this file.
pub fn can_replace(source: &Path) -> bool {
    matches!(extension_of(source).as_str(), "mkv" | "mp4")
}

/// A temporary name in `folder` for a conversion that is still running. It
/// gets its final name only once it is complete, so a file left by a crash is
/// never taken for a result.
///
/// The name belongs to this conversion alone: another copy of the application,
/// also on another computer that shares the folder, must neither write to it
/// nor delete it.
pub fn allocate_partial_path(source: &Path, folder: &Path, container: &str) -> PathBuf {
    (0u32..)
        .map(|counter| {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64;
            let id = format!("-{:x}{now:x}{counter:x}", std::process::id());
            partial_name(source, folder, container, &id)
        })
        .find(|candidate| !taken(candidate))
        .expect("a free name")
}

/// The temporary name; the preview shows it without `id`, what makes it
/// unique. Only the start of the original's name is in it, to recognise a
/// leftover: the whole of a long one would not fit in the 255 bytes that file
/// systems allow.
pub fn partial_name(source: &Path, folder: &Path, container: &str, id: &str) -> PathBuf {
    let stem = source.file_stem().unwrap_or(OsStr::new("video"));
    let start: String = stem.to_string_lossy().chars().take(40).collect();
    let mark = crate::scanner::PARTIAL_MARK;
    folder.join(format!("{}{mark}{id}.{container}", start.trim_end()))
}

/// Give a finished conversion its final name, without ever overwriting. After
/// [`MoveError::Unclear`] `partial` must be kept.
pub fn finish_output(
    partial: &Path,
    source: &Path,
    folder: &Path,
    container: &str,
) -> Result<PathBuf, MoveError> {
    let mut tries = 0;
    loop {
        let destination =
            allocate_output_path(source, folder, container).map_err(std::io::Error::other)?;
        match link_or_move(&DISK, partial, &destination) {
            Ok(()) => {
                let _ = std::fs::remove_file(partial);
                return Ok(destination);
            }
            // Taken a moment ago: the next free name.
            Err(MoveError::Failed(error))
                if error.kind() == std::io::ErrorKind::AlreadyExists && tries < 100 =>
            {
                tries += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

/// How much of the way a conversion has to be before its size says anything.
pub const EARLY_STOP_FROM: f64 = 0.10;

/// Whether a conversion at `fraction` (0..1) of the video, with `current`
/// bytes written, is heading for a file that will not save at least
/// `min_saving_percent` of the `original`. Returns the projected size.
/// CRF output varies from scene to scene, so a margin of 10% is allowed
/// before it speaks, and nothing is judged in the first 10%.
pub fn heading_for_too_big(
    original: u64,
    current: u64,
    fraction: f64,
    min_saving_percent: u8,
) -> Option<u64> {
    if fraction < EARLY_STOP_FROM || original == 0 || current == 0 {
        return None;
    }
    let projected = current as f64 / fraction.min(1.0);
    let limit = original as f64 * (100.0 - f64::from(min_saving_percent)) / 100.0;
    (projected > limit * 1.10).then_some(projected.round() as u64)
}

/// A quality suggestion for the files about to be converted, from how much
/// they are already compressed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recommendation {
    pub crf: u8,
    pub text: String,
}

/// Codecs much less efficient than H.265: they shrink a lot at any quality.
fn is_old_codec(codec: &str) -> bool {
    matches!(
        codec,
        "mpeg1video"
            | "mpeg2video"
            | "mpeg4"
            | "msmpeg4v1"
            | "msmpeg4v2"
            | "msmpeg4v3"
            | "h263"
            | "vc1"
            | "wmv1"
            | "wmv2"
            | "wmv3"
            | "mjpeg"
            | "rv40"
            | "theora"
    )
}

/// `None` when nothing is known about the bitrate. The measure is the
/// average bits per pixel per second, so it needs no frame rate.
pub fn recommend_quality(videos: &[crate::scanner::VideoInfo]) -> Option<Recommendation> {
    let mut measures = Vec::new();
    let mut old = 0;
    for video in videos {
        let (Some(size), Some(duration), Some(width), Some(height)) =
            (video.size, video.duration, video.width, video.height)
        else {
            continue;
        };
        if duration <= 0.0 || width == 0 || height == 0 {
            continue;
        }
        if video.codec.as_deref().is_some_and(is_old_codec) {
            old += 1;
        }
        measures.push(size as f64 * 8.0 / duration / (f64::from(width) * f64::from(height)));
    }
    if measures.is_empty() {
        return None;
    }
    let average = measures.iter().sum::<f64>() / measures.len() as f64;
    let all_old = old == measures.len();
    let (crf, text) = if all_old {
        (
            22,
            tr_str(
                "Codec datato (MPEG-2, MPEG-4, WMV…): x265 comprime molto meglio, anche a qualità alta. CRF 22 con preset slow dovrebbe far risparmiare parecchio.",
                "An old codec (MPEG-2, MPEG-4, WMV…): x265 compresses much better, even at high quality. CRF 22 with the slow preset should save a lot.",
            )
            .to_string(),
        )
    } else if average < 1.5 {
        (
            26,
            tr_str(
                "Già molto compresso (bitrate basso per la risoluzione): c'è poco da guadagnare. Con CRF 26 il file potrebbe ridursi di poco; a un CRF più basso diventerebbe più grande dell'originale. Valuta di lasciarlo com'è.",
                "Already heavily compressed (low bitrate for the resolution): there is little to gain. At CRF 26 the file may shrink only a little; at a lower CRF it would grow beyond the original. Consider leaving it as it is.",
            )
            .to_string(),
        )
    } else if average < 2.6 {
        (
            24,
            tr_str(
                "Già ben compresso: un CRF basso (20-22) darebbe un file più grande dell'originale. Con CRF 24 e preset slow il risparmio è ragionevole.",
                "Already well compressed: a low CRF (20-22) would make a file larger than the original. At CRF 24 with the slow preset the saving is reasonable.",
            )
            .to_string(),
        )
    } else if average < 4.0 {
        (
            22,
            tr_str(
                "Bitrate nella media: CRF 22 (profilo Intermedio, o Alta qualità con preset slow) è un buon equilibrio.",
                "An average bitrate: CRF 22 (the Intermediate profile, or High quality with the slow preset) is a good balance.",
            )
            .to_string(),
        )
    } else {
        (
            20,
            tr_str(
                "Bitrate alto, con molto da guadagnare: puoi usare Alta qualità (CRF 20, preset slow) e mantenere i dettagli.",
                "A high bitrate with a lot to gain: you can use High quality (CRF 20, slow preset) and keep the detail.",
            )
            .to_string(),
        )
    };
    Some(Recommendation { crf, text })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streams::{parse_streams, StreamPlan};

    /// The arguments as text, for a file with one video and one audio track.
    fn build(profile: &ConversionProfile, source: &Path, destination: &Path) -> Vec<String> {
        let json = r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264"},
            {"index":1,"codec_type":"audio","codec_name":"aac"}]}"#;
        let container = extension_of(destination);
        let plan = StreamPlan::new(&parse_streams(json).unwrap(), &container, "yuv420p");
        super::build_ffmpeg_args(profile, source, destination, &plan, &[])
            .into_iter()
            .map(|value| value.into_string().unwrap())
            .collect()
    }

    #[test]
    fn balanced_profile_matches_the_python_defaults() {
        let balanced = profile("balanced").expect("balanced profile");
        assert_eq!(balanced.crf, 22);
        assert_eq!(balanced.preset, "medium");
        assert_eq!(balanced.pixel_format, "yuv420p10le");
        assert_eq!(balanced.audio_mode, AudioMode::Copy);
    }

    #[test]
    fn maximum_quality_uses_aq_mode_three() {
        let high = profile("high_quality").unwrap();
        assert_eq!((high.crf, high.preset.as_str()), (20, "slow"));
        assert_eq!(high.aq_mode, Some(3));
        assert_eq!(high.pixel_format, "yuv420p10le");
        let maximum = profile("max_quality").unwrap();
        assert_eq!(maximum.aq_mode, Some(3));
        assert_eq!(maximum.preset, "veryslow");
    }

    #[test]
    fn ffmpeg_arguments_never_overwrite_and_keep_every_stream() {
        let balanced = profile("balanced").unwrap();
        let args = build(
            &balanced,
            Path::new("/videos/one.mp4"),
            Path::new("/videos/one.h265.mkv"),
        );
        assert!(args.contains(&"-n".to_string()));
        assert!(
            args.windows(2).any(|pair| pair == ["-map", "0:0"])
                && args.windows(2).any(|pair| pair == ["-map", "0:1"])
        );
        assert!(args.windows(2).any(|pair| pair == ["-c:v:0", "libx265"]));
        assert!(args.windows(2).any(|pair| pair == ["-c", "copy"]));
        assert!(args.windows(2).any(|pair| pair == ["-progress", "pipe:1"]));
        assert!(!args.contains(&"-y".to_string()));
        assert_eq!(args.last().unwrap(), "/videos/one.h265.mkv");
    }

    #[test]
    fn maximum_quality_adds_x265_parameters() {
        let maximum = profile("max_quality").unwrap();
        let args = build(
            &maximum,
            Path::new("/videos/one.mkv"),
            Path::new("/videos/one.h265.mkv"),
        );
        assert!(args
            .windows(2)
            .any(|pair| pair == ["-x265-params:v:0", "aq-mode=3"]));
    }

    #[test]
    fn mp4_destination_adds_faststart() {
        let fast = profile("fast").unwrap();
        let args = build(
            &fast,
            Path::new("/videos/one.mov"),
            Path::new("/videos/one.h265.MP4"),
        );
        assert!(args
            .windows(2)
            .any(|pair| pair == ["-movflags", "+faststart"]));
        assert!(
            args.windows(2).any(|pair| pair == ["-tag:v:0", "hvc1"]),
            "MP4 output is tagged hvc1 so Apple players open it"
        );
    }

    #[test]
    fn output_allocation_adds_a_counter() {
        let directory = std::env::temp_dir().join(format!("foto-alloc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let source = directory.join("Tramonto.mkv");
        std::fs::write(&source, b"x").unwrap();
        let first = allocate_output_path(&source, &directory, "mkv").unwrap();
        assert!(first.ends_with("Tramonto.h265.mkv"));
        std::fs::write(&first, b"x").unwrap();
        let second = allocate_output_path(&source, &directory, "mkv").unwrap();
        assert!(second.ends_with("Tramonto (1).h265.mkv"));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_that_leads_nowhere_keeps_its_name() {
        let directory = std::env::temp_dir().join(format!("foto-dangling-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let link = directory.join("one.h265.mkv");
        std::os::unix::fs::symlink(directory.join("nowhere"), &link).unwrap();
        let partial = directory.join("partial");
        std::fs::write(&partial, b"x").unwrap();
        let done = finish_output(&partial, Path::new("/one.mkv"), &directory, "mkv").unwrap();
        assert!(done.ends_with("one (1).h265.mkv") && done.is_file());
        assert!(link.is_symlink() && !partial.exists());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_partial_name_never_looks_like_a_result() {
        let source = Path::new("/videos/Tramonto.mkv");
        let partial = allocate_partial_path(source, Path::new("/out"), "mp4");
        let text = partial.to_string_lossy().into_owned();
        assert!(text.contains("Tramonto.h265.partial-") && text.ends_with(".mp4"));
        let long = PathBuf::from("/videos").join("è".repeat(125) + ".mkv");
        let name = allocate_partial_path(&long, Path::new("/out"), "mkv");
        assert!(name.file_name().unwrap().len() < 200);
        let other = allocate_partial_path(source, Path::new("/out"), "mp4");
        assert_ne!(partial, other, "two conversions never share a name");
        assert!(can_replace(source) && can_replace(Path::new("/a.MP4")));
        assert!(!can_replace(Path::new("/videos/one.webm")));
    }

    #[test]
    fn covers_go_into_mkv_as_attached_files() {
        let json = r#"{"streams":[
            {"index":0,"codec_type":"video","codec_name":"h264"},
            {"index":1,"codec_type":"subtitle","codec_name":"ass"},
            {"index":2,"codec_type":"subtitle","codec_name":"mov_text"},
            {"index":3,"codec_type":"attachment","codec_name":"ttf"},
            {"index":4,"codec_type":"video","codec_name":"png","disposition":{"attached_pic":1}}]}"#;
        let plan = StreamPlan::new(&parse_streams(json).unwrap(), "mkv", "yuv420p");
        let args: Vec<String> = super::build_ffmpeg_args(
            &profile("fast").unwrap(),
            Path::new("/a.mkv"),
            Path::new("/b.mkv"),
            &plan,
            &[PathBuf::from("/tmp/cover-0")],
        )
        .into_iter()
        .map(|value| value.into_string().unwrap())
        .collect();
        let has = |pair: [&str; 2]| args.windows(2).any(|w| w[0] == pair[0] && w[1] == pair[1]);
        assert!(has(["-attach", "/tmp/cover-0"]));
        assert!(!has(["-map", "0:4"]), "a cover is never a video track");
        // After the font, which is attachment number 0.
        assert!(has(["-metadata:s:t:1", "mimetype=image/png"]));
        assert!(has(["-c:s:1", "subrip"]));
        assert!(!args.contains(&"-c:s:0".to_string()));
    }

    #[test]
    fn custom_profile_arguments_carry_every_choice() {
        let profile = custom_profile(
            22,
            "slow",
            "yuv420p10le",
            Some("grain"),
            Some(3),
            AudioMode::Aac,
            160,
        );
        let args = build(&profile, Path::new("/v/a.mkv"), Path::new("/v/a.h265.mp4"));
        let has = |pair: [&str; 2]| args.windows(2).any(|w| w[0] == pair[0] && w[1] == pair[1]);
        assert!(has(["-crf:v:0", "22"]));
        assert!(has(["-preset:v:0", "slow"]));
        assert!(has(["-tune:v:0", "grain"]));
        assert!(has(["-x265-params:v:0", "aq-mode=3"]));
        assert!(has(["-c:a", "aac"]));
        assert!(has(["-b:a", "160k"]));
        assert!(has(["-movflags", "+faststart"]));
    }

    #[test]
    fn every_profile_maps_all_streams_and_never_overwrites() {
        for profile in builtin_profiles() {
            let args = build(&profile, Path::new("/v/a.mkv"), Path::new("/v/a.h265.mkv"));
            assert_eq!(
                args.first().map(String::as_str),
                Some("-n"),
                "{}",
                profile.key
            );
            assert!(
                args.windows(2).any(|w| w[0] == "-map" && w[1] == "0:0"),
                "{}",
                profile.key
            );
        }
    }

    #[test]
    fn an_empty_tune_is_left_out() {
        let profile = custom_profile(
            23,
            "medium",
            "yuv420p",
            Some(""),
            None,
            AudioMode::Copy,
            128,
        );
        let args = build(&profile, Path::new("/v/a.mkv"), Path::new("/v/a.h265.mkv"));
        assert!(!args.iter().any(|value| value.starts_with("-tune")));
        assert!(!args.iter().any(|value| value.starts_with("-x265-params")));
    }

    #[test]
    fn x265_has_no_film_tune() {
        assert_eq!(MediaKind::Anime.tune(), Some("animation"));
        assert_eq!(MediaKind::Live.tune(), None);
    }

    #[test]
    fn the_kind_comes_from_the_folders() {
        let kind = |path: &str| detect_kind(Path::new(path));
        assert_eq!(
            kind("/Media/Anime/Frieren/S01E01.mkv"),
            Some(MediaKind::Anime)
        );
        assert_eq!(
            kind("/Media/Serie TV/Dark/S01E01.mkv"),
            Some(MediaKind::Live)
        );
        assert_eq!(
            kind("/Media/serie-tv/Dark/S01E01.mkv"),
            Some(MediaKind::Live)
        );
        assert_eq!(
            kind("/Media/Movies/Heat (1995)/Heat.mkv"),
            Some(MediaKind::Live)
        );
        assert_eq!(kind("/Media/Film/Alien.mkv"), Some(MediaKind::Live));
        assert_eq!(kind("/Media/Animazione/Coco.mkv"), Some(MediaKind::Anime));
        assert_eq!(kind("/Media/Misc/clip.mkv"), None);
        assert_eq!(kind("clip.mkv"), None);
    }

    #[test]
    fn anime_anywhere_in_the_path_wins_and_the_file_name_is_ignored() {
        let kind = |path: &str| detect_kind(Path::new(path));
        assert_eq!(
            kind("/Film/Anime/Spirited Away.mkv"),
            Some(MediaKind::Anime)
        );
        assert_eq!(kind("/Anime/Film/Your Name.mkv"), Some(MediaKind::Anime));
        assert_eq!(
            kind("/Anime/Frieren The Movie/a.mkv"),
            Some(MediaKind::Anime)
        );
        assert_eq!(kind("/Media/Anime Movies/x.mkv"), Some(MediaKind::Anime));
        assert_eq!(kind("/Media/Misc/Anime Movie.mkv"), None);
        assert_eq!(kind("/Filmati/clip.mkv"), None, "a word must match whole");
    }

    #[test]
    fn a_selection_needs_agreeing_hints() {
        let anime = Path::new("/Anime/a.mkv");
        let live = Path::new("/Film/b.mkv");
        let none = Path::new("/Misc/c.mkv");
        assert_eq!(detect_selection([anime, none]), Some(MediaKind::Anime));
        assert_eq!(detect_selection([anime, anime]), Some(MediaKind::Anime));
        assert_eq!(detect_selection([anime, live]), None);
        assert_eq!(detect_selection([none]), None);
    }

    #[test]
    fn settings_map_to_kinds() {
        assert_eq!(MediaKind::from_setting("anime"), Some(MediaKind::Anime));
        assert_eq!(MediaKind::from_setting("live"), Some(MediaKind::Live));
        assert_eq!(MediaKind::from_setting("auto"), None);
    }

    #[test]
    fn hdr_sources_never_get_an_8_bit_pipeline() {
        let fast = profile("fast").unwrap();
        assert_eq!(fast.pixel_format, "yuv420p");
        assert_eq!(profile_for_video(&fast, true).pixel_format, "yuv420p10le");
        assert_eq!(profile_for_video(&fast, false).pixel_format, "yuv420p");
        let balanced = profile("balanced").unwrap();
        assert_eq!(profile_for_video(&balanced, true), balanced);
    }

    #[test]
    fn the_output_folder_is_the_configured_one_or_next_to_the_original() {
        let source = Path::new("/Media/Show/a.mkv");
        assert_eq!(
            output_dir_for(source, Path::new("")),
            PathBuf::from("/Media/Show").join("Fotogramma-H265")
        );
        assert_eq!(
            output_dir_for(source, Path::new("  /Volumes/Out ")),
            PathBuf::from("/Volumes/Out")
        );
    }

    #[test]
    fn an_earlier_result_is_found_and_not_confused_with_another_show() {
        let directory = std::env::temp_dir().join(format!("foto-existing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let date = |path: &Path, seconds: u64| {
            let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_modified(time).unwrap();
        };
        let write = |path: &Path, text: &[u8], seconds: u64| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
            date(path, seconds);
        };
        let (one, two) = (
            directory.join("One/S01E01.mkv"),
            directory.join("Two/S01E01.mkv"),
        );
        write(&one, b"x", 1_000_000);
        write(&two, b"x", 2_000_000);
        let out = directory.join("out");
        assert_eq!(existing_output(&one, &out), None);
        write(&out.join("S01E01.h265.mp4"), b"", 1_000_000);
        assert_eq!(existing_output(&one, &out), None, "empty is not a result");
        write(&out.join("S01E01.h265.mp4"), b"video", 1_000_000);
        write(&out.join("S01E01 (1).h265.mp4"), b"video", 2_000_001);
        assert_eq!(
            existing_output(&one, &out),
            Some(out.join("S01E01.h265.mp4"))
        );
        assert_eq!(
            existing_output(&two, &out),
            Some(out.join("S01E01 (1).h265.mp4"))
        );
        // Another film with the same name, or a newer edition of it.
        let other = directory.join("One/S01E01.mp4");
        write(&other, b"x", 3_000_000);
        assert_eq!(existing_output(&other, &out), None);
        // With the same date, too, nobody can say whose result it is.
        write(&other, b"x", 1_000_000);
        assert_eq!(existing_output(&other, &out), None);
        assert_eq!(existing_output(&one, &out), None);
        write(&other, b"x", 3_000_000);
        // Also in the folder next to the original.
        let own = directory.join("One/Fotogramma-H265");
        write(&own.join("S01E01.h265.mkv"), b"video", 1_000_000);
        assert!(existing_output(&one, &own).is_some());
        assert_eq!(existing_output(&other, &own), None);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn two_films_with_nearly_one_date_do_not_share_a_result() {
        let directory = std::env::temp_dir().join(format!("foto-twins-{}", std::process::id()));
        let put = |name: &str, seconds: u64| {
            let path = directory.join(name);
            std::fs::write(&path, b"x").unwrap();
            let time = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(time).unwrap();
            path
        };
        for (one, other) in [("film.mp4", "film.mkv"), ("film.MP4", "film.Mkv")] {
            let _ = std::fs::remove_dir_all(&directory);
            std::fs::create_dir_all(&directory).unwrap();
            let one = put(one, 1_000_000);
            let result = put("film.h265.mkv", 1_000_000);
            assert_eq!(existing_output(&one, &directory), Some(result.clone()));
            // As an imported list may write it, where capitals do not count.
            let shouted = directory.join("FILM.MP4");
            if shouted.is_file() {
                assert!(existing_output(&shouted, &directory).is_some());
            }
            let other = put(other, 1_000_001);
            assert_eq!(existing_output(&one, &directory), None);
            assert_eq!(existing_output(&other, &directory), None);
            put(other.file_name().unwrap().to_str().unwrap(), 1_000_009);
            assert_eq!(existing_output(&one, &directory), Some(result));
        }
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn one_result_is_never_given_to_two_originals() {
        let directory = std::env::temp_dir().join(format!("foto-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let put = |name: &str| {
            let path = directory.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, name).unwrap();
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
            file.set_modified(time).unwrap();
            path
        };
        put("out/film.h265.mkv");
        let (alone, result) = (put("b/other.mp4"), put("out/other.h265.mkv"));
        let one = put("a/film.mp4");
        for others in [
            &["b/film.mp4"][..],
            &["b/Film.mp4"],
            &["b/film.mp4", "b/film.mkv"],
        ] {
            let others: Vec<PathBuf> = others.iter().map(|name| put(name)).collect();
            // Where capitals count `b/Film.mp4` has no result at all.
            if !directory.join("out/Film.h265.mkv").is_file() && others[0].ends_with("Film.mp4") {
                std::fs::remove_file(&others[0]).unwrap();
                continue;
            }
            let sources = [&one, &alone].into_iter().chain(&others);
            assert_eq!(
                earlier_results(sources.map(PathBuf::as_path), &directory.join("out")),
                [(alone.clone(), result.clone())],
                "{others:?}"
            );
            for other in &others {
                std::fs::remove_file(other).unwrap();
            }
        }
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_name_without_room_for_the_ending_is_refused_beforehand() {
        let directory = std::env::temp_dir().join(format!("foto-long-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let allocate = |length: usize| {
            let source = directory.join("n".repeat(length) + ".mkv");
            std::fs::write(&source, b"x").unwrap();
            allocate_output_path(&source, &directory, "mkv")
        };
        assert!(allocate(246).is_ok());
        let error = allocate(250).unwrap_err();
        assert!(error.contains("troppo lungo"), "{error}");
        let _ = std::fs::remove_dir_all(&directory);
    }

    fn sample(codec: &str, size: u64, seconds: f64) -> crate::scanner::VideoInfo {
        crate::scanner::VideoInfo {
            path: PathBuf::from("/a.mkv"),
            relative_path: "a.mkv".into(),
            name: "a.mkv".into(),
            folder: String::new(),
            extension: "mkv".into(),
            category: crate::scanner::Category::Convert,
            codec: Some(codec.into()),
            size: Some(size),
            duration: Some(seconds),
            width: Some(1920),
            height: Some(1080),
            error: None,
            hdr: false,
            modified: None,
        }
    }

    #[test]
    fn a_file_heading_for_double_its_size_is_caught_early() {
        // 4 GB original; 34% done and already 3.6 GB written.
        let projected = heading_for_too_big(4_000_000_000, 3_600_000_000, 0.34, 0).unwrap();
        assert!(projected > 10_000_000_000);
        assert_eq!(
            heading_for_too_big(4_000_000_000, 600_000_000, 0.34, 0),
            None
        );
    }

    #[test]
    fn the_first_tenth_of_a_file_proves_nothing() {
        assert_eq!(
            heading_for_too_big(4_000_000_000, 900_000_000, 0.05, 0),
            None
        );
    }

    #[test]
    fn the_minimum_saving_moves_the_line() {
        // Projected 3.6 GB of 4 GB: fine with no threshold, not with 20%.
        assert_eq!(
            heading_for_too_big(4_000_000_000, 1_800_000_000, 0.5, 0),
            None
        );
        assert!(heading_for_too_big(4_000_000_000, 1_800_000_000, 0.5, 20).is_some());
    }

    #[test]
    fn the_advice_follows_how_compressed_the_file_is() {
        // 4 GB in 1h53: about 5 Mb/s at 1080p, already compressed.
        let remux = recommend_quality(&[sample("h264", 4_000_000_000, 6_800.0)]).unwrap();
        assert_eq!(remux.crf, 24);
        // 30 GB for the same film: plenty to gain.
        let big = recommend_quality(&[sample("h264", 30_000_000_000, 6_800.0)]).unwrap();
        assert_eq!(big.crf, 20);
        let tiny = recommend_quality(&[sample("h264", 1_500_000_000, 6_800.0)]).unwrap();
        assert_eq!(tiny.crf, 26);
        let old = recommend_quality(&[sample("mpeg4", 1_500_000_000, 6_800.0)]).unwrap();
        assert_eq!(old.crf, 22);
        assert_eq!(recommend_quality(&[]), None);
    }
}
