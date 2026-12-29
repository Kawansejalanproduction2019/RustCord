//! Opt-in installer core for a local whisper.cpp engine (meeting transcript).
//!
//! Nothing here downloads on its own: [`install`] needs a [`Consent`] token
//! that only [`InstallPlan::grant_consent`] mints, and the UI must call that
//! from the user's explicit confirmation after showing
//! [`InstallPlan::consent_text`]. The network and the zip reader are injected
//! traits ([`DownloadTransport`], [`ZipExtractor`]) so the app wires reqwest
//! and its zip implementation while this core stays testable offline.
//!
//! Both artifacts are pinned by URL, exact size and SHA-256. Downloads land
//! in `<name>.part`, are size-capped while streaming, hash-verified, and only
//! renamed into place at the end; the manifest is written last and is the
//! commit marker [`is_installed`] checks (file sizes included).

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use sha2::{Digest, Sha256};

/// whisper.cpp release archive (Windows x64), pinned.
pub const BINARY_URL: &str =
    "https://github.com/ggml-org/whisper.cpp/releases/download/b5907/whisper-bin-x64.zip";
pub const BINARY_SIZE: u64 = 9_168_428;
pub const BINARY_SHA256: &str = "ecca07b277d943e9b9f4712856a144b857271a6b333104e511e1988e80db582b";
pub const BINARY_FILE_NAME: &str = "whisper-bin-x64.zip";

/// Quantized whisper small model (ggml q5_1), pinned to a Hugging Face commit.
pub const MODEL_URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-small-q5_1.bin";
pub const MODEL_SIZE: u64 = 190_085_487;
pub const MODEL_SHA256: &str = "ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb";
pub const MODEL_FILE_NAME: &str = "ggml-small-q5_1.bin";

pub const WHISPER_CLI_FILE_NAME: &str = "whisper-cli.exe";
pub const MANIFEST_FILE_NAME: &str = "whisper-install.txt";
const MANIFEST_VERSION: u32 = 1;
/// The only directory inside the release zip whose files may be installed.
const ZIP_RELEASE_DIR: &str = "Release";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactId {
    BinaryZip,
    Model,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    pub id: ArtifactId,
    /// Human name for consent/progress text.
    pub name: String,
    pub url: String,
    pub file_name: String,
    pub size_bytes: u64,
    /// Lowercase hex SHA-256 of the exact bytes at `url`.
    pub sha256: String,
    pub license: String,
}

pub fn binary_artifact() -> Artifact {
    Artifact {
        id: ArtifactId::BinaryZip,
        name: "whisper.cpp b5907 (Windows x64)".to_string(),
        url: BINARY_URL.to_string(),
        file_name: BINARY_FILE_NAME.to_string(),
        size_bytes: BINARY_SIZE,
        sha256: BINARY_SHA256.to_string(),
        license: "MIT".to_string(),
    }
}

pub fn model_artifact() -> Artifact {
    Artifact {
        id: ArtifactId::Model,
        name: "Whisper small model, quantized q5_1 (ggml)".to_string(),
        url: MODEL_URL.to_string(),
        file_name: MODEL_FILE_NAME.to_string(),
        size_bytes: MODEL_SIZE,
        sha256: MODEL_SHA256.to_string(),
        license: "MIT".to_string(),
    }
}

/// What will be installed where. Building a plan downloads nothing.
#[derive(Debug, Clone)]
pub struct InstallPlan {
    pub install_dir: PathBuf,
    pub binary: Artifact,
    pub model: Artifact,
}

impl InstallPlan {
    /// The pinned plan for `install_dir`.
    pub fn new(install_dir: impl Into<PathBuf>) -> Self {
        Self {
            install_dir: install_dir.into(),
            binary: binary_artifact(),
            model: model_artifact(),
        }
    }

    /// Alternate pins (tests, or a future pin bump reviewed as a pair).
    pub fn custom(install_dir: impl Into<PathBuf>, binary: Artifact, model: Artifact) -> Self {
        Self {
            install_dir: install_dir.into(),
            binary,
            model,
        }
    }

    pub fn total_download_bytes(&self) -> u64 {
        self.binary.size_bytes + self.model.size_bytes
    }

    /// Text the UI shows before asking. States size, sources, license,
    /// destination, and that nothing has downloaded yet.
    pub fn consent_text(&self) -> String {
        let total = self.total_download_bytes();
        format!(
            "Download a local transcription engine?\n\n\
             RustCord can transcribe meetings on this PC with whisper.cpp. \
             That needs two downloads, {} in total:\n\n\
             - {} - {} ({})\n  {}\n\
             - {} - {} ({})\n  {}\n\n\
             Both are MIT-licensed. They are verified against pinned SHA-256 \
             hashes and installed into:\n{}\n\n\
             Nothing downloads until you confirm. Transcription itself runs \
             entirely on this PC; no audio is uploaded. You can cancel during \
             the download, and deleting that folder removes the engine.",
            format_bytes(total),
            self.binary.name,
            format_bytes(self.binary.size_bytes),
            self.binary.license,
            self.binary.url,
            self.model.name,
            format_bytes(self.model.size_bytes),
            self.model.license,
            self.model.url,
            self.install_dir.display(),
        )
    }

