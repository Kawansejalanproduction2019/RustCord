//! App-side wiring for the opt-in whisper.cpp install core
//! (`rencord::plugins::whisper_install`): the reqwest download transport
//! and a minimal ZIP reader, injected into `whisper_install::install`.
//!
//! Nothing here runs on its own. The transport only downloads the exact
//! artifact URL the core hands it, after the user confirmed the consent
//! text in the panel (the core requires that consent token before it
//! calls us). The ZIP reader only writes the entries the core planned,
//! each to its planned `part_dest` and nowhere else; entry-name safety
//! (traversal, absolute paths, the `Release/` allowlist) is the core's
//! `plan_extraction`, already applied before `extract` is called.

use rencord::plugins::whisper_install::{
    Artifact, CancelFlag, DownloadTransport, ExtractEntry, InstallError, ZipExtractor,
};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

// ---------------------------------------------------------------------------
// Download transport: reqwest on a current-thread runtime, streamed.
// ---------------------------------------------------------------------------

/// Streams one pinned artifact into the core's sink chunk by chunk.
/// Redirects are followed (GitHub releases and Hugging Face both redirect
/// to their file hosts); the core caps the size while streaming and
/// verifies the SHA-256 afterwards, so a wrong body cannot install.
#[derive(Default)]
pub struct ReqwestTransport;

fn plain(error: reqwest::Error) -> String {
    // No URL in the message: the panel shows this text as-is.
    error.without_url().to_string()
}

