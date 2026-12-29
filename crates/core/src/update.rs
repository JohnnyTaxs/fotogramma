//! Self-update: check GitHub for a newer release, download it, verify it, and
//! swap the installed copy once the application has quit.
//!
//! This is the only module that talks to the network. It contacts exactly two
//! hosts through HTTPS: `api.github.com` (the release description) and the
//! release download URLs of this repository. Nothing about the user's library
//! is ever sent. A download is installed only if its SHA-256 matches the
//! `SHA256SUMS.txt` published next to it.

use crate::tr;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub const REPOSITORY: &str = "JohnnyTaxs/fotogramma";
const SUMS_NAME: &str = "SHA256SUMS.txt";
/// A release package is never larger than this; anything bigger is refused.
const MAX_PACKAGE_BYTES: u64 = 200_000_000;

fn download_prefix() -> String {
    format!("https://github.com/{REPOSITORY}/releases/download/")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Package {
    pub name: String,
    pub url: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    pub version: String,
    pub notes: String,
    pub page_url: String,
    /// The archive for this platform, if the release has one.
    pub package: Option<Package>,
    pub sums_url: Option<String>,
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

/// `v2.3.0`, `2.3` or `2.3.0-beta` → `(2, 3, 0)`.
pub fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let core = text.trim().trim_start_matches('v');
    let core = core.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub fn is_newer(current: &str, candidate: &str) -> bool {
    match (parse_version(current), parse_version(candidate)) {
        (Some(current), Some(candidate)) => candidate > current,
        _ => false,
    }
}

/// Name of the archive built for this operating system and architecture, as
/// published by `deployment/build_rust.py`.
pub fn package_name() -> Option<String> {
    let system = match std::env::consts::OS {
        "macos" => "Darwin",
        "linux" => "Linux",
        "windows" => "Windows",
        _ => return None,
    };
    let machine = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "arm64",
        ("windows", "x86_64") => "amd64",
        (_, "x86_64") => "x86_64",
        _ => return None,
    };
    Some(format!("Fotogramma-{system}-{machine}.zip"))
}

/// Interpret the GitHub release JSON. `None` means "nothing newer".
pub fn pick_release(json: &str, current: &str, package: &str) -> Result<Option<Release>, String> {
    let release: ApiRelease = serde_json::from_str(json).map_err(|error| {
        tr!(
            "Risposta di GitHub non valida: {error}",
            "Invalid response from GitHub: {error}"
        )
    })?;
    if release.draft || release.prerelease || !is_newer(current, &release.tag_name) {
        return Ok(None);
    }
    let prefix = download_prefix();
    let trusted = |asset: &&ApiAsset| asset.browser_download_url.starts_with(&prefix);
    let found = release
        .assets
        .iter()
        .filter(trusted)
        .find(|asset| asset.name == package)
        .map(|asset| Package {
            name: asset.name.clone(),
            url: asset.browser_download_url.clone(),
            size: asset.size,
        });
    let sums_url = release
        .assets
        .iter()
        .filter(trusted)
        .find(|asset| asset.name == SUMS_NAME)
        .map(|asset| asset.browser_download_url.clone());
    Ok(Some(Release {
        version: release.tag_name.trim_start_matches('v').to_string(),
        tag: release.tag_name,
        notes: release.body.unwrap_or_default().trim().to_string(),
        page_url: release.html_url,
        package: found,
        sums_url,
    }))
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .user_agent(format!("Fotogramma/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

fn network_error(error: impl std::fmt::Display) -> String {
    tr!(
        "Rete non disponibile: {error}",
        "Network unavailable: {error}"
    )
}

/// Ask GitHub for the latest release. `Ok(None)` when this copy is current.
pub fn check(current: &str) -> Result<Option<Release>, String> {
    let Some(package) = package_name() else {
        return Ok(None);
    };
    let url = format!("https://api.github.com/repos/{REPOSITORY}/releases/latest");
    let mut response = agent(Duration::from_secs(10))
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(network_error)?;
    let body = response
        .body_mut()
        .read_to_string()
        .map_err(network_error)?;
    pick_release(&body, current, &package)
}

/// Find the hash of `name` in a `sha256sum`-style file.
pub fn parse_sums(text: &str, name: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let file = parts.next()?.trim_start_matches('*');
        (file == name && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Download the package for this platform into `directory` and verify it.
/// `progress` receives `(bytes so far, expected total)`.
pub fn download(
    release: &Release,
    directory: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf, String> {
    let package = release.package.as_ref().ok_or_else(|| {
        tr!(
            "Questa versione non ha un pacchetto per il tuo sistema.",
            "This release has no package for your system."
        )
    })?;
    if package.size > MAX_PACKAGE_BYTES {
        return Err(tr!("Pacchetto troppo grande.", "The package is too large."));
    }
    let sums_url = release.sums_url.as_ref().ok_or_else(|| {
        tr!(
            "La release non pubblica i checksum: aggiornamento rifiutato.",
            "The release publishes no checksums: update refused."
        )
    })?;
    let sums = agent(Duration::from_secs(20))
        .get(sums_url)
        .call()
        .map_err(network_error)?
        .body_mut()
        .read_to_string()
        .map_err(network_error)?;
    let expected = parse_sums(&sums, &package.name).ok_or_else(|| {
        tr!(
            "Checksum del pacchetto non trovato.",
            "Checksum for the package not found."
        )
    })?;

    fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let target = directory.join(&package.name);
    let mut response = agent(Duration::from_secs(900))
        .get(&package.url)
        .call()
        .map_err(network_error)?;
    let mut reader = response
        .body_mut()
        .with_config()
        .limit(MAX_PACKAGE_BYTES)
        .reader();
    let mut file = fs::File::create(&target).map_err(|error| error.to_string())?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut done = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = fs::remove_file(&target);
            return Err(tr!("Download interrotto.", "Download cancelled."));
        }
        let read = reader.read(&mut buffer).map_err(network_error)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        file.write_all(&buffer[..read])
            .map_err(|error| error.to_string())?;
        done += read as u64;
        progress(done, package.size);
    }
    drop(file);
    if hex(&hasher.finalize()) != expected {
        let _ = fs::remove_file(&target);
        return Err(tr!(
            "Il checksum del download non coincide: aggiornamento rifiutato.",
            "The download checksum does not match: update refused."
        ));
    }
    Ok(target)
}

fn unsafe_archive() -> String {
    tr!(
        "Il pacchetto contiene un collegamento non ammesso.",
        "The package contains a link that is not allowed."
    )
}

/// Unpack a release archive with the zip crate, keeping permissions and
/// symbolic links and skipping macOS resource-fork entries.
pub fn extract_zip(archive: &Path, destination: &Path) -> Result<(), String> {
    let file = fs::File::open(archive).map_err(|error| error.to_string())?;
    let mut zip = zip::ZipArchive::new(file).map_err(|error| error.to_string())?;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).map_err(|error| error.to_string())?;
        let Some(relative) = entry.enclosed_name() else {
            continue;
        };
        if relative
            .components()
            .next()
            .is_some_and(|part| part.as_os_str() == "__MACOSX")
        {
            continue;
        }
        let out = destination.join(&relative);
        if entry.is_dir() {
            fs::create_dir_all(&out).map_err(|error| error.to_string())?;
            continue;
        }
        // Nothing may be written through a link that the archive itself made.
        let through_link = relative
            .ancestors()
            .skip(1)
            .any(|parent| !parent.as_os_str().is_empty() && destination.join(parent).is_symlink());
        if through_link || out.is_symlink() {
            return Err(unsafe_archive());
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        #[cfg(unix)]
        if entry.is_symlink() {
            let mut link = String::new();
            entry
                .read_to_string(&mut link)
                .map_err(|error| error.to_string())?;
            // The only links of a package are between libraries of one folder.
            if link.is_empty() || link.contains('/') || link == ".." {
                return Err(unsafe_archive());
            }
            std::os::unix::fs::symlink(link, &out).map_err(|error| error.to_string())?;
            continue;
        }
        let mut output = fs::File::create(&out).map_err(|error| error.to_string())?;
        std::io::copy(&mut entry, &mut output).map_err(|error| error.to_string())?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&out, fs::Permissions::from_mode(mode & 0o7777))
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

/// The installed copy that an update replaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallTarget {
    /// `Fotogramma.app` on macOS, the `Fotogramma` folder elsewhere.
    pub path: PathBuf,
}

impl InstallTarget {
    /// The packaged copy this process runs from, or `None` for a development
    /// binary (`cargo run`), which must never be replaced.
    pub fn detect() -> Option<InstallTarget> {
        Self::from_executable(&std::env::current_exe().ok()?)
    }

    pub fn from_executable(executable: &Path) -> Option<InstallTarget> {
        if cfg!(target_os = "macos") {
            let app = executable
                .ancestors()
                .find(|path| path.extension().is_some_and(|extension| extension == "app"))?;
            return Some(InstallTarget {
                path: app.to_path_buf(),
            });
        }
        let folder = executable.parent()?;
        folder.join("bin").is_dir().then(|| InstallTarget {
            path: folder.to_path_buf(),
        })
    }

    fn staging_directory(&self) -> Option<PathBuf> {
        Some(self.path.parent()?.join(".fotogramma-update"))
    }
}

/// The new copy inside the staging folder, as the packages name it.
const STAGED_NAME: &str = if cfg!(target_os = "macos") {
    "Fotogramma.app"
} else {
    "Fotogramma"
};

/// Unpack `archive` next to the installed copy (same filesystem, so the final
/// swap is a rename) and return the new copy. Fails without touching the
/// installed copy when its folder is not writable.
pub fn stage(archive: &Path, target: &InstallTarget) -> Result<PathBuf, String> {
    let staging = target.staging_directory().ok_or_else(|| {
        tr!(
            "Posizione di installazione non valida.",
            "Invalid install location."
        )
    })?;
    clear_staging(&staging);
    if staging.symlink_metadata().is_ok() {
        return Err(already_there(&staging));
    }
    // Elsewhere `check_swap` says it below. The swap would leave this copy as
    // it is, with nobody there to tell why the update did not happen.
    let old = old_copy(&target.path);
    if cfg!(target_os = "macos") && old.symlink_metadata().is_ok() {
        return Err(already_there(&old));
    }
    let made = fs::create_dir(&staging).and_then(|()| fs::write(staging.join(STAGING_MARK), ""));
    made.map_err(|error| {
        tr!(
            "La cartella di installazione non è scrivibile ({error}). Scarica la nuova versione a mano.",
            "The install folder is not writable ({error}). Download the new version by hand."
        )
    })?;
    let result = unpack(archive, &staging).and_then(|()| {
        let staged = staging.join(STAGED_NAME);
        let executable = if cfg!(target_os = "macos") {
            staged.join("Contents/MacOS/fotogramma")
        } else if cfg!(windows) {
            staged.join("fotogramma.exe")
        } else {
            staged.join("fotogramma")
        };
        if executable.is_file() {
            Ok(staged)
        } else {
            Err(tr!(
                "Il pacchetto scaricato non contiene l'applicazione.",
                "The downloaded package does not contain the application."
            ))
        }
    });
    // Said now, while the window is still open to say it.
    let result = result.and_then(|staged| {
        verify_signature(&staged)?;
        if !cfg!(target_os = "macos") {
            check_swap(&target.path, &staged)?;
        }
        Ok(staged)
    });
    match result {
        Ok(staged) => Ok(staged),
        Err(error) => {
            remove_unpacked(archive, &staging);
            Err(error)
        }
    }
}

fn unpack(archive: &Path, destination: &Path) -> Result<(), String> {
    if cfg!(target_os = "macos") {
        // ditto keeps symbolic links, permissions and the code signature.
        let status = Command::new("ditto")
            .arg("-x")
            .arg("-k")
            .arg(archive)
            .arg(destination)
            .status()
            .map_err(|error| error.to_string())?;
        return status
            .success()
            .then_some(())
            .ok_or_else(|| tr!("Estrazione non riuscita.", "Extraction failed."));
    }
    extract_zip(archive, destination)
}

fn verify_signature(staged: &Path) -> Result<(), String> {
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    let status = Command::new("codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(staged)
        .stderr(Stdio::null())
        .status()
        .map_err(|error| error.to_string())?;
    status.success().then_some(()).ok_or_else(|| {
        tr!(
            "La firma dell'applicazione scaricata non è valida.",
            "The signature of the downloaded application is not valid."
        )
    })
}

fn already_there(path: &Path) -> String {
    tr!(
        "{} esiste già: spostalo o eliminalo prima di aggiornare.",
        "{} already exists: move or delete it before updating.",
        path.display()
    )
}

/// Written into the staging folder by the application that makes it: a folder
/// without it is someone else's, whatever its name.
const STAGING_MARK: &str = ".fotogramma-staging";

/// Remove the staging folder, if it holds nothing but the application's own.
fn clear_staging(staging: &Path) {
    if staging.is_symlink() || !staging.join(STAGING_MARK).is_file() {
        return;
    }
    let staged = staging.join(STAGED_NAME);
    let only_own = fs::read_dir(staging).is_ok_and(|entries| {
        entries.flatten().all(|entry| {
            let is_file = entry.file_type().is_ok_and(|kind| kind.is_file());
            let own = [STAGING_MARK, "swap.sh", ".DS_Store"];
            entry.path() == staged || (is_file && own.iter().any(|name| entry.file_name() == *name))
        })
    });
    if !only_own || (staged.symlink_metadata().is_ok() && !remove_copy(&staged)) {
        return;
    }
    for name in [STAGING_MARK, "swap.sh", ".DS_Store"] {
        let _ = fs::remove_file(staging.join(name));
    }
    let _ = fs::remove_dir(staging);
}

/// Remove a whole copy of the application, if it holds nothing else, and say
/// whether it is gone. On macOS the signature proves it: it covers every file
/// of the bundle, and any other breaks it. Elsewhere the package has a list.
///
/// The files are listed before the proof and deleted one by one: one that
/// arrives meanwhile is never deleted. The same rule is in `SWAP_SCRIPT`.
fn remove_copy(copy: &Path) -> bool {
    if copy.is_symlink() || !copy.is_dir() {
        return false;
    }
    let files = files_under(copy);
    let proven = if files.is_empty() {
        // After a swap: only empty folders are left.
        true
    } else if cfg!(target_os = "macos") {
        is_bundle(copy) && !has_unsealed(copy) && verify_signature(copy).is_ok()
    } else {
        let own = own_files(copy);
        files.iter().all(|file| own.contains(file))
    };
    if proven {
        remove_files(copy, &files);
    }
    copy.symlink_metadata().is_err()
}

/// The two places of a bundle that `codesign` does not look into. The
/// application has neither.
fn has_unsealed(bundle: &Path) -> bool {
    let contents = bundle.join("Contents");
    contents.join("_MASReceipt").symlink_metadata().is_ok()
        || contents.join("CodeResources").is_dir()
}

/// Delete `files` of `root`, never through a link, and the folders this empties.
fn remove_files<'a>(root: &Path, files: impl IntoIterator<Item = &'a PathBuf>) {
    for file in files {
        if !passes_a_link(root, file) {
            let _ = fs::remove_file(root.join(file));
        }
    }
    remove_empty_folders(root);
}

/// Remove what [`stage`] unpacked before it failed: the files the archive
/// names. It may be half of a copy, which nothing else can recognise.
fn remove_unpacked(archive: &Path, staging: &Path) {
    let names: Vec<PathBuf> = fs::File::open(archive)
        .ok()
        .and_then(|file| zip::ZipArchive::new(file).ok())
        .map(|zip| {
            let names = zip.file_names().flatten();
            names.map(|name| PathBuf::from(name.as_ref())).collect()
        })
        .unwrap_or_default();
    let inside = |path: &&PathBuf| {
        let mut parts = path.components();
        parts.all(|part| matches!(part, std::path::Component::Normal(_)))
    };
    let mark = PathBuf::from(STAGING_MARK);
    remove_files(staging, names.iter().filter(inside).chain([&mark]));
}

/// Remove what an interrupted update left behind: the staging folder, and the
/// old copy a swap could not delete (on Windows a file of the program that
/// just quit can stay locked for a while). Only what is recognised as the
/// application's own is touched.
pub fn clean_staging(target: &InstallTarget) {
    if let Some(staging) = target.staging_directory() {
        clear_staging(&staging);
    }
    let old = old_copy(&target.path);
    if old.is_symlink() || !old.is_dir() {
        return;
    }
    if cfg!(target_os = "macos") {
        if is_bundle(&target.path) {
            remove_copy(&old);
        }
    } else if !old.join(UNFINISHED).exists() {
        // Versions up to 2.13 moved the whole folder here, also the files
        // the user had put in it: those stay.
        let mut own = own_files(&target.path);
        own.extend(own_files(&old));
        remove_files(&old, &own);
    }
}

/// Whether a folder looks like a macOS copy of the application. Enough to
/// move it, not to delete it: see [`remove_copy`].
fn is_bundle(path: &Path) -> bool {
    let only_contents = fs::read_dir(path).is_ok_and(|entries| {
        entries
            .flatten()
            .all(|entry| entry.file_name() == "Contents")
    });
    only_contents && path.join("Contents/MacOS/fotogramma").is_file()
}

/// The list of its own files that a Linux or Windows package carries.
const FILE_LIST: &str = "package-files.txt";

/// Its presence in the old copy says that a swap did not come to its end: the
/// files there may be the only ones left, so nothing deletes them.
const UNFINISHED: &str = ".update-unfinished";

/// Whether a folder on the way from `root` to `file` is a link: what is
/// behind it is not the application's.
fn passes_a_link(root: &Path, file: &Path) -> bool {
    file.ancestors()
        .skip(1)
        .take_while(|folder| !folder.as_os_str().is_empty())
        .any(|folder| root.join(folder).is_symlink())
}

/// Every file under `root`, as relative paths. Links count as files.
fn files_under(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut folders = vec![PathBuf::new()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(root.join(&folder))
            .into_iter()
            .flatten()
            .flatten()
        {
            let relative = folder.join(entry.file_name());
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                folders.push(relative);
            } else {
                files.push(relative);
            }
        }
    }
    files.sort();
    files
}

/// The files a package says are its own, kept inside its folder.
fn own_files(package: &Path) -> std::collections::BTreeSet<PathBuf> {
    fs::read_to_string(package.join(FILE_LIST))
        .unwrap_or_default()
        .lines()
        .map(|line| PathBuf::from(line.trim()))
        .filter(|path| {
            path.components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
                && !path.as_os_str().is_empty()
        })
        .collect()
}

/// Remove `root` and the folders in it, as far as they are empty.
fn remove_empty_folders(root: &Path) {
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            remove_empty_folders(&entry.path());
        }
    }
    let _ = fs::remove_dir(root);
}

/// Where the swap moves the installed copy before putting the new one in place.
fn old_copy(installed: &Path) -> PathBuf {
    let mut name = installed.as_os_str().to_owned();
    name.push(".fotogramma-old");
    PathBuf::from(name)
}

/// Run `remove` until `path` is gone, as long as something still holds a file
/// in it.
fn remove_with_retries(path: &Path, tries: u32, delay: Duration, remove: impl Fn()) {
    for attempt in 0..tries {
        remove();
        if path.symlink_metadata().is_err() {
            return;
        }
        if attempt + 1 < tries {
            std::thread::sleep(delay);
        }
    }
}

#[cfg(target_os = "macos")]
const SWAP_SCRIPT: &str = r#"#!/bin/sh
# $1 pid to wait for, $2 installed copy, $3 new copy, $4 staging folder,
# $5 "1" to start the new version afterwards.
while kill -0 "$1" 2>/dev/null; do sleep 0.3; done
old="$2.fotogramma-old"
# Delete a copy of the application that holds nothing else, as remove_copy()
# does: list its files, let the signature prove that they are all its own, and
# delete those. Anything else, or anything that arrives meanwhile, stays.
discard() {
  if [ -L "$1" ] || [ ! -f "$1/Contents/MacOS/fotogramma" ]; then return 1; fi
  if [ -e "$1/Contents/_MASReceipt" ] || [ -L "$1/Contents/_MASReceipt" ]; then return 1; fi
  if [ -d "$1/Contents/CodeResources" ]; then return 1; fi
  list=$(mktemp) || return 1
  if find "$1" ! -type d -print0 >"$list" &&
    codesign --verify --deep --strict "$1" 2>/dev/null; then
    xargs -0 rm -f <"$list"
    find "$1" -depth -type d -exec rmdir {} \; 2>/dev/null
  fi
  rm -f "$list"
  [ ! -e "$1" ]
}
swap() {
  if [ -e "$old" ] || [ -L "$old" ]; then
    # Only an old copy of the application may be moved or deleted.
    if [ -L "$old" ] || [ ! -f "$old/Contents/MacOS/fotogramma" ]; then return; fi
    if [ "$(ls -A "$old")" != "Contents" ]; then return; fi
    # An earlier swap that failed half way: that copy is the only one.
    if [ ! -e "$1" ]; then mv "$old" "$1" || return; else discard "$old" || return; fi
  fi
  # The folder may have changed while the application was closing.
  if [ -L "$3" ] || [ ! -f "$3/.fotogramma-staging" ]; then return; fi
  if [ -L "$2" ] || [ ! -f "$2/Contents/MacOS/fotogramma" ]; then return; fi
  codesign --verify --deep --strict "$2" 2>/dev/null || return
  mv "$1" "$old" || return
  if mv "$2" "$1"; then discard "$old"; else mv "$old" "$1"; fi
}
clear_staging() {
  if [ -L "$1" ] || [ ! -f "$1/.fotogramma-staging" ]; then return; fi
  if find "$1" -mindepth 1 -maxdepth 1 ! -name Fotogramma.app ! -name .fotogramma-staging \
    ! -name swap.sh ! -name .DS_Store | grep -q .; then return; fi
  # Still there when the swap could not take it.
  if [ -e "$1/Fotogramma.app" ] || [ -L "$1/Fotogramma.app" ]; then
    discard "$1/Fotogramma.app" || return
  fi
  rm -f "$1/.fotogramma-staging" "$1/swap.sh" "$1/.DS_Store"
  rmdir "$1"
}
swap "$2" "$3" "$4"
clear_staging "$4"
if [ "$5" = "1" ]; then
  open "$2"
fi
"#;

/// Whether every place the new version needs is free or holds a file of the
/// application. Nothing has moved yet when this fails.
fn check_swap(installed: &Path, staged: &Path) -> Result<(), String> {
    let own = own_files(installed);
    if own.is_empty() {
        return Err(tr!(
            "In {} manca {FILE_LIST}: non si sa quali file sono dell’applicazione. Scarica la nuova versione a mano.",
            "{} has no {FILE_LIST}: it is not known which files belong to the application. Download the new version by hand.",
            installed.display()
        ));
    }
    for file in own.iter().chain(&files_under(staged)) {
        let place = installed.join(file);
        let taken = match place.symlink_metadata() {
            Ok(data) => data.is_dir() || !own.contains(file),
            // A folder of the path can be a file.
            Err(error) => error.kind() != std::io::ErrorKind::NotFound,
        };
        if taken || passes_a_link(installed, file) {
            return Err(tr!(
                "{} non è dell’applicazione, ma la nuova versione ne ha bisogno: spostalo prima di aggiornare.",
                "{} does not belong to the application, but the new version needs its place: move it before updating.",
                place.display()
            ));
        }
    }
    let old = old_copy(installed);
    if old.symlink_metadata().is_ok() {
        return Err(already_there(&old));
    }
    Ok(())
}

/// The swap on Linux and Windows, where the application is a folder of files
/// and the user may keep others in it, or may have unpacked it into a folder
/// of theirs. Only the package's own files move, one by one: the old ones to
/// `<folder>.fotogramma-old`, the new ones into their place. On a failure
/// every move is undone. Windows will not rename a program that runs, so a
/// move is tried again until the old process has gone.
pub fn apply_swap(
    installed: &Path,
    staged: &Path,
    staging: &Path,
    relaunch: bool,
) -> Result<(), String> {
    apply_swap_with(
        installed,
        staged,
        staging,
        relaunch,
        240,
        Duration::from_millis(250),
    )
}

fn apply_swap_with(
    installed: &Path,
    staged: &Path,
    staging: &Path,
    relaunch: bool,
    tries: u32,
    delay: Duration,
) -> Result<(), String> {
    let new_files = files_under(staged);
    if new_files.is_empty() || !installed.is_dir() {
        return Err(tr!(
            "La nuova versione o quella installata non c’è più.",
            "The new version or the installed one is gone."
        ));
    }
    check_swap(installed, staged)?;
    let old = old_copy(installed);
    fs::create_dir(&old)
        .and_then(|()| fs::write(old.join(UNFINISHED), ""))
        .map_err(|error| format!("{}: {error}", old.display()))?;
    // Files of the old version that the new one no longer has go too.
    let mut leaving = own_files(installed);
    leaving.extend(new_files.iter().cloned());
    leaving.retain(|file| installed.join(file).symlink_metadata().is_ok());

    let mut tries_left = tries.max(1);
    let mut done: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut result = Ok(());
    let moves = leaving
        .iter()
        .map(|file| (installed.join(file), old.join(file)))
        .chain(
            new_files
                .iter()
                .map(|file| (staged.join(file), installed.join(file))),
        );
    for (from, to) in moves {
        result = loop {
            let moved = to
                .parent()
                .map_or(Ok(()), fs::create_dir_all)
                .and_then(|()| fs::rename(&from, &to));
            tries_left = tries_left.saturating_sub(u32::from(moved.is_err()));
            match moved {
                Err(_) if tries_left > 0 => std::thread::sleep(delay),
                moved => break moved.map_err(|error| format!("{}: {error}", from.display())),
            }
        };
        if result.is_err() {
            break;
        }
        done.push((from, to));
    }
    if let Err(error) = result {
        let mut undone = true;
        for (from, to) in done.iter().rev() {
            // What still holds a file now may let go of it in a moment.
            undone &= (0..tries.clamp(1, 40)).any(|attempt| {
                if attempt > 0 {
                    std::thread::sleep(delay);
                }
                fs::rename(to, from).is_ok()
            });
        }
        if undone {
            let _ = fs::remove_file(old.join(UNFINISHED));
            remove_empty_folders(&old);
            return Err(error);
        }
        return Err(tr!(
            "{error}. Non tutto è tornato al suo posto: i file mancanti sono in {}",
            "{error}. Not everything could be put back: the missing files are in {}",
            old.display()
        ));
    }
    let _ = fs::remove_file(old.join(UNFINISHED));

    if relaunch {
        let executable = installed.join(format!("fotogramma{}", std::env::consts::EXE_SUFFIX));
        let _ = Command::new(executable)
            .current_dir(std::env::temp_dir())
            .spawn();
    }
    // It holds only the files moved above. One can still be locked by the
    // process that just quit (or by an antivirus scan): keep trying, and the
    // next start removes what is left.
    remove_with_retries(&old, tries.min(40), delay, || remove_files(&old, &leaving));
    remove_with_retries(staging, tries.min(40), delay, || clear_staging(staging));
    Ok(())
}

/// Entry point of the helper process: `fotogramma --apply-update <pid>
/// <installed> <new copy> <staging> <0|1>`. Returns the exit code.
pub fn run_apply_update(args: &[String]) -> i32 {
    let [pid, installed, staged, staging, relaunch] = args else {
        return 2;
    };
    // Windows refuses to move the files until the old process has gone; Linux
    // does not, so wait for it.
    if cfg!(target_os = "linux") {
        let process = Path::new("/proc").join(pid);
        while process.exists() {
            std::thread::sleep(Duration::from_millis(300));
        }
    }
    match apply_swap(
        Path::new(installed),
        Path::new(staged),
        Path::new(staging),
        relaunch == "1",
    ) {
        Ok(()) => 0,
        Err(error) => {
            if let Some(directory) = crate::paths::config_dir() {
                let _ = fs::create_dir_all(&directory);
                let _ = fs::write(
                    directory.join("update-error.log"),
                    format!("The update could not replace {installed}: {error}\nThe new version is in {staged}.\n"),
                );
            }
            1
        }
    }
}

/// Where the Windows helper (a copy of this program) lives while it works.
#[cfg(windows)]
fn helper_path() -> PathBuf {
    std::env::temp_dir().join("fotogramma-update.exe")
}

/// Remove the helper left by an earlier update. Call it at startup.
pub fn clean_helper() {
    #[cfg(windows)]
    let _ = fs::remove_file(helper_path());
}

/// Start the helper that swaps the installed copy for `staged` after this
/// process (`pid`) has exited. The caller must quit right afterwards.
pub fn spawn_swap(
    target: &InstallTarget,
    staged: &Path,
    pid: u32,
    relaunch: bool,
) -> Result<(), String> {
    let staging = target.staging_directory().ok_or_else(|| {
        tr!(
            "Posizione di installazione non valida.",
            "Invalid install location."
        )
    })?;
    let flag = if relaunch { "1" } else { "0" };
    #[cfg(target_os = "macos")]
    let mut command = {
        use std::os::unix::process::CommandExt;
        let script = staging.join("swap.sh");
        fs::write(&script, SWAP_SCRIPT).map_err(|error| error.to_string())?;
        let mut command = Command::new("/bin/sh");
        command.arg(&script);
        command.process_group(0);
        command.current_dir(std::env::temp_dir());
        command
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = {
        use std::os::unix::process::CommandExt;
        // This very program: Linux keeps it running after its file has moved.
        let mut command = Command::new(std::env::current_exe().map_err(|error| error.to_string())?);
        command.arg("--apply-update");
        command.process_group(0);
        command.current_dir(std::env::temp_dir());
        command
    };
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        // No script and no shell: a copy of this program, run from the temp
        // folder (the install folder cannot be renamed while it runs).
        let helper = helper_path();
        fs::copy(
            std::env::current_exe().map_err(|error| error.to_string())?,
            &helper,
        )
        .map_err(|error| error.to_string())?;
        let mut command = Command::new(helper);
        command.arg("--apply-update");
        // CREATE_NO_WINDOW
        command.creation_flags(0x0800_0000);
        command.current_dir(std::env::temp_dir());
        command
    };
    command
        .arg(pid.to_string())
        .arg(&target.path)
        .arg(staged)
        .arg(&staging)
        .arg(flag)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RELEASE: &str = r#"{
        "tag_name": "v2.4.0",
        "body": "  Notes here  ",
        "html_url": "https://github.com/JohnnyTaxs/fotogramma/releases/tag/v2.4.0",
        "draft": false,
        "prerelease": false,
        "assets": [
            {"name": "Fotogramma-Darwin-arm64.zip", "size": 10,
             "browser_download_url": "https://github.com/JohnnyTaxs/fotogramma/releases/download/v2.4.0/Fotogramma-Darwin-arm64.zip"},
            {"name": "SHA256SUMS.txt", "size": 1,
             "browser_download_url": "https://github.com/JohnnyTaxs/fotogramma/releases/download/v2.4.0/SHA256SUMS.txt"},
            {"name": "Fotogramma-Linux-x86_64.zip", "size": 10,
             "browser_download_url": "https://evil.example.com/Fotogramma-Linux-x86_64.zip"}
        ]
    }"#;

    #[test]
    fn versions_parse_and_compare() {
        assert_eq!(parse_version("v2.3.0"), Some((2, 3, 0)));
        assert_eq!(parse_version("2.3"), Some((2, 3, 0)));
        assert_eq!(parse_version("2.3.0-beta.1"), Some((2, 3, 0)));
        assert_eq!(parse_version("2.3.0.1"), None);
        assert_eq!(parse_version("latest"), None);
        assert!(is_newer("2.3.0", "v2.3.1"));
        assert!(is_newer("2.3.9", "2.10.0"));
        assert!(!is_newer("2.3.0", "v2.3.0"));
        assert!(!is_newer("2.3.0", "v2.2.9"));
        assert!(!is_newer("2.3.0", "garbage"));
    }

    #[test]
    fn a_newer_release_is_picked_with_its_package() {
        let release = pick_release(RELEASE, "2.3.0", "Fotogramma-Darwin-arm64.zip")
            .unwrap()
            .expect("newer release");
        assert_eq!(release.version, "2.4.0");
        assert_eq!(release.tag, "v2.4.0");
        assert_eq!(release.notes, "Notes here");
        assert_eq!(release.package.unwrap().name, "Fotogramma-Darwin-arm64.zip");
        assert!(release.sums_url.is_some());
    }

    #[test]
    fn the_current_version_needs_no_update() {
        assert!(
            pick_release(RELEASE, "2.4.0", "Fotogramma-Darwin-arm64.zip")
                .unwrap()
                .is_none()
        );
        assert!(
            pick_release(RELEASE, "3.0.0", "Fotogramma-Darwin-arm64.zip")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn packages_from_other_hosts_are_never_trusted() {
        let release = pick_release(RELEASE, "2.3.0", "Fotogramma-Linux-x86_64.zip")
            .unwrap()
            .unwrap();
        assert!(release.package.is_none());
    }

    #[test]
    fn drafts_and_prereleases_are_ignored() {
        let draft = RELEASE.replace("\"draft\": false", "\"draft\": true");
        assert!(pick_release(&draft, "2.3.0", "x").unwrap().is_none());
        let pre = RELEASE.replace("\"prerelease\": false", "\"prerelease\": true");
        assert!(pick_release(&pre, "2.3.0", "x").unwrap().is_none());
    }

    #[test]
    fn garbage_json_is_an_error() {
        assert!(pick_release("not json", "2.3.0", "x").is_err());
    }

    #[test]
    fn checksums_are_read_from_a_sha256sum_file() {
        let hash = "a".repeat(64);
        let text = format!(
            "{hash}  Fotogramma-Darwin-arm64.zip\n{}  *other.zip\n",
            "b".repeat(64)
        );
        assert_eq!(parse_sums(&text, "Fotogramma-Darwin-arm64.zip"), Some(hash));
        assert_eq!(parse_sums(&text, "other.zip"), Some("b".repeat(64)));
        assert_eq!(parse_sums(&text, "missing.zip"), None);
        assert_eq!(parse_sums("short  file.zip", "file.zip"), None);
    }

    fn scratch(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("foto-update-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn sha256_matches_a_known_digest() {
        let directory = scratch("sha");
        let file = directory.join("abc");
        fs::write(&file, b"abc").unwrap();
        assert_eq!(
            sha256_file(&file).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn zip_extraction_keeps_modes_and_skips_resource_forks() {
        use zip::write::SimpleFileOptions;
        let directory = scratch("zip");
        let archive = directory.join("a.zip");
        {
            let mut writer = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
            let options = SimpleFileOptions::default().unix_permissions(0o755);
            writer.start_file("Fotogramma/fotogramma", options).unwrap();
            writer.write_all(b"binary").unwrap();
            writer
                .start_file("__MACOSX/._junk", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"junk").unwrap();
            writer
                .start_file("../escape.txt", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"no").unwrap();
            writer.finish().unwrap();
        }
        let out = directory.join("out");
        extract_zip(&archive, &out).unwrap();
        let binary = out.join("Fotogramma/fotogramma");
        assert_eq!(fs::read(&binary).unwrap(), b"binary");
        assert!(!out.join("__MACOSX").exists());
        assert!(!directory.join("escape.txt").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&binary).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn development_binaries_are_never_an_install_target() {
        assert!(
            InstallTarget::from_executable(Path::new("/work/target/release/fotogramma")).is_none()
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_bundled_executable_targets_its_app() {
        let target = InstallTarget::from_executable(Path::new(
            "/Applications/Fotogramma.app/Contents/MacOS/fotogramma",
        ))
        .unwrap();
        assert_eq!(target.path, Path::new("/Applications/Fotogramma.app"));
    }

    /// A copy of the application that says `text`, signed as the real one is
    /// on macOS and with its list of files elsewhere.
    fn make_copy(path: &Path, text: &str) {
        let write = |file: &str, text: &str| {
            let file = path.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        };
        if !cfg!(target_os = "macos") {
            write("fotogramma", text);
            write("bin/ffmpeg", text);
            write(FILE_LIST, &format!("fotogramma\nbin/ffmpeg\n{FILE_LIST}\n"));
            return;
        }
        write("Contents/Resources/version", text);
        write(
            "Contents/Info.plist",
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict>
            <key>CFBundleExecutable</key><string>fotogramma</string>
            <key>CFBundleIdentifier</key><string>test.fotogramma</string>
            <key>CFBundlePackageType</key><string>APPL</string></dict></plist>"#,
        );
        fs::create_dir_all(path.join("Contents/MacOS")).unwrap();
        fs::copy("/usr/bin/true", path.join("Contents/MacOS/fotogramma")).unwrap();
        let signed = Command::new("codesign")
            .args(["--force", "--deep", "--sign", "-", "--timestamp=none"])
            .arg(path)
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(signed.success());
    }

    /// Where a user could leave a film inside a copy of the application.
    const FILMS: &[&str] = if cfg!(target_os = "macos") {
        &[
            "film.mkv",
            "Contents/film.mkv",
            "Contents/MacOS/film.mkv",
            "Contents/Resources/film.mkv",
            "Contents/Resources/Films/film.mkv",
            // `codesign` does not look into these two.
            "Contents/_MASReceipt/film.mkv",
            "Contents/CodeResources/film.mkv",
        ]
    } else {
        &["film.mkv", "bin/film.mkv", "Films/film.mkv"]
    };

    /// A whole staging folder, marked, with a new copy in it.
    fn make_staging(directory: &Path) -> (InstallTarget, PathBuf, PathBuf) {
        let target = InstallTarget {
            path: directory.join(STAGED_NAME),
        };
        let staging = target.staging_directory().unwrap();
        let staged = staging.join(STAGED_NAME);
        make_copy(&staged, "new");
        fs::write(staging.join(STAGING_MARK), "").unwrap();
        (target, staging, staged)
    }

    fn put_film(copy: &Path, place: &str) -> PathBuf {
        let film = copy.join(place);
        fs::create_dir_all(film.parent().unwrap()).unwrap();
        fs::write(&film, "mine").unwrap();
        film
    }

    #[test]
    fn a_film_inside_a_leftover_copy_is_never_deleted() {
        let directory = scratch("films");
        for place in FILMS {
            let _ = fs::remove_dir_all(&directory);
            let (target, staging, staged) = make_staging(&directory);
            let old = old_copy(&target.path);
            make_copy(&target.path, "installed");
            make_copy(&old, "old");
            let films = [put_film(&staged, place), put_film(&old, place)];
            clean_staging(&target);
            for film in &films {
                assert_eq!(fs::read_to_string(film).unwrap(), "mine", "{place}");
            }
            // Without it both are recognised, and go.
            for film in &films {
                fs::remove_file(film).unwrap();
                let folder = film.parent().unwrap();
                if fs::read_dir(folder).unwrap().next().is_none() {
                    fs::remove_dir(folder).unwrap();
                }
            }
            if cfg!(target_os = "macos") {
                clean_staging(&target);
                assert!(!staging.exists() && !old.exists(), "{place}");
            }
            assert!(target.path.exists());
        }
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_folder_with_a_name_of_the_application_is_not_its_own() {
        let directory = scratch("folder-names");
        for name in ["__MACOSX", "swap.sh", ".DS_Store"] {
            let _ = fs::remove_dir_all(&directory);
            let (target, staging, _) = make_staging(&directory);
            let film = put_film(&staging.join(name), "film.mkv");
            clean_staging(&target);
            assert!(film.exists(), "{name}");
        }
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_package_that_cannot_be_used_leaves_no_staging_folder() {
        use zip::write::SimpleFileOptions;
        let directory = scratch("stage-fail");
        let archive = directory.join("a.zip");
        let mut writer = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
        for name in ["Something/else", "readme"] {
            let options = SimpleFileOptions::default();
            writer.start_file(name, options).unwrap();
            writer.write_all(b"x").unwrap();
        }
        writer.finish().unwrap();
        let target = InstallTarget {
            path: directory.join(STAGED_NAME),
        };
        assert!(stage(&archive, &target).is_err());
        assert!(!target.staging_directory().unwrap().exists());
        let _ = fs::remove_dir_all(&directory);
    }

    #[cfg(target_os = "macos")]
    fn version_of(copy: &Path) -> String {
        fs::read_to_string(copy.join("Contents/Resources/version")).unwrap_or_default()
    }

    /// Run the script to its end. No process has the id it waits for.
    #[cfg(target_os = "macos")]
    fn run_script(target: &InstallTarget, staged: &Path) {
        let staging = target.staging_directory().unwrap();
        fs::write(staging.join("swap.sh"), SWAP_SCRIPT).unwrap();
        let status = Command::new("/bin/sh")
            .arg(staging.join("swap.sh"))
            .args(["999999".as_ref(), target.path.as_os_str()])
            .args([staged, &staging])
            .arg("0")
            .status();
        assert!(status.is_ok());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_swap_script_replaces_the_copy_and_cleans_up() {
        let directory = scratch("swap");
        let (target, staging, staged) = make_staging(&directory);
        make_copy(&target.path, "old");
        // No process has this id, so the script does not wait.
        spawn_swap(&target, &staged, 999_999, false).unwrap();
        for _ in 0..200 {
            if !staging.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(version_of(&target.path), "new");
        assert!(!old_copy(&target.path).exists());
        assert!(!staging.exists());
        let _ = fs::remove_dir_all(&directory);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_swap_script_never_deletes_a_film() {
        let directory = scratch("swap-films");
        for place in FILMS {
            // In the installed copy, which the script sets aside.
            let _ = fs::remove_dir_all(&directory);
            let (target, staging, staged) = make_staging(&directory);
            make_copy(&target.path, "old");
            put_film(&target.path, place);
            run_script(&target, &staged);
            let old = old_copy(&target.path);
            assert_eq!(version_of(&target.path), "new", "{place}");
            assert_eq!(fs::read_to_string(old.join(place)).unwrap(), "mine");
            assert!(!staging.exists(), "{place}");

            // In a copy left by an earlier update, and in the new one, which
            // then stays where it is.
            let _ = fs::remove_dir_all(&directory);
            let (target, _, staged) = make_staging(&directory);
            make_copy(&target.path, "installed");
            make_copy(&old, "old");
            let films = [put_film(&old, place), put_film(&staged, place)];
            run_script(&target, &staged);
            assert_eq!(version_of(&target.path), "installed", "{place}");
            for film in films {
                assert_eq!(fs::read_to_string(film).unwrap(), "mine", "{place}");
            }
        }
        // Next to the new copy.
        let _ = fs::remove_dir_all(&directory);
        let (target, staging, staged) = make_staging(&directory);
        make_copy(&target.path, "old");
        let film = put_film(&staging, "film.mkv");
        run_script(&target, &staged);
        assert_eq!(version_of(&target.path), "new");
        assert!(film.exists());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn apply_swap_replaces_the_copy_and_cleans_up() {
        let directory = scratch("apply");
        let installed = directory.join("Fotogramma");
        let staging = directory.join(".fotogramma-update");
        let staged = staging.join(STAGED_NAME);
        fs::create_dir_all(&installed).unwrap();
        fs::create_dir_all(&staged).unwrap();
        fs::write(installed.join("version"), "old").unwrap();
        fs::write(installed.join(FILE_LIST), "version\n").unwrap();
        fs::write(staged.join("version"), "new").unwrap();
        fs::write(staging.join(STAGING_MARK), "").unwrap();
        apply_swap_with(&installed, &staged, &staging, false, 2, Duration::ZERO).unwrap();
        assert_eq!(
            fs::read_to_string(installed.join("version")).unwrap(),
            "new"
        );
        assert!(!directory.join("Fotogramma.fotogramma-old").exists());
        assert!(!staging.exists());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn apply_swap_undoes_the_first_move_when_the_second_fails() {
        let directory = scratch("apply-fail");
        let installed = directory.join("Fotogramma");
        fs::create_dir_all(&installed).unwrap();
        fs::write(installed.join("version"), "old").unwrap();
        let staging = directory.join(".fotogramma-update");
        fs::create_dir_all(&staging).unwrap();
        let result = apply_swap_with(
            &installed,
            &staging.join("Missing"),
            &staging,
            false,
            2,
            Duration::ZERO,
        );
        assert!(result.is_err());
        assert_eq!(
            fs::read_to_string(installed.join("version")).unwrap(),
            "old"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn apply_swap_gives_up_when_the_folder_cannot_be_moved() {
        let directory = scratch("apply-none");
        let result = apply_swap_with(
            &directory.join("Absent"),
            &directory.join("New"),
            &directory.join("staging"),
            false,
            2,
            Duration::ZERO,
        );
        assert!(result.is_err());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn apply_swap_never_touches_files_that_are_not_its_own() {
        let directory = scratch("apply-shared");
        // Unpacked into a folder with other things in it.
        let installed = directory.join("Downloads");
        let staging = directory.join(".fotogramma-update");
        let staged = staging.join("Fotogramma");
        for (file, text) in [
            ("fotogramma", "old"),
            ("lib/libgone.so", "old"),
            (FILE_LIST, "fotogramma\nlib/libgone.so\npackage-files.txt\n"),
            ("holiday.mkv", "mine"),
            ("bin/my-script", "mine"),
        ] {
            let path = installed.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        fs::create_dir_all(staged.join("bin")).unwrap();
        fs::write(staged.join("fotogramma"), "new").unwrap();
        fs::write(staged.join("bin/ffmpeg"), "new").unwrap();
        apply_swap_with(&installed, &staged, &staging, false, 2, Duration::ZERO).unwrap();
        let read = |file: &str| fs::read_to_string(installed.join(file)).unwrap_or_default();
        assert_eq!(read("fotogramma"), "new");
        assert_eq!(read("bin/ffmpeg"), "new");
        assert_eq!(read("holiday.mkv"), "mine");
        assert_eq!(read("bin/my-script"), "mine");
        assert!(!installed.join("lib/libgone.so").exists());
        assert!(!old_copy(&installed).exists());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn apply_swap_refuses_a_place_taken_by_something_else() {
        let directory = scratch("apply-taken");
        let installed = directory.join("Fotogramma");
        let staging = directory.join(".fotogramma-update");
        let staged = staging.join("Fotogramma");
        let write = |path: PathBuf, text: &str| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        let list = format!("fotogramma\n{FILE_LIST}\n");
        let prepare = || {
            let _ = fs::remove_dir_all(&installed);
            write(installed.join("fotogramma"), "old");
            write(installed.join(FILE_LIST), &list);
        };
        write(staged.join("fotogramma"), "new");
        write(staged.join("bin/tool"), "new");
        let refused = || {
            let done = apply_swap_with(&installed, &staged, &staging, false, 2, Duration::ZERO);
            assert!(done.is_err());
            let program = fs::read_to_string(installed.join("fotogramma")).unwrap();
            assert_eq!(program, "old", "nothing has moved");
            assert!(!old_copy(&installed).exists());
        };
        let mine = |file: &str| assert_eq!(fs::read_to_string(installed.join(file)).unwrap(), "x");

        prepare();
        write(installed.join("bin/tool"), "x");
        refused();
        mine("bin/tool");

        prepare();
        write(installed.join("bin/tool/film.mkv"), "x");
        refused();
        mine("bin/tool/film.mkv");

        prepare();
        write(installed.join("bin"), "x");
        refused();
        mine("bin");

        // No list: whose are the files?
        prepare();
        fs::remove_file(installed.join(FILE_LIST)).unwrap();
        refused();

        #[cfg(unix)]
        {
            prepare();
            write(directory.join("elsewhere/tool"), "x");
            let link = installed.join("bin");
            std::os::unix::fs::symlink(directory.join("elsewhere"), &link).unwrap();
            refused();
            mine("bin/tool");
            // Not even when the list names it.
            write(installed.join(FILE_LIST), &format!("{list}bin/tool\n"));
            refused();
            mine("bin/tool");
        }
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn an_unfinished_swap_keeps_the_old_files() {
        let directory = scratch("unfinished");
        let installed = directory.join("Fotogramma");
        let old = old_copy(&installed);
        for root in [&installed, &old] {
            fs::create_dir_all(root).unwrap();
            fs::write(root.join(FILE_LIST), format!("fotogramma\n{FILE_LIST}\n")).unwrap();
        }
        fs::write(old.join("fotogramma"), "the only one").unwrap();
        fs::write(old.join(UNFINISHED), "").unwrap();
        clean_staging(&InstallTarget {
            path: installed.clone(),
        });
        assert!(old.join("fotogramma").exists());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_leftover_old_copy_is_removed_at_the_next_start_without_the_users_files() {
        let directory = scratch("leftover");
        let target = InstallTarget {
            path: directory.join(STAGED_NAME),
        };
        let installed = &target.path;
        let old = old_copy(installed);
        make_copy(installed, "x");
        make_copy(&old, "x");
        clean_staging(&target);
        assert!(!old.exists());
        assert!(installed.exists());

        // Something else under one of the names stays where it is.
        let staging = target.staging_directory().unwrap();
        for folder in [&old, &staging] {
            fs::create_dir_all(folder).unwrap();
            fs::write(folder.join("film.mkv"), "mine").unwrap();
        }
        fs::create_dir_all(staging.join(STAGED_NAME)).unwrap();
        let inside = staging.join(STAGED_NAME).join("film.mkv");
        fs::rename(staging.join("film.mkv"), &inside).unwrap();
        clean_staging(&target);
        assert!(old.join("film.mkv").exists());
        assert!(inside.exists());
        let _ = fs::remove_dir_all(&directory);
    }

    #[cfg(unix)]
    #[test]
    fn an_archive_cannot_write_through_its_own_link() {
        use zip::write::SimpleFileOptions;
        let directory = scratch("zip-link");
        let archive = directory.join("a.zip");
        for (link, target) in [("Fotogramma", "."), ("Fotogramma", "/tmp")] {
            let mut writer = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
            let options = SimpleFileOptions::default();
            writer.add_symlink(link, target, options).unwrap();
            writer.start_file("Fotogramma/escape", options).unwrap();
            writer.write_all(b"no").unwrap();
            writer.finish().unwrap();
            let out = directory.join("out");
            let _ = fs::remove_dir_all(&out);
            assert!(extract_zip(&archive, &out).is_err(), "{target}");
        }
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn the_helper_arguments_are_checked() {
        assert_eq!(run_apply_update(&["1".to_string()]), 2);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_swap_script_leaves_a_folder_that_is_not_its_own() {
        let directory = scratch("swap-foreign");
        let installed = directory.join("Fotogramma.app");
        let old = old_copy(&installed);
        for foreign in ["film.mkv", "Contents/MacOS/film.mkv"] {
            for present in [false, true] {
                let _ = fs::remove_dir_all(&directory);
                let staging = directory.join(".fotogramma-update");
                let staged = staging.join("Fotogramma.app");
                fs::create_dir_all(&staged).unwrap();
                if present {
                    fs::create_dir_all(&installed).unwrap();
                }
                let mine = old.join(foreign);
                fs::create_dir_all(mine.parent().unwrap()).unwrap();
                fs::write(&mine, "mine").unwrap();
                let target = InstallTarget {
                    path: installed.clone(),
                };
                run_script(&target, &staged);
                assert_eq!(fs::read_to_string(&mine).unwrap(), "mine");
            }
        }
        let _ = fs::remove_dir_all(&directory);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_failed_swap_keeps_the_installed_copy() {
        let directory = scratch("swap-fail");
        let (target, staging, staged) = make_staging(&directory);
        make_copy(&target.path, "old");
        // The new copy cannot leave its folder, so the second move fails and
        // the first one must be undone.
        use std::os::unix::fs::PermissionsExt;
        let allow = |mode| fs::set_permissions(&staging, fs::Permissions::from_mode(mode));
        fs::write(staging.join("swap.sh"), SWAP_SCRIPT).unwrap();
        allow(0o555).unwrap();
        run_script(&target, &staged);
        allow(0o755).unwrap();
        assert_eq!(version_of(&target.path), "old");
        assert!(!old_copy(&target.path).exists());
        // Something else has taken the place of the new copy, or its folder
        // is not the one of the update: nothing moves.
        for unmarked in [false, true] {
            let _ = fs::remove_dir_all(&staging);
            make_staging(&directory);
            let film = if unmarked {
                fs::remove_file(staging.join(STAGING_MARK)).unwrap();
                staged.join("Contents/MacOS/fotogramma")
            } else {
                fs::remove_dir_all(&staged).unwrap();
                put_film(&staged, "film.mkv")
            };
            run_script(&target, &staged);
            assert_eq!(version_of(&target.path), "old");
            assert!(film.exists() && !old_copy(&target.path).exists());
        }
        // Without a new copy the folder goes.
        let _ = fs::remove_dir_all(&staging);
        make_staging(&directory);
        fs::remove_dir_all(&staged).unwrap();
        run_script(&target, &staged);
        assert_eq!(version_of(&target.path), "old");
        assert!(!old_copy(&target.path).exists() && !staging.exists());
        let _ = fs::remove_dir_all(&directory);
    }

    /// Talks to the real GitHub API: `cargo test -p fotogramma-core live -- --ignored`.
    #[test]
    #[ignore]
    fn live_check_against_github() {
        let release = check("0.0.1").unwrap().expect("a release newer than 0.0.1");
        println!("{} package: {:?}", release.tag, release.package);
        assert!(release.page_url.starts_with("https://github.com/"));
        assert!(check("999.0.0").unwrap().is_none());
    }

    /// Stage and swap a real package: `FOTOGRAMMA_TEST_ZIP=dist/Fotogramma-Darwin-arm64.zip
    /// cargo test -p fotogramma-core real_package -- --ignored` (macOS).
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn real_package_stages_and_swaps() {
        let zip = PathBuf::from(std::env::var("FOTOGRAMMA_TEST_ZIP").expect("FOTOGRAMMA_TEST_ZIP"));
        let directory = scratch("real");
        let installed = directory.join("Fotogramma.app");
        fs::create_dir_all(installed.join("Contents")).unwrap();
        fs::write(installed.join("Contents/old"), "old").unwrap();
        let target = InstallTarget {
            path: installed.clone(),
        };
        let staged = stage(&zip, &target).expect("stage the real package");
        assert!(staged.join("Contents/MacOS/fotogramma").is_file());
        spawn_swap(&target, &staged, 999_999, false).unwrap();
        for _ in 0..200 {
            if !directory.join(".fotogramma-update").exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(installed.join("Contents/MacOS/fotogramma").is_file());
        assert!(!installed.join("Contents/old").exists());
        let status = Command::new("codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(&installed)
            .status()
            .unwrap();
        assert!(status.success());
        let _ = fs::remove_dir_all(&directory);
    }
}