    /// Mint the consent token [`install`] requires. Call only from the
    /// user's explicit confirmation of [`Self::consent_text`].
    pub fn grant_consent(&self) -> Consent {
        Consent(())
    }
}

/// Proof the user confirmed. Only [`InstallPlan::grant_consent`] creates one.
#[derive(Debug)]
pub struct Consent(());

/// Shared cancellation flag: the UI keeps a clone, the installer polls it
/// between chunks and phases.
#[derive(Debug, Clone, Default)]
pub struct CancelFlag(Arc<AtomicBool>);

impl CancelFlag {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallState {
    AwaitingConsent,
    Downloading { artifact: ArtifactId },
    Verifying { artifact: ArtifactId },
    Extracting,
    Installing,
    Done,
    Cancelled,
    Failed { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub state: InstallState,
    /// Bytes received for the artifact currently downloading (0 otherwise).
    pub artifact_downloaded: u64,
    pub artifact_total: u64,
    /// Bytes received across both artifacts, against the plan total.
    pub downloaded: u64,
    pub total: u64,
}

impl Progress {
    /// 0.0..=1.0 across the whole download.
    pub fn fraction(&self) -> f64 {
        if self.total == 0 {
            return 1.0;
        }
        (self.downloaded as f64 / self.total as f64).clamp(0.0, 1.0)
    }
}

/// Network, injected by the app (reqwest). Implementations stream `artifact`
/// into `sink` chunk by chunk, stop promptly when `cancel` is set, and
/// return `Err(message)` for transport failures. Returning `Ok` means the
/// body ended; size and hash are verified by the core, not the transport.
pub trait DownloadTransport {
    fn download(
        &mut self,
        artifact: &Artifact,
        cancel: &CancelFlag,
        sink: &mut dyn FnMut(&[u8]) -> Result<(), InstallError>,
    ) -> Result<(), String>;
}

/// Zip reading, injected by the app. `extract` must write each planned entry
/// to its `part_dest` and nowhere else; the core renames parts into place.
pub trait ZipExtractor {
    fn list_entries(&mut self, zip_path: &Path) -> Result<Vec<String>, String>;
    fn extract(
        &mut self,
        zip_path: &Path,
        entries: &[ExtractEntry],
        cancel: &CancelFlag,
    ) -> Result<(), String>;
}

/// One allowlisted zip entry and where it lands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractEntry {
    /// Entry name exactly as stored in the zip.
    pub entry_name: String,
    /// Final installed path (install dir + basename).
    pub dest: PathBuf,
    /// Staging path the extractor writes; renamed to `dest` on commit.
    pub part_dest: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledPaths {
    pub dir: PathBuf,
    pub whisper_cli: PathBuf,
    pub model: PathBuf,
    pub manifest: PathBuf,
    /// DLLs recorded in the manifest (empty when no manifest is readable).
    pub dlls: Vec<PathBuf>,
}

/// Where an install in `dir` lives, whether or not it is complete.
pub fn installed_paths(dir: &Path) -> InstalledPaths {
    let dlls = read_manifest(dir)
        .map(|m| {
            m.files
                .keys()
                .filter(|name| name.to_ascii_lowercase().ends_with(".dll"))
                .map(|name| dir.join(name))
                .collect()
        })
        .unwrap_or_default();
    InstalledPaths {
        dir: dir.to_path_buf(),
        whisper_cli: dir.join(WHISPER_CLI_FILE_NAME),
        model: dir.join(MODEL_FILE_NAME),
        manifest: dir.join(MANIFEST_FILE_NAME),
        dlls,
    }
}

/// True only when the manifest matches the current pins and every recorded
/// file (exe, DLLs, model) exists at its recorded size.
pub fn is_installed(dir: &Path) -> bool {
    check_installed(dir).is_ok()
}

/// [`is_installed`] with the reason, for UI diagnostics.
pub fn check_installed(dir: &Path) -> Result<InstalledPaths, InstallError> {
    let manifest = read_manifest(dir).ok_or_else(|| InstallError::NotInstalled {
        reason: "no readable install manifest".to_string(),
    })?;
    if manifest.binary_sha256 != BINARY_SHA256 || manifest.model_sha256 != MODEL_SHA256 {
        return Err(InstallError::NotInstalled {
            reason: "installed pins differ from the current pins".to_string(),
        });
    }
    for required in [WHISPER_CLI_FILE_NAME, MODEL_FILE_NAME] {
        if !manifest.files.contains_key(required) {
            return Err(InstallError::NotInstalled {
                reason: format!("manifest does not record {required}"),
            });
        }
    }
    if manifest.files.get(MODEL_FILE_NAME) != Some(&MODEL_SIZE) {
        return Err(InstallError::NotInstalled {
            reason: "manifest model size differs from the pin".to_string(),
        });
    }
    for (name, size) in &manifest.files {
        let path = dir.join(name);
        let actual =
            fs::metadata(&path)
                .map(|m| m.len())
                .map_err(|e| InstallError::NotInstalled {
                    reason: format!("{name} unreadable: {e}"),
                })?;
        if actual != *size || actual == 0 {
            return Err(InstallError::NotInstalled {
                reason: format!("{name} is {actual} bytes, manifest says {size}"),
            });
        }
    }
    Ok(installed_paths(dir))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallError {
    Cancelled,
    Transport {
        artifact: ArtifactId,
        message: String,
    },
    Extract {
        message: String,
    },
    Io {
        path: PathBuf,
        message: String,
    },
    SizeMismatch {
        artifact: ArtifactId,
        expected: u64,
        actual: u64,
    },
    HashMismatch {
        artifact: ArtifactId,
        expected: String,
        actual: String,
    },
    /// A zip entry tried to escape the install dir or is otherwise unsafe.
    UnsafeEntry {
        entry: String,
        reason: String,
    },
    MissingEntry {
        entry: String,
    },
    DuplicateEntry {
        entry: String,
    },
    NotInstalled {
        reason: String,
    },
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => write!(f, "install cancelled"),
            Self::Transport { message, .. } => write!(f, "download failed: {message}"),
            Self::Extract { message } => write!(f, "extraction failed: {message}"),
            Self::Io { path, message } => write!(f, "{}: {message}", path.display()),
            Self::SizeMismatch {
                expected, actual, ..
            } => {
                write!(f, "size mismatch: expected {expected} bytes, got {actual}")
            }
            Self::HashMismatch {
                expected, actual, ..
            } => {
                write!(f, "SHA-256 mismatch: expected {expected}, got {actual}")
            }
            Self::UnsafeEntry { entry, reason } => {
                write!(f, "unsafe zip entry {entry:?}: {reason}")
            }
            Self::MissingEntry { entry } => write!(f, "zip is missing {entry}"),
            Self::DuplicateEntry { entry } => write!(f, "duplicate zip entry for {entry}"),
            Self::NotInstalled { reason } => write!(f, "not installed: {reason}"),
        }
    }
}

impl std::error::Error for InstallError {}

fn io_err(path: &Path, e: &io::Error) -> InstallError {
    InstallError::Io {
        path: path.to_path_buf(),
        message: e.to_string(),
    }
}

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Verify a file on disk against an artifact pin (exact size, then hash).
pub fn verify_file(path: &Path, artifact: &Artifact) -> Result<(), InstallError> {
    let mut file = File::open(path).map_err(|e| io_err(path, &e))?;
    let mut hasher = Sha256::new();
    let mut actual: u64 = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| io_err(path, &e))?;
        if n == 0 {
            break;
        }
        actual += n as u64;
        hasher.update(&buf[..n]);
    }
    if actual != artifact.size_bytes {
        return Err(InstallError::SizeMismatch {
            artifact: artifact.id,
            expected: artifact.size_bytes,
            actual,
        });
    }
    let digest = format!("{:x}", hasher.finalize());
    if digest != artifact.sha256.to_ascii_lowercase() {
        return Err(InstallError::HashMismatch {
            artifact: artifact.id,
            expected: artifact.sha256.clone(),
            actual: digest,
        });
    }
    Ok(())
}