impl DownloadTransport for ReqwestTransport {
    fn download(
        &mut self,
        artifact: &Artifact,
        cancel: &CancelFlag,
        sink: &mut dyn FnMut(&[u8]) -> Result<(), InstallError>,
    ) -> Result<(), String> {
        if cancel.is_cancelled() {
            return Err("download cancelled".to_string());
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("could not start the download runtime: {e}"))?;
        // No total timeout: the model is ~190 MB and a slow connection is
        // not an error. Connect is bounded; cancel is checked per chunk.
        let client = reqwest::Client::builder()
            .user_agent("RustCord")
            .connect_timeout(Duration::from_secs(30))
            .build()
            .map_err(plain)?;
        let url = artifact.url.clone();
        runtime.block_on(async {
            let mut answer = client.get(&url).send().await.map_err(plain)?;
            let status = answer.status();
            if !status.is_success() {
                return Err(format!("the server answered {status}"));
            }
            while let Some(chunk) = answer.chunk().await.map_err(plain)? {
                if cancel.is_cancelled() {
                    return Err("download cancelled".to_string());
                }
                // A sink error (cancel, oversize, disk) aborts the
                // download; the core reports its own recorded error.
                sink(&chunk).map_err(|e| e.to_string())?;
            }
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// Minimal ZIP reader: end-of-central-directory + central directory,
// stored and deflate entries only.
// ---------------------------------------------------------------------------

/// Reads the pinned whisper.cpp release zip. Deliberately small: no
/// zip64, no encryption, no methods besides stored (0) and deflate (8) —
/// anything else is an honest error, never a guess. The archive's bytes
/// are already SHA-256-verified by the core before this runs.
#[derive(Default)]
pub struct ZipReader;

const EOCD_SIGNATURE: u32 = 0x0605_4b50;
const CENTRAL_SIGNATURE: u32 = 0x0201_4b50;
const LOCAL_SIGNATURE: u32 = 0x0403_4b50;
const EOCD_LEN: usize = 22;
const CENTRAL_LEN: usize = 46;
const LOCAL_LEN: usize = 30;
/// Longest legal archive comment; the EOCD record sits within this tail.
const MAX_COMMENT: usize = 65_535;

#[derive(Clone, Debug)]
struct CentralEntry {
    name: String,
    flags: u16,
    method: u16,
    compressed_size: u64,
    uncompressed_size: u64,
    local_offset: u64,
}

fn u16_at(bytes: &[u8], at: usize) -> Result<u16, String> {
    bytes
        .get(at..at + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .ok_or_else(|| "zip file is truncated".to_string())
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32, String> {
    bytes
        .get(at..at + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| "zip file is truncated".to_string())
}

/// Parse the central directory. Sizes and offsets come from here (the
/// local headers may carry zeroes when a data descriptor follows the
/// entry data, which this reader tolerates by trusting the directory).
fn read_central_directory(bytes: &[u8]) -> Result<Vec<CentralEntry>, String> {
    if bytes.len() < EOCD_LEN {
        return Err("zip file is too small to be an archive".to_string());
    }
    // Find the end-of-central-directory record, scanning the tail
    // backwards; the record must end exactly at the end of the file.
    let tail_start = bytes.len().saturating_sub(EOCD_LEN + MAX_COMMENT);
    let mut eocd = None;
    for at in (tail_start..=bytes.len() - EOCD_LEN).rev() {
        if u32_at(bytes, at)? != EOCD_SIGNATURE {
            continue;
        }
        let comment_len = u16_at(bytes, at + 20)? as usize;
        if at + EOCD_LEN + comment_len == bytes.len() {
            eocd = Some(at);
            break;
        }
    }
    let eocd = eocd.ok_or_else(|| "zip end-of-central-directory not found".to_string())?;
    let disk = u16_at(bytes, eocd + 4)?;
    let directory_disk = u16_at(bytes, eocd + 6)?;
    let entries_this_disk = u16_at(bytes, eocd + 8)?;
    let entries_total = u16_at(bytes, eocd + 10)?;
    let directory_size = u32_at(bytes, eocd + 12)?;
    let directory_offset = u32_at(bytes, eocd + 16)?;
    if disk != 0 || directory_disk != 0 || entries_this_disk != entries_total {
        return Err("multi-disk zip archives are not supported".to_string());
    }
    if entries_total == 0xFFFF || directory_size == 0xFFFF_FFFF || directory_offset == 0xFFFF_FFFF {
        return Err("zip64 archives are not supported".to_string());
    }
    let directory_start = directory_offset as usize;
    let directory_end = directory_start
        .checked_add(directory_size as usize)
        .filter(|end| *end <= eocd)
        .ok_or_else(|| "zip central directory points outside the file".to_string())?;

    let mut entries = Vec::with_capacity(entries_total as usize);
    let mut at = directory_start;
    for _ in 0..entries_total {
        if at + CENTRAL_LEN > directory_end || u32_at(bytes, at)? != CENTRAL_SIGNATURE {
            return Err("zip central directory is damaged".to_string());
        }
        let flags = u16_at(bytes, at + 8)?;
        let method = u16_at(bytes, at + 10)?;
        let compressed_size = u32_at(bytes, at + 20)?;
        let uncompressed_size = u32_at(bytes, at + 24)?;
        let name_len = u16_at(bytes, at + 28)? as usize;
        let extra_len = u16_at(bytes, at + 30)? as usize;
        let comment_len = u16_at(bytes, at + 32)? as usize;
        let disk_start = u16_at(bytes, at + 34)?;
        let local_offset = u32_at(bytes, at + 42)?;
        if disk_start != 0 {
            return Err("multi-disk zip archives are not supported".to_string());
        }
        if compressed_size == 0xFFFF_FFFF
            || uncompressed_size == 0xFFFF_FFFF
            || local_offset == 0xFFFF_FFFF
        {
            return Err("zip64 archives are not supported".to_string());
        }
        let name_start = at + CENTRAL_LEN;
        let name_end = name_start
            .checked_add(name_len)
            .filter(|end| *end <= directory_end)
            .ok_or_else(|| "zip central directory is damaged".to_string())?;
        let name = std::str::from_utf8(&bytes[name_start..name_end])
            .map_err(|_| "zip entry name is not valid UTF-8".to_string())?
            .to_string();
        entries.push(CentralEntry {
            name,
            flags,
            method,
            compressed_size: u64::from(compressed_size),
            uncompressed_size: u64::from(uncompressed_size),
            local_offset: u64::from(local_offset),
        });
        at = name_end + extra_len + comment_len;
        if at > directory_end {
            return Err("zip central directory is damaged".to_string());
        }
    }
    Ok(entries)
}

/// Where one entry's data starts, from its local header. The local name
/// must match the central name; a mismatch means a crafted archive.
fn entry_data_range(bytes: &[u8], entry: &CentralEntry) -> Result<(usize, usize), String> {
    let at = usize::try_from(entry.local_offset)
        .map_err(|_| "zip entry offset is too large".to_string())?;
    if at + LOCAL_LEN > bytes.len() || u32_at(bytes, at)? != LOCAL_SIGNATURE {
        return Err(format!("zip entry {:?} has no local header", entry.name));
    }
    let name_len = u16_at(bytes, at + 26)? as usize;
    let extra_len = u16_at(bytes, at + 28)? as usize;
    let name_start = at + LOCAL_LEN;
    let name_end = name_start + name_len;
    let local_name = bytes
        .get(name_start..name_end)
        .ok_or_else(|| "zip file is truncated".to_string())?;
    if local_name != entry.name.as_bytes() {
        return Err(format!(
            "zip entry {:?} does not match its local header",
            entry.name
        ));
    }
    let data_start = name_end + extra_len;
    let data_end = data_start
        .checked_add(
            usize::try_from(entry.compressed_size)
                .map_err(|_| "zip entry size is too large".to_string())?,
        )
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| format!("zip entry {:?} runs past the end of the file", entry.name))?;
    Ok((data_start, data_end))
}

/// Write one planned entry to its `part_dest`, verifying the exact
/// uncompressed size. Nothing is written anywhere else.
fn extract_one(
    bytes: &[u8],
    entry: &CentralEntry,
    planned: &ExtractEntry,
    cancel: &CancelFlag,
) -> Result<(), String> {
    if cancel.is_cancelled() {
        return Err("extraction cancelled".to_string());
    }
    // Bit 0: traditional encryption. Bit 6: strong encryption.
    if entry.flags & 0b100_0001 != 0 {
        return Err(format!("zip entry {:?} is encrypted", entry.name));
    }
    if !matches!(entry.method, 0 | 8) {
        return Err(format!(
            "zip entry {:?} uses unsupported compression method {}",
            entry.name, entry.method
        ));
    }
    if entry.method == 0 && entry.compressed_size != entry.uncompressed_size {
        return Err(format!(
            "stored zip entry {:?} has mismatched sizes",
            entry.name
        ));
    }
    let (data_start, data_end) = entry_data_range(bytes, entry)?;
    let data = &bytes[data_start..data_end];
    let mut out = File::create(&planned.part_dest)
        .map_err(|e| format!("could not write {}: {e}", planned.part_dest.display()))?;
    let written = match entry.method {
        0 => {
            if entry.compressed_size != entry.uncompressed_size {
                return Err(format!(
                    "stored zip entry {:?} has mismatched sizes",
                    entry.name
                ));
            }
            let mut written = 0u64;
            for chunk in data.chunks(64 * 1024) {
                if cancel.is_cancelled() {
                    return Err("extraction cancelled".to_string());
                }
                out.write_all(chunk)
                    .map_err(|e| format!("could not write {}: {e}", planned.part_dest.display()))?;
                written += chunk.len() as u64;
            }
            written
        }
        8 => {
            // Raw deflate stream, capped one byte past the declared size
            // so a lying header cannot expand without bound.
            let mut decoder = flate2::read::DeflateDecoder::new(data)
                .take(entry.uncompressed_size.saturating_add(1));
            let mut buffer = [0u8; 64 * 1024];
            let mut written = 0u64;
            loop {
                if cancel.is_cancelled() {
                    return Err("extraction cancelled".to_string());
                }
                let read = decoder
                    .read(&mut buffer)
                    .map_err(|e| format!("zip entry {:?} does not inflate: {e}", entry.name))?;
                if read == 0 {
                    break;
                }
                out.write_all(&buffer[..read])
                    .map_err(|e| format!("could not write {}: {e}", planned.part_dest.display()))?;
                written += read as u64;
            }
            written
        }
        method => {
            return Err(format!(
                "zip entry {:?} uses unsupported compression method {method}",
                entry.name
            ));
        }
    };
    out.flush()
        .map_err(|e| format!("could not write {}: {e}", planned.part_dest.display()))?;
    drop(out);
    if written != entry.uncompressed_size {
        let _ = std::fs::remove_file(&planned.part_dest);
        return Err(format!(
            "zip entry {:?} extracted to {written} bytes, the archive declares {}",
            entry.name, entry.uncompressed_size
        ));
    }
    let on_disk = std::fs::metadata(&planned.part_dest)
        .map(|m| m.len())
        .unwrap_or(0);
    if on_disk != entry.uncompressed_size {
        return Err(format!(
            "{} is {on_disk} bytes on disk, expected {}",
            planned.part_dest.display(),
            entry.uncompressed_size
        ));
    }
    Ok(())
}

fn read_archive(zip_path: &Path) -> Result<Vec<u8>, String> {
    // The pinned binary archive is ~9 MB; reading it whole keeps the
    // parser simple and the core already hash-verified these bytes.
    let mut file =
        File::open(zip_path).map_err(|e| format!("could not open {}: {e}", zip_path.display()))?;
    let len = file
        .seek(SeekFrom::End(0))
        .map_err(|e| format!("could not read {}: {e}", zip_path.display()))?;
    file.seek(SeekFrom::Start(0))
        .map_err(|e| format!("could not read {}: {e}", zip_path.display()))?;
    let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    file.read_to_end(&mut bytes)
        .map_err(|e: io::Error| format!("could not read {}: {e}", zip_path.display()))?;
    Ok(bytes)
}

impl ZipExtractor for ZipReader {
    fn list_entries(&mut self, zip_path: &Path) -> Result<Vec<String>, String> {
        let bytes = read_archive(zip_path)?;
        Ok(read_central_directory(&bytes)?
            .into_iter()
            .map(|entry| entry.name)
            .collect())
    }

    fn extract(
        &mut self,
        zip_path: &Path,
        entries: &[ExtractEntry],
        cancel: &CancelFlag,
    ) -> Result<(), String> {
        let bytes = read_archive(zip_path)?;
        let central = read_central_directory(&bytes)?;
        for planned in entries {
            let mut matches = central
                .iter()
                .filter(|entry| entry.name == planned.entry_name);
            let entry = matches.next().ok_or_else(|| {
                format!(
                    "zip entry {:?} is missing from the archive",
                    planned.entry_name
                )
            })?;
            if matches.next().is_some() {
                return Err(format!(
                    "zip entry {:?} appears more than once",
                    planned.entry_name
                ));
            }
            extract_one(&bytes, entry, planned, cancel)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rencord::plugins::whisper_install::plan_extraction;
    use std::path::PathBuf;

    /// Build a synthetic zip: (name, method, flags, raw data) entries.
    /// Deflate data is compressed here; stored data goes in as-is.
    fn synthetic_zip(entries: &[(&str, u16, u16, &[u8])]) -> Vec<u8> {
        let mut zip = Vec::new();
        let mut central = Vec::new();
        for (name, method, flags, raw) in entries {
            let data: Vec<u8> = if *method == 8 {
                let mut encoder =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(raw).unwrap();
                encoder.finish().unwrap()
            } else {
                raw.to_vec()
            };
            let local_offset = zip.len() as u32;
            zip.extend_from_slice(&LOCAL_SIGNATURE.to_le_bytes());
            zip.extend_from_slice(&20u16.to_le_bytes()); // version needed
            zip.extend_from_slice(&flags.to_le_bytes());
            zip.extend_from_slice(&method.to_le_bytes());
            zip.extend_from_slice(&[0; 4]); // time + date
            zip.extend_from_slice(&[0; 4]); // crc (reader does not check it)
            zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
            zip.extend_from_slice(&(raw.len() as u32).to_le_bytes());
            zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes()); // extra len
            zip.extend_from_slice(name.as_bytes());
            zip.extend_from_slice(&data);

            central.extend_from_slice(&CENTRAL_SIGNATURE.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes()); // version made by
            central.extend_from_slice(&20u16.to_le_bytes()); // version needed
            central.extend_from_slice(&flags.to_le_bytes());
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&[0; 4]);
            central.extend_from_slice(&[0; 4]);
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(raw.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&[0; 6]); // extra + comment + disk start
            central.extend_from_slice(&[0; 6]); // internal + external attrs
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let directory_offset = zip.len() as u32;
        let directory_size = central.len() as u32;
        zip.extend_from_slice(&central);
        zip.extend_from_slice(&EOCD_SIGNATURE.to_le_bytes());
        zip.extend_from_slice(&[0; 4]); // disk numbers
        zip.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        zip.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        zip.extend_from_slice(&directory_size.to_le_bytes());
        zip.extend_from_slice(&directory_offset.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes()); // comment len
        zip
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rustcord-whisper-wire-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn extracts_stored_and_deflate_planned_entries_only() {
        let dir = temp_dir("extract");
        let exe = b"fake whisper-cli bytes, stored".to_vec();
        let dll = b"fake dll bytes that repeat repeat repeat repeat".repeat(64);
        let zip = synthetic_zip(&[
            ("Release/whisper-cli.exe", 0, 0, &exe),
            ("Release/ggml.dll", 8, 0, &dll),
            ("Release/README.txt", 0, 0, b"not allowlisted"),
            ("other/evil.exe", 0, 0, b"not allowlisted either"),
        ]);
        let zip_path = dir.join("whisper-bin-x64.zip");
        std::fs::write(&zip_path, &zip).unwrap();

        let mut reader = ZipReader;
        let names = reader.list_entries(&zip_path).unwrap();
        assert_eq!(names.len(), 4);
        // The core plan is what allowlists and rejects traversal; the
        // reader then writes exactly those entries to their part paths.
        let planned = plan_extraction(&names, &dir).unwrap();
        assert_eq!(planned.len(), 2);
        reader
            .extract(&zip_path, &planned, &CancelFlag::new())
            .unwrap();
        for entry in &planned {
            assert!(entry.part_dest.is_file(), "{}", entry.part_dest.display());
            assert!(!entry.dest.exists(), "commit rename is the core's job");
        }
        let exe_part = planned
            .iter()
            .find(|e| e.entry_name.ends_with("whisper-cli.exe"))
            .unwrap();
        assert_eq!(std::fs::read(&exe_part.part_dest).unwrap(), exe);
        let dll_part = planned
            .iter()
            .find(|e| e.entry_name.ends_with("ggml.dll"))
            .unwrap();
        assert_eq!(std::fs::read(&dll_part.part_dest).unwrap(), dll);
        assert!(!dir.join("README.txt").exists());
        assert!(!dir.join("evil.exe").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_encryption_unsupported_method_and_zip64_honestly() {
        let dir = temp_dir("reject");
        let cancel = CancelFlag::new();
        let planned_for = |name: &str| {
            vec![ExtractEntry {
                entry_name: name.to_string(),
                dest: dir.join("out.bin"),
                part_dest: dir.join(".out.bin.part"),
            }]
        };

        // Encrypted flag on an otherwise fine entry.
        let zip = synthetic_zip(&[("Release/whisper-cli.exe", 0, 1, b"secret")]);
        let path = dir.join("encrypted.zip");
        std::fs::write(&path, &zip).unwrap();
        let error = ZipReader
            .extract(&path, &planned_for("Release/whisper-cli.exe"), &cancel)
            .unwrap_err();
        assert!(error.contains("encrypted"), "{error}");
        assert!(!dir.join(".out.bin.part").exists());

        // Bzip2 method 12: named, not guessed at.
        let zip = synthetic_zip(&[("Release/whisper-cli.exe", 12, 0, b"whatever")]);
        let path = dir.join("bzip2.zip");
        std::fs::write(&path, &zip).unwrap();
        let error = ZipReader
            .extract(&path, &planned_for("Release/whisper-cli.exe"), &cancel)
            .unwrap_err();
        assert!(error.contains("method 12"), "{error}");

        // Zip64 sentinel in the end-of-central-directory.
        let mut zip = synthetic_zip(&[("Release/whisper-cli.exe", 0, 0, b"plain")]);
        let eocd = zip.len() - EOCD_LEN;
        zip[eocd + 10..eocd + 12].copy_from_slice(&0xFFFFu16.to_le_bytes());
        zip[eocd + 8..eocd + 10].copy_from_slice(&0xFFFFu16.to_le_bytes());
        let path = dir.join("zip64.zip");
        std::fs::write(&path, &zip).unwrap();
        let error = ZipReader.list_entries(&path).unwrap_err();
        assert!(error.contains("zip64"), "{error}");

        // A declared size the data does not reach fails verification.
        let mut zip = synthetic_zip(&[("Release/whisper-cli.exe", 8, 0, b"short")]);
        // Inflate the central uncompressed size by hand.
        let central = zip
            .windows(4)
            .position(|w| w == CENTRAL_SIGNATURE.to_le_bytes())
            .unwrap();
        zip[central + 24..central + 28].copy_from_slice(&999u32.to_le_bytes());
        let path = dir.join("lying.zip");
        std::fs::write(&path, &zip).unwrap();
        let error = ZipReader
            .extract(&path, &planned_for("Release/whisper-cli.exe"), &cancel)
            .unwrap_err();
        assert!(error.contains("999"), "{error}");
        assert!(!dir.join(".out.bin.part").exists(), "bad part removed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelled_transport_never_touches_the_network() {
        let cancel = CancelFlag::new();
        cancel.cancel();
        let artifact = rencord::plugins::whisper_install::binary_artifact();
        let mut sink = |_: &[u8]| Ok(());
        let error = ReqwestTransport
            .download(&artifact, &cancel, &mut sink)
            .unwrap_err();
        assert!(error.contains("cancelled"), "{error}");
    }
}