/// Plan extraction of a release zip into `dir`.
///
/// Only `Release/whisper-cli.exe` and `Release/*.dll` are installed
/// (flattened into `dir`); every other entry is skipped. Any entry that is
/// absolute, carries a drive/UNC prefix, or contains a `..` segment (with
/// either separator) rejects the whole plan, even one that would be
/// skipped: a pinned archive has no business containing it.
pub fn plan_extraction(
    entry_names: &[String],
    dir: &Path,
) -> Result<Vec<ExtractEntry>, InstallError> {
    let mut planned: Vec<ExtractEntry> = Vec::new();
    let mut seen: BTreeMap<String, ()> = BTreeMap::new();
    for raw in entry_names {
        let normalized = raw.replace('\\', "/");
        validate_entry_name(raw, &normalized)?;
        if normalized.ends_with('/') {
            continue; // directory entry
        }
        let Some(rest) = normalized.strip_prefix(&format!("{ZIP_RELEASE_DIR}/")) else {
            continue;
        };
        if rest.contains('/') {
            continue; // nested under Release/: not allowlisted
        }
        let lower = rest.to_ascii_lowercase();
        let allowlisted = lower == WHISPER_CLI_FILE_NAME || lower.ends_with(".dll");
        if !allowlisted || rest.is_empty() || rest.starts_with('.') {
            continue;
        }
        if seen.insert(lower.clone(), ()).is_some() {
            return Err(InstallError::DuplicateEntry { entry: raw.clone() });
        }
        // Keep the archive's own casing for DLLs; the exe name is canonical.
        let file_name = if lower == WHISPER_CLI_FILE_NAME {
            WHISPER_CLI_FILE_NAME.to_string()
        } else {
            rest.to_string()
        };
        planned.push(ExtractEntry {
            entry_name: raw.clone(),
            dest: dir.join(&file_name),
            part_dest: dir.join(format!(".{file_name}.part")),
        });
    }
    if !planned.iter().any(|e| {
        e.dest
            .file_name()
            .is_some_and(|n| n == WHISPER_CLI_FILE_NAME)
    }) {
        return Err(InstallError::MissingEntry {
            entry: format!("{ZIP_RELEASE_DIR}/{WHISPER_CLI_FILE_NAME}"),
        });
    }
    // Exe first, then DLLs by name: deterministic commit and manifest order.
    planned.sort_by(|a, b| a.dest.cmp(&b.dest));
    planned.sort_by_key(|e| {
        e.dest
            .file_name()
            .is_some_and(|n| n != WHISPER_CLI_FILE_NAME)
    });
    Ok(planned)
}

fn validate_entry_name(raw: &str, normalized: &str) -> Result<(), InstallError> {
    let unsafe_entry = |reason: &str| InstallError::UnsafeEntry {
        entry: raw.to_string(),
        reason: reason.to_string(),
    };
    if normalized.is_empty() {
        return Err(unsafe_entry("empty name"));
    }
    if normalized.starts_with('/') {
        return Err(unsafe_entry("absolute path"));
    }
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return Err(unsafe_entry("drive-qualified path"));
    }
    if normalized.split('/').any(|seg| seg == "..") {
        return Err(unsafe_entry("parent-directory traversal"));
    }
    if normalized.contains('\0') {
        return Err(unsafe_entry("NUL byte in name"));
    }
    Ok(())
}

/// Run the install: download + verify both artifacts, extract the allowlist
/// to staging files, then rename everything into place with the manifest
/// last. On cancel or error, staging `.part` files are removed and any
/// previous install is left as it was (renames happen only at commit).
pub fn install(
    plan: &InstallPlan,
    _consent: Consent,
    transport: &mut dyn DownloadTransport,
    extractor: &mut dyn ZipExtractor,
    cancel: &CancelFlag,
    progress: &mut dyn FnMut(&Progress),
) -> Result<InstalledPaths, InstallError> {
    let total = plan.total_download_bytes();
    let mut report =
        |state: InstallState, artifact_downloaded: u64, artifact_total: u64, downloaded: u64| {
            progress(&Progress {
                state,
                artifact_downloaded,
                artifact_total,
                downloaded,
                total,
            });
        };
    let result = install_inner(plan, transport, extractor, cancel, &mut report);
    match &result {
        Ok(_) => report(InstallState::Done, 0, 0, total),
        Err(InstallError::Cancelled) => report(InstallState::Cancelled, 0, 0, 0),
        Err(e) => report(
            InstallState::Failed {
                reason: e.to_string(),
            },
            0,
            0,
            0,
        ),
    }
    result
}

fn install_inner(
    plan: &InstallPlan,
    transport: &mut dyn DownloadTransport,
    extractor: &mut dyn ZipExtractor,
    cancel: &CancelFlag,
    report: &mut dyn FnMut(InstallState, u64, u64, u64),
) -> Result<InstalledPaths, InstallError> {
    let dir = &plan.install_dir;
    fs::create_dir_all(dir).map_err(|e| io_err(dir, &e))?;
    check_cancel(cancel)?;

    // 1. Binary zip -> verified staging file (deleted after extraction).
    let zip_part = dir.join(format!(".{}.part", plan.binary.file_name));
    let mut done_bytes = 0u64;
    download_verified(
        plan,
        &plan.binary,
        &zip_part,
        transport,
        cancel,
        report,
        done_bytes,
    )
    .inspect_err(|_| remove_quietly(&zip_part))?;
    done_bytes += plan.binary.size_bytes;

    // 2. Plan + extract the allowlist into staging files.
    let entries = extractor
        .list_entries(&zip_part)
        .map_err(|message| InstallError::Extract { message })
        .inspect_err(|_| remove_quietly(&zip_part))?;
    let planned = plan_extraction(&entries, dir).inspect_err(|_| remove_quietly(&zip_part))?;
    report(InstallState::Extracting, 0, 0, done_bytes);
    let extract_result = extractor
        .extract(&zip_part, &planned, cancel)
        .map_err(|message| InstallError::Extract { message });
    remove_quietly(&zip_part);
    if let Err(e) = extract_result {
        cleanup_parts(&planned);
        return Err(if cancel.is_cancelled() {
            InstallError::Cancelled
        } else {
            e
        });
    }
    for entry in &planned {
        let ok = fs::metadata(&entry.part_dest).is_ok_and(|m| m.is_file() && m.len() > 0);
        if !ok {
            cleanup_parts(&planned);
            return Err(InstallError::Extract {
                message: format!("extractor did not produce {}", entry.entry_name),
            });
        }
    }
    if let Err(e) = check_cancel(cancel) {
        cleanup_parts(&planned);
        return Err(e);
    }

    // 3. Model -> verified staging file.
    let model_part = dir.join(format!(".{}.part", plan.model.file_name));
    if let Err(e) = download_verified(
        plan,
        &plan.model,
        &model_part,
        transport,
        cancel,
        report,
        done_bytes,
    ) {
        remove_quietly(&model_part);
        cleanup_parts(&planned);
        return Err(e);
    }

    // 4. Commit: rename staged files into place, manifest last.
    report(InstallState::Installing, 0, 0, plan.total_download_bytes());
    let mut files: BTreeMap<String, u64> = BTreeMap::new();
    for entry in &planned {
        let size = fs::metadata(&entry.part_dest).map(|m| m.len()).unwrap_or(0);
        if let Err(e) = rename_into_place(&entry.part_dest, &entry.dest) {
            cleanup_parts(&planned);
            remove_quietly(&model_part);
            return Err(e);
        }
        if let Some(name) = entry.dest.file_name().and_then(|n| n.to_str()) {
            files.insert(name.to_string(), size);
        }
    }
    let model_dest = dir.join(MODEL_FILE_NAME);
    if let Err(e) = rename_into_place(&model_part, &model_dest) {
        remove_quietly(&model_part);
        return Err(e);
    }
    files.insert(MODEL_FILE_NAME.to_string(), plan.model.size_bytes);

    // Drop DLLs a previous install recorded that this one no longer ships.
    if let Some(old) = read_manifest(dir) {
        for name in old.files.keys() {
            if !files.contains_key(name) && name.to_ascii_lowercase().ends_with(".dll") {
                remove_quietly(&dir.join(name));
            }
        }
    }

    let manifest = Manifest {
        binary_sha256: plan.binary.sha256.clone(),
        model_sha256: plan.model.sha256.clone(),
        files,
    };
    let manifest_part = dir.join(format!(".{MANIFEST_FILE_NAME}.part"));
    fs::write(&manifest_part, manifest.render()).map_err(|e| io_err(&manifest_part, &e))?;
    rename_into_place(&manifest_part, &dir.join(MANIFEST_FILE_NAME))?;

    Ok(installed_paths(dir))
}

/// Stream one artifact into `part_path`, capping at the pinned size, then
/// verify size + SHA-256 of what landed.
fn download_verified(
    _plan: &InstallPlan,
    artifact: &Artifact,
    part_path: &Path,
    transport: &mut dyn DownloadTransport,
    cancel: &CancelFlag,
    report: &mut dyn FnMut(InstallState, u64, u64, u64),
    already_done: u64,
) -> Result<(), InstallError> {
    check_cancel(cancel)?;
    report(
        InstallState::Downloading {
            artifact: artifact.id,
        },
        0,
        artifact.size_bytes,
        already_done,
    );
    let mut file = File::create(part_path).map_err(|e| io_err(part_path, &e))?;
    let mut received: u64 = 0;
    let mut sink_error: Option<InstallError> = None;
    {
        let mut sink = |chunk: &[u8]| -> Result<(), InstallError> {
            if cancel.is_cancelled() {
                return Err(InstallError::Cancelled);
            }
            received += chunk.len() as u64;
            if received > artifact.size_bytes {
                return Err(InstallError::SizeMismatch {
                    artifact: artifact.id,
                    expected: artifact.size_bytes,
                    actual: received,
                });
            }
            file.write_all(chunk).map_err(|e| io_err(part_path, &e))?;
            report(
                InstallState::Downloading {
                    artifact: artifact.id,
                },
                received,
                artifact.size_bytes,
                already_done + received,
            );
            Ok(())
        };
        // A sink error (cancel / oversize / disk) outranks the transport's
        // own report of the same abort.
        let mut recording_sink = |chunk: &[u8]| -> Result<(), InstallError> {
            match sink(chunk) {
                Ok(()) => Ok(()),
                Err(e) => {
                    let recorded = e.clone();
                    sink_error = Some(e);
                    Err(recorded)
                }
            }
        };
        if let Err(message) = transport.download(artifact, cancel, &mut recording_sink) {
            if let Some(e) = sink_error.take() {
                return Err(e);
            }
            if cancel.is_cancelled() {
                return Err(InstallError::Cancelled);
            }
            return Err(InstallError::Transport {
                artifact: artifact.id,
                message,
            });
        }
    }
    if let Some(e) = sink_error {
        return Err(e);
    }
    file.flush().map_err(|e| io_err(part_path, &e))?;
    drop(file);
    check_cancel(cancel)?;
    report(
        InstallState::Verifying {
            artifact: artifact.id,
        },
        received,
        artifact.size_bytes,
        already_done + received,
    );
    verify_file(part_path, artifact)
}

fn check_cancel(cancel: &CancelFlag) -> Result<(), InstallError> {
    if cancel.is_cancelled() {
        Err(InstallError::Cancelled)
    } else {
        Ok(())
    }
}

/// Rename a staging file over its destination. Windows rename refuses to
/// replace, so an existing destination is removed first.
fn rename_into_place(part: &Path, dest: &Path) -> Result<(), InstallError> {
    if dest.exists() {
        fs::remove_file(dest).map_err(|e| io_err(dest, &e))?;
    }
    fs::rename(part, dest).map_err(|e| io_err(dest, &e))
}

fn remove_quietly(path: &Path) {
    let _ = fs::remove_file(path);
}

fn cleanup_parts(planned: &[ExtractEntry]) {
    for entry in planned {
        remove_quietly(&entry.part_dest);
    }
}

fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB ({bytes} bytes)", bytes as f64 / MIB)
    } else if bytes >= 1024 {
        format!("{:.1} KiB ({bytes} bytes)", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} bytes")
    }
}

#[derive(Debug)]
struct Manifest {
    binary_sha256: String,
    model_sha256: String,
    files: BTreeMap<String, u64>,
}

impl Manifest {
    fn render(&self) -> String {
        let mut out = format!(
            "version={MANIFEST_VERSION}\nbinary_sha256={}\nmodel_sha256={}\n",
            self.binary_sha256, self.model_sha256
        );
        for (name, size) in &self.files {
            out.push_str(&format!("file={name}:{size}\n"));
        }
        out
    }
}

fn read_manifest(dir: &Path) -> Option<Manifest> {
    let text = fs::read_to_string(dir.join(MANIFEST_FILE_NAME)).ok()?;
    let mut binary_sha256 = None;
    let mut model_sha256 = None;
    let mut files = BTreeMap::new();
    for line in text.lines() {
        let (key, value) = line.split_once('=')?;
        match key {
            "version" => {
                if value.parse::<u32>().ok()? != MANIFEST_VERSION {
                    return None;
                }
            }
            "binary_sha256" => binary_sha256 = Some(value.to_string()),
            "model_sha256" => model_sha256 = Some(value.to_string()),
            "file" => {
                let (name, size) = value.rsplit_once(':')?;
                // Basenames only: a tampered manifest must not point outside.
                if name.is_empty()
                    || name.contains('/')
                    || name.contains('\\')
                    || name == ".."
                    || name.starts_with('.')
                {
                    return None;
                }
                files.insert(name.to_string(), size.parse::<u64>().ok()?);
            }
            _ => return None,
        }
    }
    Some(Manifest {
        binary_sha256: binary_sha256?,
        model_sha256: model_sha256?,
        files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rencord-whisper-install-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn artifact(id: ArtifactId, file_name: &str, bytes: &[u8]) -> Artifact {
        Artifact {
            id,
            name: file_name.to_string(),
            url: format!("https://example.invalid/{file_name}"),
            file_name: file_name.to_string(),
            size_bytes: bytes.len() as u64,
            sha256: sha256_hex(bytes),
            license: "MIT".to_string(),
        }
    }

    /// Serves fixed bytes per artifact id, in small chunks.
    struct FakeTransport {
        zip: Vec<u8>,
        model: Vec<u8>,
        fail_on: Option<ArtifactId>,
        cancel_after_first_chunk: bool,
    }

    impl DownloadTransport for FakeTransport {
        fn download(
            &mut self,
            artifact: &Artifact,
            cancel: &CancelFlag,
            sink: &mut dyn FnMut(&[u8]) -> Result<(), InstallError>,
        ) -> Result<(), String> {
            if self.fail_on == Some(artifact.id) {
                return Err("connection reset".to_string());
            }
            let bytes = match artifact.id {
                ArtifactId::BinaryZip => &self.zip,
                ArtifactId::Model => &self.model,
            };
            for (i, chunk) in bytes.chunks(4).enumerate() {
                sink(chunk).map_err(|e| e.to_string())?;
                if self.cancel_after_first_chunk && i == 0 {
                    cancel.cancel();
                }
            }
            Ok(())
        }
    }

    /// Lists fixed entries; writes deterministic content to each part_dest.
    struct FakeExtractor {
        entries: Vec<String>,
    }

    impl ZipExtractor for FakeExtractor {
        fn list_entries(&mut self, _zip_path: &Path) -> Result<Vec<String>, String> {
            Ok(self.entries.clone())
        }
        fn extract(
            &mut self,
            _zip_path: &Path,
            entries: &[ExtractEntry],
            _cancel: &CancelFlag,
        ) -> Result<(), String> {
            for entry in entries {
                fs::write(&entry.part_dest, format!("bytes-of-{}", entry.entry_name))
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        }
    }

    fn fake_plan(dir: &Path, zip: &[u8], model: &[u8]) -> InstallPlan {
        // Model file name must be the canonical one for installed_paths.
        let mut model_artifact = artifact(ArtifactId::Model, MODEL_FILE_NAME, model);
        model_artifact.name = "model".to_string();
        InstallPlan::custom(
            dir.to_path_buf(),
            artifact(ArtifactId::BinaryZip, BINARY_FILE_NAME, zip),
            model_artifact,
        )
    }

    fn run(
        plan: &InstallPlan,
        transport: &mut FakeTransport,
        extractor: &mut FakeExtractor,
        cancel: &CancelFlag,
    ) -> (Result<InstalledPaths, InstallError>, Vec<Progress>) {
        let mut seen: Vec<Progress> = Vec::new();
        let result = install(
            plan,
            plan.grant_consent(),
            transport,
            extractor,
            cancel,
            &mut |p| seen.push(p.clone()),
        );
        (result, seen)
    }

    #[test]
    fn pins_and_consent_text_state_total_size_and_sources() {
        let plan = InstallPlan::new("/tmp/whisper-here");
        assert_eq!(plan.total_download_bytes(), 199_253_915);
        assert_eq!(plan.binary.size_bytes, BINARY_SIZE);
        assert_eq!(plan.model.size_bytes, MODEL_SIZE);
        let text = plan.consent_text();
        for needle in [
            "199253915 bytes",
            BINARY_URL,
            MODEL_URL,
            "MIT",
            "/tmp/whisper-here",
            "Nothing downloads until you confirm",
        ] {
            assert!(
                text.contains(needle),
                "consent text missing {needle:?}:\n{text}"
            );
        }
    }

    #[test]
    fn extraction_plan_allowlists_release_exe_and_dlls_only() {
        let dir = Path::new("/install");
        let entries: Vec<String> = [
            "Release/",
            "Release/whisper-cli.exe",
            "Release/whisper.dll",
            "Release/ggml.dll",
            "Release/whisper-server.exe",
            "Release/README.md",
            "Release/nested/evil.dll",
            "bin/whisper-cli.exe",
            "ggml-small.bin",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let planned = plan_extraction(&entries, dir).unwrap();
        let dests: Vec<String> = planned
            .iter()
            .map(|e| e.dest.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(dests, ["whisper-cli.exe", "ggml.dll", "whisper.dll"]);
        assert!(planned.iter().all(|e| e.dest.parent() == Some(dir)));
        assert!(planned[0].part_dest.ends_with(".whisper-cli.exe.part"));
    }

    #[test]
    fn extraction_plan_rejects_traversal_absolute_and_duplicates() {
        let dir = Path::new("/install");
        for bad in [
            "../evil.dll",
            "Release/../../evil.dll",
            "Release\\..\\..\\evil.dll",
            "/Release/whisper-cli.exe",
            "C:/Release/whisper-cli.exe",
            "C:\\Release\\whisper-cli.exe",
        ] {
            let entries = vec!["Release/whisper-cli.exe".to_string(), bad.to_string()];
            assert!(
                matches!(
                    plan_extraction(&entries, dir),
                    Err(InstallError::UnsafeEntry { .. })
                ),
                "accepted {bad:?}"
            );
        }
        let dup = vec![
            "Release/whisper-cli.exe".to_string(),
            "Release/WHISPER-CLI.EXE".to_string(),
        ];
        assert!(matches!(
            plan_extraction(&dup, dir),
            Err(InstallError::DuplicateEntry { .. })
        ));
        let missing = vec!["Release/whisper.dll".to_string()];
        assert!(matches!(
            plan_extraction(&missing, dir),
            Err(InstallError::MissingEntry { .. })
        ));
    }

    #[test]
    fn install_happy_path_commits_atomically_and_reports_progress() {
        let dir = temp_dir("happy");
        let zip = b"fake-zip-bytes";
        let model = b"fake-model-bytes-0123456789";
        let plan = fake_plan(&dir, zip, model);
        let mut transport = FakeTransport {
            zip: zip.to_vec(),
            model: model.to_vec(),
            fail_on: None,
            cancel_after_first_chunk: false,
        };
        let mut extractor = FakeExtractor {
            entries: vec![
                "Release/whisper-cli.exe".into(),
                "Release/whisper.dll".into(),
                "Release/whisper-server.exe".into(),
            ],
        };
        let (result, progress) = run(&plan, &mut transport, &mut extractor, &CancelFlag::new());
        let paths = result.unwrap();
        assert_eq!(paths.whisper_cli, dir.join("whisper-cli.exe"));
        assert_eq!(paths.model, dir.join(MODEL_FILE_NAME));
        assert_eq!(paths.dlls, vec![dir.join("whisper.dll")]);
        assert_eq!(fs::read(&paths.model).unwrap(), model);
        assert!(paths.whisper_cli.exists());
        // No staging files survive a successful install.
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".part"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers: {leftovers:?}");
        // State machine walked download -> extract -> install -> done.
        let states: Vec<&InstallState> = progress.iter().map(|p| &p.state).collect();
        assert!(states.contains(&&InstallState::Extracting));
        assert!(states.contains(&&InstallState::Installing));
        assert_eq!(states.last(), Some(&&InstallState::Done));
        assert_eq!(progress.last().unwrap().fraction(), 1.0);
        // Manifest pins are the plan's (fake) pins, so the real-pin check
        // must refuse: is_installed is about the shipped pins only.
        assert!(!is_installed(&dir));
        let manifest = read_manifest(&dir).unwrap();
        assert_eq!(manifest.files[MODEL_FILE_NAME], model.len() as u64);
        assert!(manifest.files.contains_key("whisper.dll"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_installed_checks_manifest_pins_and_sizes() {
        let dir = temp_dir("installed");
        // Hand-build a manifest matching the real pins without 190 MB of model:
        // size check must then fail on the truncated model file.
        fs::write(dir.join(WHISPER_CLI_FILE_NAME), b"exe").unwrap();
        fs::write(dir.join("whisper.dll"), b"dll!").unwrap();
        fs::write(dir.join(MODEL_FILE_NAME), b"tiny").unwrap();
        let manifest = Manifest {
            binary_sha256: BINARY_SHA256.to_string(),
            model_sha256: MODEL_SHA256.to_string(),
            files: BTreeMap::from([
                (WHISPER_CLI_FILE_NAME.to_string(), 3),
                ("whisper.dll".to_string(), 4),
                (MODEL_FILE_NAME.to_string(), MODEL_SIZE),
            ]),
        };
        fs::write(dir.join(MANIFEST_FILE_NAME), manifest.render()).unwrap();
        assert!(!is_installed(&dir), "truncated model must not pass");
        // Sparse file at the exact pinned size passes the size gate.
        let model_file = File::create(dir.join(MODEL_FILE_NAME)).unwrap();
        model_file.set_len(MODEL_SIZE).unwrap();
        drop(model_file);
        assert!(is_installed(&dir));
        assert_eq!(installed_paths(&dir).dlls, vec![dir.join("whisper.dll")]);
        // A missing DLL breaks it again.
        fs::remove_file(dir.join("whisper.dll")).unwrap();
        assert!(!is_installed(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hash_mismatch_and_transport_failure_clean_up_parts() {
        let dir = temp_dir("hash");
        let zip = b"fake-zip-bytes";
        let model = b"fake-model";
        let mut plan = fake_plan(&dir, zip, model);
        plan.binary.sha256 = "0".repeat(64);
        let mut transport = FakeTransport {
            zip: zip.to_vec(),
            model: model.to_vec(),
            fail_on: None,
            cancel_after_first_chunk: false,
        };
        let mut extractor = FakeExtractor { entries: vec![] };
        let (result, progress) = run(&plan, &mut transport, &mut extractor, &CancelFlag::new());
        assert!(matches!(result, Err(InstallError::HashMismatch { .. })));
        assert!(matches!(
            progress.last().unwrap().state,
            InstallState::Failed { .. }
        ));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0, "parts left behind");

        let plan = fake_plan(&dir, zip, model);
        transport.fail_on = Some(ArtifactId::Model);
        extractor.entries = vec!["Release/whisper-cli.exe".into()];
        let (result, _) = run(&plan, &mut transport, &mut extractor, &CancelFlag::new());
        assert!(matches!(
            result,
            Err(InstallError::Transport {
                artifact: ArtifactId::Model,
                ..
            })
        ));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0, "parts left behind");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_mid_download_stops_and_cleans_up() {
        let dir = temp_dir("cancel");
        let zip = b"fake-zip-bytes-long-enough";
        let model = b"fake-model";
        let plan = fake_plan(&dir, zip, model);
        let mut transport = FakeTransport {
            zip: zip.to_vec(),
            model: model.to_vec(),
            fail_on: None,
            cancel_after_first_chunk: true,
        };
        let mut extractor = FakeExtractor { entries: vec![] };
        let (result, progress) = run(&plan, &mut transport, &mut extractor, &CancelFlag::new());
        assert_eq!(result, Err(InstallError::Cancelled));
        assert_eq!(progress.last().unwrap().state, InstallState::Cancelled);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0, "parts left behind");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversize_stream_is_rejected_before_it_fills_disk() {
        let dir = temp_dir("oversize");
        let zip = b"short";
        let model = b"fake-model";
        let plan = fake_plan(&dir, zip, model);
        let mut transport = FakeTransport {
            zip: b"much-longer-than-the-pin".to_vec(),
            model: model.to_vec(),
            fail_on: None,
            cancel_after_first_chunk: false,
        };
        let mut extractor = FakeExtractor { entries: vec![] };
        let (result, _) = run(&plan, &mut transport, &mut extractor, &CancelFlag::new());
        assert!(matches!(
            result,
            Err(InstallError::SizeMismatch {
                artifact: ArtifactId::BinaryZip,
                ..
            })
        ));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0, "parts left behind");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_file_checks_size_then_hash() {
        let dir = temp_dir("verify");
        let path = dir.join("blob.bin");
        fs::write(&path, b"hello").unwrap();
        let good = artifact(ArtifactId::Model, "blob.bin", b"hello");
        assert!(verify_file(&path, &good).is_ok());
        let mut bad_hash = good.clone();
        bad_hash.sha256 = "f".repeat(64);
        assert!(matches!(
            verify_file(&path, &bad_hash),
            Err(InstallError::HashMismatch { .. })
        ));
        let mut bad_size = good;
        bad_size.size_bytes = 4;
        assert!(matches!(
            verify_file(&path, &bad_size),
            Err(InstallError::SizeMismatch { .. })
        ));
        let _ = fs::remove_dir_all(&dir);
    }
}
