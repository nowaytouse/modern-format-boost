//! Ugoira validation and bounded native GIF search. Original archives are never
//! modified. A GIF is published only after full timeline, dimensions, pixel
//! fidelity, source binding, requested size and safety checks. No GCE rewriting is used.

mod visual_metrics;

pub(crate) mod apng;
mod budget;
pub mod compact;
mod lossless;
pub(crate) mod native_cache;
use budget::SearchBudgetExpired;

use crate::util;
use anyhow::{Context, Result, bail, ensure};
use caseless::Caseless;
use image::{AnimationDecoder, ImageFormat, ImageReader, RgbaImage};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{BufReader, Cursor, Read, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};
use unicode_normalization::UnicodeNormalization;

const MAX_FRAMES: usize = 2000;
const MAX_ENTRY: u64 = 64 * 1024 * 1024;
const MAX_TOTAL: u64 = 1024 * 1024 * 1024;
const MAX_PIXELS: u64 = 20_000_000;
const MAX_REFERENCE_PIXELS: u64 = 600_000_000;
pub(crate) const MAX_GIF_BYTES: u64 = 256 * 1024 * 1024;
const MAX_CANDIDATES: usize = 32;
const MAX_SEARCH_PIXELS: u64 = 6_000_000_000;
// Limit logical pixel payload; the Vec table and allocator overhead are additional.
// Leave most of the scheduler's budget to gifski, decoding and verification.
const MAX_NATIVE_CACHE_PIXEL_BYTES: u64 = 512 * 1024 * 1024;
const VARIANTS: [&str; 6] = [
    "global_sierra2_4a",
    "frame_sierra2_4a",
    "global_none",
    "frame_none",
    "global_bayer2",
    "frame_bayer2",
];

#[derive(Debug, Clone)]
pub struct Options {
    pub backend: String,
    pub quality: Option<u8>,
    pub effort: String,
    pub min_quality: u8,
    pub search_seconds: u64,
    pub limit_search_work: bool,
    pub strict_fidelity: bool,
    pub exact_fidelity: bool,
    pub exhaustive_search: bool,
    pub target_bytes: Option<u64>,
    pub require_smaller: bool,
    pub allow_rounding: bool,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            backend: "auto".into(),
            quality: None,
            effort: "auto".into(),
            min_quality: 60,
            search_seconds: 0,
            limit_search_work: false,
            strict_fidelity: false,
            exact_fidelity: false,
            exhaustive_search: false,
            target_bytes: None,
            require_smaller: false,
            allow_rounding: false,
        }
    }
}
impl Options {
    fn validate(&self) -> Result<()> {
        ensure!(
            ["auto", "gifski", "ffmpeg"].contains(&self.backend.as_str()),
            "backend must be auto, gifski or ffmpeg"
        );
        ensure!(
            ["auto", "normal", "extra"].contains(&self.effort.as_str()),
            "effort must be auto, normal or extra"
        );
        ensure!(
            self.quality.is_none_or(|q| (1..=100).contains(&q)),
            "quality must be 1..100"
        );
        ensure!(
            (1..=100).contains(&self.min_quality),
            "min_quality must be 1..100"
        );
        ensure!(
            self.search_seconds <= 900,
            "search_seconds must be 0..900 (0 means no time limit)"
        );
        ensure!(
            self.target_bytes.is_none_or(|v| v > 0),
            "target_bytes must be positive"
        );
        ensure!(
            !self.exact_fidelity || !self.allow_rounding,
            "Exact fidelity requires exact timing"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Identity {
    length: u64,
    modified: Option<SystemTime>,
    device: u64,
    inode: u64,
    #[cfg(windows)]
    windows: crate::platform::FileIdentity,
}
fn identity(path: &Path) -> Result<Identity> {
    #[cfg(windows)]
    let meta = crate::platform::open_read_nofollow(path)?.metadata()?;
    #[cfg(not(windows))]
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file() && !meta.file_type().is_symlink(),
        "Input must be a regular non-symlink file"
    );
    #[cfg(unix)]
    let (device, inode) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let (device, inode) = (0, 0);
    Ok(Identity {
        length: meta.len(),
        modified: meta.modified().ok(),
        device,
        inode,
        #[cfg(windows)]
        windows: crate::platform::file_identity(&crate::platform::open_read_nofollow(path)?)?,
    })
}
fn digest_bytes(data: &[u8]) -> String {
    util::hex(Sha256::digest(data).as_ref())
}

pub(super) fn image_limits() -> Result<image::Limits> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_PIXELS as u32);
    limits.max_image_height = Some(MAX_PIXELS as u32);
    limits.max_alloc = Some(256 * 1024 * 1024);
    Ok(limits)
}
pub(super) fn read_frame(path: &Path) -> Result<RgbaImage> {
    ensure!(
        identity(path)?.length <= MAX_ENTRY,
        "Prepared frame exceeds byte limit"
    );
    let mut data = Vec::new();
    File::open(path)?
        .take(MAX_ENTRY + 1)
        .read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= MAX_ENTRY,
        "Prepared frame grew beyond byte limit"
    );
    decode_frame(&data)
}
pub(super) fn decode_frame(data: &[u8]) -> Result<RgbaImage> {
    let format = image::guess_format(data)?;
    ensure!(
        [ImageFormat::Png, ImageFormat::Jpeg].contains(&format),
        "Frames must be actual PNG or JPEG images"
    );
    let size = ImageReader::with_format(Cursor::new(data), format).into_dimensions()?;
    ensure!(
        size.0 > 0 && size.1 > 0 && u64::from(size.0) * u64::from(size.1) <= MAX_PIXELS,
        "Frame exceeds 20-million-pixel limit"
    );
    let mut reader = ImageReader::with_format(Cursor::new(data), format);
    reader.limits(image_limits()?);
    let image = reader.decode()?.into_rgba8();
    ensure!(
        image.dimensions() == size,
        "Decoded dimensions do not match image header"
    );
    Ok(image)
}

#[derive(Clone, Serialize)]
struct SourceFrame {
    file: String,
    delay_ms: u64,
    sha256: String,
    bytes: u64,
    #[serde(skip)]
    is_jpeg: bool,
}
#[derive(Clone)]
struct PreparedFrame {
    path: PathBuf,
    hash: String,
    delay_ms: u64,
}
struct Source {
    path: PathBuf,
    id: Identity,
    hash: String,
    metadata_hash: String,
    dimensions: [u32; 2],
    frames: Vec<SourceFrame>,
    prepared: Vec<PreparedFrame>,
    has_extra_files: bool,
    native_cache: Mutex<Vec<Option<Vec<rgb::RGBA8>>>>,
    archive_storage: Option<Value>,
}
impl Source {
    fn native_pixels(
        &self,
        index: usize,
        cache_limit: u64,
        deadline: Option<Instant>,
    ) -> Result<Vec<rgb::RGBA8>> {
        budget::remaining(deadline, "native GIF input")?;
        let frame = &self.prepared[index];
        let bytes = u64::from(self.dimensions[0]) * u64::from(self.dimensions[1]) * 4;
        let total = bytes.checked_mul(self.prepared.len() as u64);
        let enabled =
            total.is_some_and(|size| size <= cache_limit.min(MAX_NATIVE_CACHE_PIXEL_BYTES));
        let mut cache = self
            .native_cache
            .lock()
            .map_err(|_| anyhow::anyhow!("Native frame cache lock poisoned"))?;
        if !enabled {
            cache.clear();
        } else if cache.len() != self.prepared.len() {
            cache.clear();
            cache.resize_with(self.prepared.len(), || None);
        }
        if enabled && let Some(pixels) = &cache[index] {
            ensure!(
                util::sha256(&frame.path)? == frame.hash,
                "Prepared reference changed from validated ZIP bytes"
            );
            budget::remaining(deadline, "native GIF input")?;
            let mut copy = Vec::new();
            copy.try_reserve_exact(pixels.len())?;
            copy.extend_from_slice(pixels);
            return Ok(copy);
        }
        let mut data = Vec::new();
        let file = crate::platform::open_read_nofollow(&frame.path)?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && metadata.len() <= MAX_ENTRY,
            "Prepared frame exceeds byte limit or is not a regular file"
        );
        file.take(MAX_ENTRY + 1).read_to_end(&mut data)?;
        ensure!(
            data.len() as u64 <= MAX_ENTRY,
            "Prepared frame grew beyond byte limit"
        );
        ensure!(
            digest_bytes(&data) == frame.hash,
            "Prepared reference changed from validated ZIP bytes"
        );
        let image = decode_frame(&data)?;
        ensure!(
            image.dimensions() == (self.dimensions[0], self.dimensions[1]),
            "Prepared frame dimensions changed"
        );
        ensure!(
            util::sha256(&frame.path)? == frame.hash,
            "Prepared reference changed from validated ZIP bytes"
        );
        budget::remaining(deadline, "native GIF input")?;
        let pixels: Vec<_> = image
            .pixels()
            .map(|p| rgb::RGBA8::new(p[0], p[1], p[2], p[3]))
            .collect();
        if enabled {
            let mut copy = Vec::new();
            if copy.try_reserve_exact(pixels.len()).is_ok() {
                copy.extend_from_slice(&pixels);
                cache[index] = Some(copy);
            }
        }
        Ok(pixels)
    }
    fn unchanged(&self) -> Result<()> {
        ensure!(
            identity(&self.path)? == self.id && util::sha256(&self.path)? == self.hash,
            "Source archive changed; refusing publication or a preservation claim"
        );
        Ok(())
    }
    fn staged_unchanged(&self) -> Result<()> {
        for frame in &self.prepared {
            ensure!(
                util::sha256(&frame.path)? == frame.hash,
                "Prepared reference changed from validated ZIP bytes"
            );
        }
        Ok(())
    }
    fn total_ms(&self) -> u64 {
        self.frames.iter().map(|f| f.delay_ms).sum()
    }
    fn report(&self) -> Value {
        let mut report = json!({"source_zip":self.path,"input":self.path,"source_sha256":self.hash,
            "source_bytes":self.id.length,"source_frames":self.frames.len(),
            "source_delays_ms":self.frames.iter().map(|f|f.delay_ms).collect::<Vec<_>>(),
            "source_total_ms":self.total_ms(),"dimensions":self.dimensions,"frames":self.frames,
            "animation_json_sha256":self.metadata_hash,"format":"original-frames+animation-json",
            "timing_lossless_source":true,"highest_remote_variant_verified":false});
        if let Some(proof) = &self.archive_storage {
            report["archive_storage"] = proof.clone();
        }
        report
    }
}
fn safe_entry(name: &str) -> bool {
    let name = name.strip_suffix('/').unwrap_or(name);
    !name.is_empty() && name.split('/').all(crate::path_safety::safe_component)
}
fn read_entry(archive: &mut zip::ZipArchive<File>, index: usize) -> Result<Vec<u8>> {
    let mut entry = archive.by_index(index)?;
    let expected = entry.size();
    let mut bytes = Vec::new();
    entry
        .by_ref()
        .take(MAX_ENTRY + 1)
        .read_to_end(&mut bytes)
        .context("ZIP decompression or CRC verification failed")?;
    ensure!(
        bytes.len() as u64 == expected && expected <= MAX_ENTRY,
        "ZIP entry length is invalid or excessive"
    );
    Ok(bytes)
}

fn audit_source(
    input: &Path,
    directory: Option<&Path>,
    deadline: Option<Instant>,
) -> Result<Source> {
    let original_id = identity(input)?;
    let original_path = fs::canonicalize(input).context("Cannot locate source archive")?;
    if !compact::is_compact(&original_path)? {
        return audit_zip(&original_path, directory, deadline);
    }
    ensure!(
        original_id.length <= MAX_TOTAL,
        "Source archive exceeds 1GiB limit"
    );
    let original_hash = util::sha256(&original_path)?;
    let temp = util::private_tempdir(directory, ".restored-zip-")?;
    let restored = temp.path().join("original.zip");
    let proof = compact::restore(&original_path, &restored)?;
    budget::remaining(deadline, "archive restoration")?;
    let mut source = audit_zip(&restored, directory, deadline)?;
    ensure!(
        proof["status"] == "restored"
            && proof["full_zip_roundtrip_verified"] == true
            && proof["original_zip_sha256"] == source.hash
            && proof["original_zip_bytes"] == source.id.length
            && proof["animation_json_sha256"] == source.metadata_hash
            && proof["jpeg_frame_count"] == source.frames.len(),
        "Restored ZIP verification differs from inspected source"
    );
    ensure!(
        identity(&original_path)? == original_id && util::sha256(&original_path)? == original_hash,
        "Source archive changed during restoration"
    );
    source.path = original_path;
    source.id = original_id;
    source.hash = original_hash;
    source.archive_storage = Some(json!({
        "format":"reversible_jxl_zip_v1",
        "original_zip_sha256":proof["original_zip_sha256"],
        "original_zip_bytes":proof["original_zip_bytes"],
        "animation_json_sha256":proof["animation_json_sha256"],
        "jpeg_frame_count":proof["jpeg_frame_count"],
        "full_zip_roundtrip_verified":true
    }));
    source.unchanged()?;
    Ok(source)
}

fn audit_zip(input: &Path, directory: Option<&Path>, deadline: Option<Instant>) -> Result<Source> {
    identity(input)?;
    let input = fs::canonicalize(input).context("Cannot locate source ZIP")?;
    // Reject the original argument's symlink before canonicalization hides it.
    let id = identity(&input)?;
    ensure!(id.length <= MAX_TOTAL, "Source ZIP exceeds 1GiB limit");
    let hash = util::sha256(&input)?;
    let mut archive = zip::ZipArchive::new(crate::platform::open_read_nofollow(&input)?)?;
    ensure!(
        !archive.has_duplicate_names(),
        "Duplicate ZIP central-directory entry names"
    );
    archive
        .validate_header_consistency()
        .context("ZIP local/central headers are inconsistent or overlapping")?;
    ensure!(
        archive.len() <= MAX_FRAMES + 100,
        "ZIP has too many entries"
    );
    let mut entries = HashMap::new();
    let mut portable_names = HashSet::new();
    let mut total = 0_u64;
    for i in 0..archive.len() {
        let entry = archive.by_index(i)?;
        let name = entry.name()?.into_owned();
        ensure!(
            safe_entry(&name) && !entry.is_symlink(),
            "Unsafe ZIP path or symbolic link"
        );
        // Canonical caseless keys catch Unicode composition and case collisions
        // even on case-sensitive hosts. Directory markers share the same name.
        let portable_name: String = name
            .trim_end_matches('/')
            .chars()
            .nfd()
            .default_case_fold()
            .nfd()
            .collect();
        ensure!(
            portable_names.insert(portable_name),
            "ZIP names collide under portable Unicode case matching"
        );
        if let Some(mode) = entry.unix_mode() {
            let kind = mode & 0o170000;
            ensure!(
                kind == 0 || kind == 0o100000 || kind == 0o040000,
                "Unsupported ZIP entry type"
            );
        }
        ensure!(!entry.encrypted(), "Encrypted ZIPs are unsupported");
        ensure!(entry.size() <= MAX_ENTRY, "ZIP entry exceeds 64MiB");
        total = total
            .checked_add(entry.size())
            .context("ZIP size overflow")?;
        ensure!(total <= MAX_TOTAL, "ZIP uncompressed content exceeds 1GiB");
        ensure!(
            entries
                .insert(name, (i, entry.size(), entry.is_dir()))
                .is_none(),
            "Duplicate ZIP entry name"
        );
    }
    let (metadata_index, metadata_size, directory_flag) = *entries
        .get("animation.json")
        .context("ZIP must contain animation.json")?;
    ensure!(
        !directory_flag && metadata_size <= 1024 * 1024,
        "animation.json exceeds its 1MiB limit or is a directory"
    );
    let metadata = read_entry(&mut archive, metadata_index)?;
    let parsed: Value = serde_json::from_slice(&metadata).context("Invalid animation.json")?;
    let records = parsed
        .get("frames")
        .unwrap_or(&parsed)
        .as_array()
        .context("animation.json must be a list or contain a frames list")?;
    ensure!(
        (2..=MAX_FRAMES).contains(&records.len()),
        "animation.json must contain 2..2000 frames"
    );
    let mut frames = Vec::with_capacity(records.len());
    let mut prepared: Vec<PreparedFrame> = Vec::new();
    let mut dimensions = None;
    let mut referenced_bytes = 0_u64;
    let mut elapsed = 0_u64;
    let mut checked = HashSet::from([metadata_index]);
    for record in records {
        if let Some(deadline) = deadline {
            ensure!(
                Instant::now() < deadline,
                "ZIP inspection exceeded search time budget"
            );
        }
        let object = record
            .as_object()
            .context("Invalid frame metadata object")?;
        let delay = object
            .get("delay")
            .and_then(Value::as_u64)
            .filter(|v| *v > 0)
            .context("Each frame delay must be a positive integer in milliseconds")?;
        elapsed = elapsed
            .checked_add(delay)
            .context("Animation duration overflow")?;
        let name = object
            .get("file")
            .and_then(Value::as_str)
            .context("Frame filename must be text")?;
        let &(index, size, is_directory) = entries
            .get(name)
            .context("Frame file is missing from ZIP")?;
        ensure!(!is_directory, "Frame entry is a directory");
        referenced_bytes = referenced_bytes
            .checked_add(size)
            .context("Referenced frame size overflow")?;
        ensure!(
            referenced_bytes <= MAX_TOTAL,
            "Repeated source frame references exceed 1GiB"
        );
        let data = read_entry(&mut archive, index)?;
        checked.insert(index);
        let decoded = decode_frame(&data)?;
        let current = [decoded.width(), decoded.height()];
        ensure!(
            dimensions.is_none_or(|old| old == current),
            "Source frame dimensions differ"
        );
        dimensions = Some(current);
        ensure!(
            u64::from(current[0]) * u64::from(current[1]) * records.len() as u64
                <= MAX_REFERENCE_PIXELS,
            "Source display frames exceed 600-million-pixel audit budget"
        );
        let digest = digest_bytes(&data);
        frames.push(SourceFrame {
            file: name.to_owned(),
            delay_ms: delay,
            sha256: digest.clone(),
            bytes: size,
            is_jpeg: data.starts_with(b"\xff\xd8\xff"),
        });
        if let Some(directory) = directory {
            // Merge only adjacent byte-identical original images, before encoding.
            // A quantized near-match is never sufficient evidence to merge holds.
            if prepared
                .last()
                .is_none_or(|previous| previous.hash != digest)
            {
                let extension = if data.starts_with(b"\x89PNG\r\n\x1a\n") {
                    "png"
                } else {
                    "jpg"
                };
                let path = directory.join(format!("{:06}.{extension}", prepared.len()));
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .context("Cannot create staged frame without overwriting an existing file")?;
                file.write_all(&data)?;
                prepared.push(PreparedFrame {
                    path,
                    hash: digest,
                    delay_ms: 0,
                });
            }
        }
    }
    // Read every extra member to EOF too: central-directory metadata alone does
    // not prove the CRC of unreferenced archive content.
    let mut has_extra_files = false;
    for i in 0..archive.len() {
        if !checked.contains(&i) {
            if let Some(deadline) = deadline {
                ensure!(
                    Instant::now() < deadline,
                    "ZIP inspection exceeded search time budget"
                );
            }
            let member = archive.by_index(i)?;
            has_extra_files |= !member.is_dir() || member.size() != 0;
            drop(member);
            drop(read_entry(&mut archive, i)?);
            checked.insert(i);
        }
    }
    let source = Source {
        path: input,
        id,
        hash,
        metadata_hash: digest_bytes(&metadata),
        dimensions: dimensions.context("No source dimensions")?,
        frames,
        prepared,
        has_extra_files,
        native_cache: Mutex::new(Vec::new()),
        archive_storage: None,
    };
    source.unchanged()?;
    Ok(source)
}

/// Quickly identifies an explicitly timed Ugoira ZIP; conversion performs a full audit.
pub fn has_ugoira_metadata(input: &Path) -> Result<bool> {
    let file = crate::platform::open_read_nofollow(input)?;
    if file.metadata()?.len() > MAX_TOTAL {
        return Ok(false);
    }
    let archive = zip::ZipArchive::new(BufReader::new(file))?;
    for name in archive.file_names() {
        if name? == "animation.json" {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn inspect_source(input: &Path) -> Result<Value> {
    identity(input)?;
    Ok(audit_source(input, None, None)?.report())
}

/// Round cumulative boundaries, with at most 5ms boundary error. 10ms is GIF's
/// storage quantum; 20ms is a separate browser-clamp avoidance policy.
fn quantize(delays: &[u64], allow_rounding: bool) -> Result<(Vec<u64>, u64)> {
    let mut elapsed = 0_u64;
    let mut previous = 0_u64;
    let mut error = 0_u64;
    let mut quantized = Vec::with_capacity(delays.len());
    for &delay in delays {
        ensure!(delay > 0, "Frame delay must be positive");
        ensure!(
            allow_rounding || (delay >= 20 && delay % 10 == 0),
            "Strict GIF policy requires delays >=20ms in multiples of 10ms; source archive preserved"
        );
        elapsed = elapsed
            .checked_add(delay)
            .context("Animation duration overflow")?;
        let boundary = elapsed
            .checked_add(5)
            .context("Animation duration overflow")?
            / 10
            * 10;
        let hold = boundary - previous;
        ensure!(
            hold >= 20,
            "Rounded delay is below the 20ms browser-clamp policy"
        );
        ensure!(
            hold <= 655_350,
            "One GIF hold exceeds the 655350ms format limit"
        );
        error = error.max(boundary.abs_diff(elapsed));
        quantized.push(hold);
        previous = boundary;
    }
    Ok((quantized, error))
}

#[derive(Clone, Debug, Serialize, PartialEq)]
struct GifInfo {
    width: u32,
    height: u32,
    frames: usize,
    delays_ms: Vec<u64>,
    total_ms: u64,
    loop_count: Option<u16>,
}
fn gif_structure(path: &Path) -> Result<GifInfo> {
    ensure!(
        identity(path)?.length <= MAX_GIF_BYTES,
        "GIF exceeds 256MiB verification limit"
    );
    let data = fs::read(path)?;
    ensure!(
        data.len() >= 14 && (&data[..6] == b"GIF89a" || &data[..6] == b"GIF87a"),
        "Invalid GIF header"
    );
    let read16 = |i: usize| -> Result<u32> {
        Ok(u32::from(u16::from_le_bytes(
            data.get(i..i + 2).context("Truncated GIF")?.try_into()?,
        )))
    };
    let width = read16(6)?;
    let height = read16(8)?;
    ensure!(
        width > 0 && height > 0 && u64::from(width) * u64::from(height) <= MAX_PIXELS,
        "GIF canvas exceeds dimension limit"
    );
    let mut pos = 13;
    if data[10] & 128 != 0 {
        pos += 3 * (1_usize << ((data[10] & 7) + 1));
    }
    let mut delays = Vec::new();
    let mut pending = None;
    let mut loop_count = None;
    fn subblocks(data: &[u8], mut pos: usize) -> Result<usize> {
        loop {
            let length = usize::from(*data.get(pos).context("Truncated GIF subblocks")?);
            pos += 1;
            ensure!(
                length <= data.len().saturating_sub(pos),
                "Truncated GIF subblock"
            );
            pos += length;
            if length == 0 {
                return Ok(pos);
            }
        }
    }
    while pos < data.len() {
        let marker = data[pos];
        pos += 1;
        match marker {
            0x3b => {
                ensure!(
                    !delays.is_empty() && pending.is_none() && pos == data.len(),
                    "Incomplete GIF or trailing data"
                );
                let total_ms = delays.iter().sum();
                return Ok(GifInfo {
                    width,
                    height,
                    frames: delays.len(),
                    delays_ms: delays,
                    total_ms,
                    loop_count,
                });
            }
            0x21 => {
                let label = *data.get(pos).context("Truncated GIF extension")?;
                pos += 1;
                if label == 0xf9 {
                    let block = data
                        .get(pos..pos + 6)
                        .context("Truncated GIF control extension")?;
                    ensure!(
                        block[0] == 4 && block[5] == 0 && pending.is_none(),
                        "Invalid or duplicate GIF control extension"
                    );
                    pending = Some(u64::from(u16::from_le_bytes([block[2], block[3]])) * 10);
                    pos += 6;
                } else if label == 0xff {
                    let length =
                        usize::from(*data.get(pos).context("Truncated GIF application header")?);
                    ensure!(length == 11, "Invalid GIF application identifier length");
                    let identifier = data
                        .get(pos + 1..pos + 1 + length)
                        .context("Truncated GIF application identifier")?;
                    pos += 1 + length;
                    if identifier == b"NETSCAPE2.0" || identifier == b"ANIMEXTS1.0" {
                        ensure!(loop_count.is_none(), "Duplicate GIF loop extension");
                        let block = data
                            .get(pos..pos + 5)
                            .context("Truncated GIF loop extension")?;
                        ensure!(
                            block[0] == 3 && block[1] == 1 && block[4] == 0,
                            "Invalid GIF loop extension or unexpected extra loop subblock"
                        );
                        loop_count = Some(u16::from_le_bytes([block[2], block[3]]));
                        pos += 5;
                    } else {
                        pos = subblocks(&data, pos)?;
                    }
                } else {
                    ensure!(label != 0x01, "GIF plain-text rendering unsupported");
                    pos = subblocks(&data, pos)?;
                }
            }
            0x2c => {
                let block = data
                    .get(pos..pos + 9)
                    .context("Truncated GIF image descriptor")?;
                let left = read16(pos)?;
                let top = read16(pos + 2)?;
                let w = read16(pos + 4)?;
                let h = read16(pos + 6)?;
                ensure!(
                    w > 0 && h > 0 && left + w <= width && top + h <= height,
                    "GIF image lies outside canvas"
                );
                let flags = block[8];
                pos += 9;
                if flags & 128 != 0 {
                    pos += 3 * (1_usize << ((flags & 7) + 1));
                }
                let code = *data.get(pos).context("Missing GIF LZW data")?;
                ensure!((2..=8).contains(&code), "Invalid GIF LZW code size");
                pos = subblocks(&data, pos + 1)?;
                let delay = pending
                    .take()
                    .context("GIF frame lacks explicit duration")?;
                ensure!(delay > 0, "GIF frame has zero duration");
                delays.push(delay);
                ensure!(
                    delays.len() <= MAX_FRAMES
                        && width as u64 * height as u64 * delays.len() as u64
                            <= MAX_REFERENCE_PIXELS,
                    "GIF decoded frames exceed verification budget"
                );
            }
            _ => bail!("Unknown GIF block"),
        }
    }
    bail!("GIF trailer missing")
}
/// Verify structure, explicit delays, LZW decoding, disposal-composited canvases,
/// and the complete decoded frame count. It does not infer the source timeline.
pub fn verify(path: &Path) -> Result<Value> {
    let before = identity(path)?;
    let hash = util::sha256(path)?;
    let info = gif_structure(path)?;
    let mut decoder = image::codecs::gif::GifDecoder::new(BufReader::new(File::open(path)?))?;
    image::ImageDecoder::set_limits(&mut decoder, image_limits()?)?;
    let mut count = 0;
    for frame in decoder.into_frames() {
        let frame = frame?;
        ensure!(
            frame.buffer().dimensions() == (info.width, info.height),
            "Decoded GIF canvas differs"
        );
        count += 1;
    }
    ensure!(
        count == info.frames,
        "Decoded GIF frame count differs from block structure"
    );
    ensure!(
        identity(path)? == before && util::sha256(path)? == hash,
        "GIF changed during verification"
    );
    let mut report = serde_json::to_value(&info)?;
    report["sha256"] = json!(hash);
    report["bytes"] = json!(before.length);
    report["verified"] = json!(true);
    report["browser_clamp_safe"] = json!(info.delays_ms.iter().all(|d| *d >= 20));
    report["infinite_loop"] = json!(info.loop_count == Some(0));
    Ok(report)
}
fn verify_candidate(path: &Path, source: &Source, expected: &[u64]) -> Result<GifInfo> {
    let info = gif_structure(path)?;
    ensure!(
        [info.width, info.height] == source.dimensions,
        "Encoder changed dimensions"
    );
    ensure!(
        info.delays_ms == expected,
        "Encoder changed the complete display timeline; candidate refused"
    );
    ensure!(
        info.loop_count == Some(0),
        "Encoded Ugoira must actually declare infinite looping"
    );
    Ok(info)
}

struct BudgetWriter {
    file: File,
    bytes: u64,
    deadline: Option<Instant>,
    deadline_reached: Option<Arc<AtomicBool>>,
}
impl Write for BudgetWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            if let Some(signal) = &self.deadline_reached {
                signal.store(true, Ordering::Relaxed);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                SearchBudgetExpired("encoded bytes"),
            ));
        }
        if self.bytes.saturating_add(data.len() as u64) > MAX_GIF_BYTES {
            return Err(std::io::Error::other("GIF exceeds output byte budget"));
        }
        let size = self.file.write(data)?;
        self.bytes += size as u64;
        Ok(size)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}
struct Progress {
    deadline: Option<Instant>,
    budget_expired: bool,
}
impl gifski::progress::ProgressReporter for Progress {
    fn increase(&mut self) -> bool {
        // gifski 1.34 also calls this for skipped input ordinals; it is not an
        // encoded GIF frame count. Only independent output validation knows that.
        self.budget_expired |= self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline);
        !self.budget_expired
    }
}

/// Only a positively identified budget stop may end exploration successfully.
/// Writer I/O/codec failures take precedence over a concurrent producer timeout.
fn finish_gifski(
    produced: Result<()>,
    written: std::result::Result<(), gifski::Error>,
    progress_expired: bool,
) -> Result<()> {
    let producer_budget = produced.as_ref().err().is_some_and(budget::expired);
    let producer_send = produced
        .as_ref()
        .err()
        .and_then(|error| error.downcast_ref::<gifski::Error>())
        .is_some_and(|error| matches!(error, gifski::Error::ThreadSend));
    if let Err(error) = produced {
        if !producer_budget && !producer_send {
            return Err(error);
        }
        if let Err(writer) = written {
            let writer_budget = match &writer {
                gifski::Error::Io(error) => error
                    .get_ref()
                    .is_some_and(|inner| inner.downcast_ref::<SearchBudgetExpired>().is_some()),
                gifski::Error::Aborted => progress_expired || producer_budget,
                gifski::Error::NoFrames => producer_budget,
                // gifski's worker pool may replace the writer's typed budget
                // error with a secondary channel-send failure while unwinding.
                gifski::Error::ThreadSend => progress_expired,
                _ => false,
            };
            if writer_budget {
                return Err(SearchBudgetExpired("native GIF candidate").into());
            }
            return Err(writer.into());
        }
        return Err(error);
    }
    match written {
        Err(gifski::Error::Io(error))
            if error
                .get_ref()
                .is_some_and(|inner| inner.downcast_ref::<SearchBudgetExpired>().is_some()) =>
        {
            Err(SearchBudgetExpired("native GIF candidate").into())
        }
        Err(gifski::Error::Aborted | gifski::Error::ThreadSend) if progress_expired => {
            Err(SearchBudgetExpired("native GIF candidate").into())
        }
        Err(error) => Err(error.into()),
        Ok(()) => Ok(()),
    }
}
#[allow(deprecated)] // gifski1.34 exposes these required controls only as legacy setters.
fn encode_gifski(
    source: &Source,
    path: &Path,
    quality: u8,
    effort: &str,
    deadline: impl Into<Option<Instant>>,
) -> Result<()> {
    let deadline = deadline.into();
    let settings = gifski::Settings {
        width: Some(source.dimensions[0]),
        height: Some(source.dimensions[1]),
        quality,
        fast: false,
        repeat: gifski::Repeat::Infinite,
    };
    let (collector, mut writer) = gifski::new(settings)?;
    writer.set_extra_effort(effort == "extra");
    writer.set_motion_quality(100);
    writer.set_lossy_quality(100);
    let file = File::create(path)?;
    // Official Collector contract: nonzero first PTS becomes final-frame duration
    // and is subtracted from all starts. This explicitly supplies the final hold.
    let offset = source
        .prepared
        .last()
        .context("No prepared frames")?
        .delay_ms;
    std::thread::scope(|scope| -> Result<()> {
        let producer = scope.spawn(move || -> Result<()> {
            let mut cumulative = offset;
            for (index, frame) in source.prepared.iter().enumerate() {
                budget::remaining(deadline, "native GIF input")?;
                let pixels = source.native_pixels(index, super::FRAME_CACHE_BUDGET, deadline)?;
                collector.add_frame_rgba(
                    index,
                    imgref::ImgVec::new(
                        pixels,
                        source.dimensions[0] as usize,
                        source.dimensions[1] as usize,
                    ),
                    cumulative as f64 / 1000.0,
                )?;
                cumulative += frame.delay_ms;
            }
            drop(collector);
            Ok(())
        });
        let mut progress = Progress {
            deadline,
            budget_expired: false,
        };
        let writer_deadline = Arc::new(AtomicBool::new(false));
        let result = writer.write(
            BudgetWriter {
                file,
                bytes: 0,
                deadline,
                deadline_reached: Some(writer_deadline.clone()),
            },
            &mut progress,
        );
        let produced = producer
            .join()
            .map_err(|_| anyhow::anyhow!("gifski frame producer panicked"))?;
        finish_gifski(
            produced,
            result,
            progress.budget_expired || writer_deadline.load(Ordering::Relaxed),
        )
    })?;
    budget::remaining(deadline, "native GIF final bytes")?;
    Ok(())
}

fn remaining(deadline: impl Into<Option<Instant>>) -> Result<Option<Duration>> {
    budget::remaining(deadline, "candidate search")
}

fn run_search_engine(command: &mut Command, deadline: Option<Instant>) -> Result<()> {
    match util::run_checked_optional(command, remaining(deadline)?) {
        Err(error)
            if error
                .downcast_ref::<util::ToolFailure>()
                .is_some_and(|failure| matches!(failure, util::ToolFailure::TimedOut)) =>
        {
            Err(SearchBudgetExpired("external GIF candidate").into())
        }
        Err(error) => Err(error),
        Ok(_) => Ok(()),
    }
}
fn prepare_ffmpeg(
    source: &Source,
    work: &Path,
    deadline: impl Into<Option<Instant>>,
) -> Result<()> {
    let deadline = deadline.into();
    let manifest = work.join("ffmpeg.ffconcat");
    if manifest.exists() {
        return Ok(());
    }
    let mut lines = String::from("ffconcat version 1.0\n");
    let mut staged_bytes = 0_u64;
    for (index, frame) in source.prepared.iter().enumerate() {
        remaining(deadline)?;
        let path = if frame
            .path
            .extension()
            .is_some_and(|extension| extension == "jpg")
        {
            // Native JPEG decode + PNG write happens once for the entire search.
            // concat requires a consistent codec across files; no per-frame
            // FFmpeg process and no repeated archive extraction is necessary.
            let image = read_frame(&frame.path)?;
            let png = work.join(format!("ffmpeg-{index:06}.png"));
            let writer = BudgetWriter {
                file: File::create(&png)?,
                bytes: 0,
                deadline,
                deadline_reached: None,
            };
            image::ImageEncoder::write_image(
                image::codecs::png::PngEncoder::new(writer),
                image.as_raw(),
                image.width(),
                image.height(),
                image::ExtendedColorType::Rgba8,
            )?;
            png
        } else {
            frame.path.clone()
        };
        staged_bytes = staged_bytes
            .checked_add(identity(&path)?.length)
            .context("PNG stage size overflow")?;
        ensure!(
            staged_bytes <= MAX_TOTAL,
            "Shared FFmpeg PNG stage exceeds 1GiB budget"
        );
        lines.push_str(&format!(
            "file {}\noption framerate 1000\nduration {:.2}\n",
            path.file_name()
                .context("Missing generated PNG filename")?
                .to_string_lossy(),
            frame.delay_ms as f64 / 1000.0
        ));
    }
    remaining(deadline)?;
    fs::write(manifest, lines)?;
    Ok(())
}
fn encode_ffmpeg(
    source: &Source,
    work: &Path,
    variant: &str,
    palette_ready: &mut bool,
    deadline: impl Into<Option<Instant>>,
    processes: &mut usize,
) -> Result<PathBuf> {
    let deadline = deadline.into();
    let executable =
        util::executable("ffmpeg").context("Installed FFmpeg required for this candidate")?;
    prepare_ffmpeg(source, work, deadline)?;
    let (family, dither) = variant.split_once('_').context("Invalid FFmpeg variant")?;
    let dither = match dither {
        "sierra2_4a" => "sierra2_4a",
        "none" => "0",
        "bayer2" => "bayer:bayer_scale=2",
        _ => bail!("Invalid dither"),
    };
    let threads = util::codec_threads().to_string();
    let base = || {
        let mut c = Command::new(&executable);
        c.env_remove("SURGE_TOKEN");
        c.current_dir(work).args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-y",
            "-threads",
            &threads,
            "-filter_threads",
            &threads,
            "-filter_complex_threads",
            &threads,
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            "ffmpeg.ffconcat",
        ]);
        c
    };
    let mut command = base();
    if family == "global" {
        if !*palette_ready {
            let mut generate = base();
            generate.args([
                "-vf",
                "palettegen",
                "-frames:v",
                "1",
                "-update",
                "1",
                "palette.png",
            ]);
            *processes += 1;
            run_search_engine(&mut generate, deadline)?;
            *palette_ready = true;
        }
        command.args([
            "-i",
            "palette.png",
            "-lavfi",
            &format!("paletteuse=dither={dither}"),
        ]);
    } else {
        ensure!(family == "frame", "Unsupported palette strategy");
        command.args(["-lavfi",&format!("[0:v]split[frames][stats];[stats]palettegen=stats_mode=single[pal];[frames][pal]paletteuse=new=1:dither={dither}")]);
    }
    command
        .args([
            "-fps_mode",
            "passthrough",
            "-enc_time_base",
            "1:1000",
            "-loop",
            "0",
            "-final_delay",
        ])
        .arg((source.prepared.last().context("No frames")?.delay_ms / 10).to_string())
        .args(["-fs", &MAX_GIF_BYTES.to_string(), "candidate.gif"]);
    *processes += 1;
    run_search_engine(&mut command, deadline)?;
    Ok(work.join("candidate.gif"))
}

// Generate all three variants of one palette family from one decoded input.
// This is used only without time or work caps: later variants are precomputed.
fn encode_ffmpeg_family(
    source: &Source,
    work: &Path,
    family: &str,
    processes: &mut usize,
) -> Result<HashMap<String, (PathBuf, Identity, String)>> {
    let executable = util::executable("ffmpeg")?;
    prepare_ffmpeg(source, work, None)?;
    let threads = util::codec_threads().to_string();
    let base = || {
        let mut c = Command::new(&executable);
        c.env_remove("SURGE_TOKEN");
        c.current_dir(work).args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-y",
            "-threads",
            &threads,
            "-filter_threads",
            &threads,
            "-filter_complex_threads",
            &threads,
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            "ffmpeg.ffconcat",
        ]);
        c
    };
    let mut command = base();
    let graph = if family == "global" {
        let mut generate = base();
        generate.args([
            "-vf",
            "palettegen",
            "-frames:v",
            "1",
            "-update",
            "1",
            "palette.png",
        ]);
        *processes += 1;
        run_search_engine(&mut generate, None)?;
        command.args(["-i", "palette.png"]);
        "[0:v]split=3[f0][f1][f2];[1:v]split=3[p0][p1][p2];[f0][p0]paletteuse=dither=sierra2_4a[o0];[f1][p1]paletteuse=dither=0[o1];[f2][p2]paletteuse=dither=bayer:bayer_scale=2[o2]"
    } else {
        ensure!(family == "frame", "Unsupported palette strategy");
        "[0:v]split=2[frames][stats];[stats]palettegen=stats_mode=single[pal];[pal]split=3[p0][p1][p2];[frames]split=3[f0][f1][f2];[f0][p0]paletteuse=new=1:dither=sierra2_4a[o0];[f1][p1]paletteuse=new=1:dither=0[o1];[f2][p2]paletteuse=new=1:dither=bayer:bayer_scale=2[o2]"
    };
    command.args(["-filter_complex", graph]);
    let variants = ["sierra2_4a", "none", "bayer2"];
    let final_delay = (source.prepared.last().context("No frames")?.delay_ms / 10).to_string();
    let max_bytes = MAX_GIF_BYTES.to_string();
    let mut paths = Vec::new();
    for (index, variant) in variants.iter().enumerate() {
        let name = format!("batch-{family}-{variant}.gif");
        let path = work.join(&name);
        ensure!(!path.try_exists()?, "FFmpeg batch output already exists");
        command.args([
            "-map",
            &format!("[o{index}]"),
            "-fps_mode",
            "passthrough",
            "-enc_time_base",
            "1:1000",
            "-loop",
            "0",
            "-final_delay",
            &final_delay,
            "-fs",
            &max_bytes,
            &name,
        ]);
        paths.push((format!("{family}_{variant}"), path));
    }
    *processes += 1;
    run_search_engine(&mut command, None)?;
    let mut outputs = HashMap::new();
    for (variant, path) in paths {
        let id = identity(&path)?;
        ensure!(
            id.length <= MAX_GIF_BYTES,
            "FFmpeg batch output exceeds byte limit"
        );
        let hash = util::sha256(&path)?;
        ensure!(
            identity(&path)? == id,
            "FFmpeg batch output changed while hashing"
        );
        outputs.insert(variant, (path, id, hash));
    }
    Ok(outputs)
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq, Hash)]
struct Spec {
    backend: String,
    quality: Option<u8>,
    effort: Option<String>,
    variant: String,
}
#[derive(Clone, Serialize)]
struct Candidate {
    #[serde(flatten)]
    spec: Spec,
    bytes: Option<u64>,
    timing_verified: bool,
    status: String,
    metric: Option<visual_metrics::Score>,
    #[serde(skip)]
    timing_diagnostic: Option<String>,
    elapsed_seconds: f64,
    // Wall time of this encoder call, including shared family work or cache retrieval.
    encoding_elapsed_seconds: f64,
    encoding_scope: EncodingScope,
    scoring_elapsed_seconds: f64,
}
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum EncodingScope {
    SingleCandidate,
    SharedFamilyBatch,
    CachedFamilyCandidate,
    CachedEquivalentNative,
}
impl Candidate {
    fn diagnostic(&self, index: usize) -> String {
        let metric = self.metric.as_ref().map_or_else(
            || "metrics=not_scored".into(),
            |score| {
                format!(
                    "mean_ssim={:.7} worst_ssim={:.7} mse={:.7} alpha_exact={}",
                    score.mean_ssim, score.worst_ssim, score.mean_mse, score.alpha_exact
                )
            },
        );
        format!(
            "#{} {} Q={} effort={} status={} bytes={} {}{}",
            index + 1,
            self.spec.backend,
            self.spec
                .quality
                .map_or_else(|| "n/a".into(), |value| value.to_string()),
            self.spec.effort.as_deref().unwrap_or("n/a"),
            self.status,
            self.bytes
                .map_or_else(|| "unknown".into(), |value| value.to_string()),
            metric,
            self.timing_diagnostic
                .as_ref()
                .map_or_else(String::new, |detail| format!(" {detail}"))
        )
    }
}
fn rejection_diagnostics(history: &[Candidate]) -> String {
    // Include the strongest scored candidate and recent attempts, with no paths,
    // URLs or input-controlled text. Standalone CLI failures retain this evidence.
    let mut chosen = std::collections::BTreeSet::new();
    if let Some((index, _)) = history
        .iter()
        .enumerate()
        .filter(|(_, candidate)| candidate.metric.is_some())
        .max_by(|(_, left), (_, right)| {
            left.metric
                .as_ref()
                .map(|metric| metric.mean_ssim)
                .unwrap_or(-1.0)
                .total_cmp(
                    &right
                        .metric
                        .as_ref()
                        .map(|metric| metric.mean_ssim)
                        .unwrap_or(-1.0),
                )
        })
    {
        chosen.insert(index);
    }
    chosen.extend((0..history.len()).rev().take(4));
    chosen
        .into_iter()
        .map(|index| history[index].diagnostic(index))
        .collect::<Vec<_>>()
        .join("; ")
}
fn spec(backend: &str, quality: Option<u8>, effort: Option<&str>, variant: &str) -> Spec {
    Spec {
        backend: backend.into(),
        quality,
        effort: effort.map(str::to_owned),
        variant: variant.into(),
    }
}
fn candidate_count(options: &Options, ffmpeg_available: bool) -> usize {
    let native = if options.backend == "ffmpeg" {
        0
    } else {
        let qualities = options
            .quality
            .map_or(101 - usize::from(options.min_quality), |_| 1);
        qualities * if options.effort == "normal" { 1 } else { 2 }
    };
    let external = if options.backend != "gifski" && ffmpeg_available {
        VARIANTS.len()
    } else {
        0
    };
    let total = native + external;
    if options.limit_search_work {
        total.min(MAX_CANDIDATES)
    } else {
        total
    }
}

fn next_spec(
    options: &Options,
    history: &[Candidate],
    target: u64,
    ffmpeg_available: bool,
) -> Option<Spec> {
    let efforts: Vec<&str> = if options.effort == "normal" {
        vec!["normal"]
    } else {
        vec!["normal", "extra"]
    };
    let mut initial = Vec::new();
    if options.backend != "ffmpeg" {
        initial.push(spec(
            "gifski",
            Some(options.quality.unwrap_or(100)),
            Some("normal"),
            "default",
        ));
        // Probe the allowed quality range before repeating costly extra effort.
        // Both anchors are observations, not an assumption that size is monotonic.
        if options.quality.is_none() && options.min_quality < 100 {
            initial.push(spec(
                "gifski",
                Some(options.min_quality),
                Some("normal"),
                "default",
            ));
        }
    }
    if options.backend != "gifski" && ffmpeg_available {
        initial.extend(
            ["global_sierra2_4a", "frame_none"]
                .iter()
                .map(|v| spec("ffmpeg", None, None, v)),
        );
    }
    if options.backend != "ffmpeg" && efforts.contains(&"extra") {
        initial.push(spec(
            "gifski",
            Some(options.quality.unwrap_or(100)),
            Some("extra"),
            "default",
        ));
    }
    if options.backend != "gifski" && ffmpeg_available {
        initial.extend(
            VARIANTS
                .iter()
                .filter(|v| !["global_sierra2_4a", "frame_none"].contains(v))
                .map(|v| spec("ffmpeg", None, None, v)),
        );
    }
    let seen: HashSet<&Spec> = history.iter().map(|v| &v.spec).collect();
    if let Some(candidate) = initial
        .into_iter()
        .find(|candidate| !seen.contains(candidate))
    {
        return Some(candidate);
    }
    if options.quality.is_some() || options.backend == "ffmpeg" {
        return None;
    }
    for effort in &efforts {
        let candidate = spec(
            "gifski",
            Some(options.min_quality),
            Some(*effort),
            "default",
        );
        if !seen.contains(&candidate) {
            return Some(candidate);
        }
    }
    // Every fourth refinement explores the widest untouched interval regardless
    // of observed feasibility: size and quality are not assumed monotonic in Q.
    let broad = history
        .iter()
        .filter(|c| c.spec.backend == "gifski")
        .count()
        % 4
        == 0;
    let mut choices = Vec::new();
    for (order, effort) in efforts.iter().enumerate() {
        let mut qualities: Vec<u8> = history
            .iter()
            .filter(|c| c.spec.effort.as_deref() == Some(*effort))
            .filter_map(|c| c.spec.quality)
            .collect();
        qualities.sort_unstable();
        qualities.dedup();
        for pair in qualities.windows(2) {
            let (low, high) = (pair[0], pair[1]);
            if high - low <= 1 {
                continue;
            }
            let endpoint: Vec<&Candidate> = history
                .iter()
                .filter(|c| {
                    c.spec.effort.as_deref() == Some(*effort)
                        && (c.spec.quality == Some(low) || c.spec.quality == Some(high))
                })
                .collect();
            let feasible = endpoint
                .iter()
                .filter(|c| c.bytes.is_some_and(|b| b <= target))
                .count();
            let accepted = endpoint.iter().any(|c| c.status == "accepted");
            let priority = if broad {
                0
            } else if feasible == 1 {
                3
            } else if accepted {
                2
            } else {
                1
            };
            choices.push((
                priority,
                high - low,
                high,
                std::cmp::Reverse(order),
                spec(
                    "gifski",
                    Some(low + (high - low) / 2),
                    Some(*effort),
                    "default",
                ),
            ));
        }
    }
    choices
        .into_iter()
        .max_by_key(|v| (v.0, v.1, v.2, v.3))
        .map(|v| v.4)
}
fn quality_target_met(mean_ssim: f64, worst_ssim: f64, alpha_exact: bool) -> bool {
    mean_ssim >= 0.98 && worst_ssim >= 0.95 && alpha_exact
}

fn fidelity_eligible(mean_ssim: f64, worst_ssim: f64, alpha_exact: bool, strict: bool) -> bool {
    alpha_exact && (!strict || quality_target_met(mean_ssim, worst_ssim, alpha_exact))
}

fn better(first: &Candidate, second: &Candidate) -> Result<bool> {
    let a = first
        .metric
        .as_ref()
        .context("Accepted GIF candidate omitted visual metrics")?;
    let b = second
        .metric
        .as_ref()
        .context("Selected GIF candidate omitted visual metrics")?;
    for (a, b) in [(a.mean_ssim, b.mean_ssim), (a.worst_ssim, b.worst_ssim)] {
        if (a - b).abs() > 1e-5 {
            return Ok(a > b);
        }
    }
    if (a.mean_mse - b.mean_mse).abs() > 0.01 {
        return Ok(a.mean_mse < b.mean_mse);
    }
    if first.spec.backend == "gifski"
        && second.spec.backend == "gifski"
        && first.spec.quality != second.spec.quality
    {
        return Ok(first.spec.quality > second.spec.quality);
    }
    if first.bytes != second.bytes {
        return Ok(first.bytes < second.bytes);
    }
    Ok(first.spec.effort.as_deref() == Some("normal")
        && second.spec.effort.as_deref() != Some("normal"))
}

// This is an empirical stopping rule, not a bound on untested qualities. Only
// stop when both native effort curves have been sampled across the range and
// their upper halves have flattened well below the best external candidate.
// Any missing or rejected observation leaves the exhaustive search in charge.
pub(crate) const CONVERGENCE_MARGIN: f64 = 0.001;
pub(crate) const CONVERGENCE_SPREAD: f64 = 0.0005;

pub(crate) struct ConvergenceObservation<'a> {
    pub(crate) effort: Option<&'a str>,
    pub(crate) quality: Option<u8>,
    pub(crate) accepted: bool,
    pub(crate) mean_ssim: Option<f64>,
}

/// Shared numerical rule for the report verifier. The caller verifies that all
/// six external variants were accepted and supplies their actual ranked winner.
pub(crate) fn convergence_evidence(
    min_quality: u8,
    external_winner_mean: f64,
    native: &[ConvergenceObservation<'_>],
) -> bool {
    if min_quality >= 100
        || !external_winner_mean.is_finite()
        || native.iter().any(|c| {
            !c.accepted
                || c.mean_ssim
                    .is_none_or(|m| !m.is_finite() || external_winner_mean - m < CONVERGENCE_MARGIN)
        })
    {
        return false;
    }
    let mid = min_quality + (100 - min_quality) / 2;
    let upper = mid + (100 - mid) / 2;
    ["normal", "extra"].iter().all(|effort| {
        let samples: Option<Vec<f64>> = [min_quality, mid, upper, 100]
            .iter()
            .map(|q| {
                native
                    .iter()
                    .find(|c| c.effort == Some(*effort) && c.quality == Some(*q))
                    .and_then(|c| c.mean_ssim)
            })
            .collect();
        let Some(samples) = samples else { return false };
        let high = &samples[1..];
        let spread = high.iter().copied().fold(f64::NEG_INFINITY, f64::max)
            - high.iter().copied().fold(f64::INFINITY, f64::min);
        spread <= CONVERGENCE_SPREAD
    })
}

fn sampled_convergence(options: &Options, history: &[Candidate]) -> Result<bool> {
    if options.exhaustive_search
        || options.quality.is_some()
        || options.backend != "auto"
        || options.effort != "auto"
        || options.min_quality >= 100
    {
        return Ok(false);
    }
    let external: Vec<_> = history
        .iter()
        .filter(|c| c.spec.backend == "ffmpeg")
        .collect();
    if external.len() != VARIANTS.len()
        || external
            .iter()
            .any(|c| c.status != "accepted" || c.metric.is_none())
    {
        return Ok(false);
    }
    let mut winner = external[0];
    for candidate in &external[1..] {
        if better(candidate, winner)? {
            winner = candidate;
        }
    }
    let best = winner
        .metric
        .as_ref()
        .context("Accepted GIF candidate omitted visual metrics")?;
    let native: Vec<_> = history
        .iter()
        .filter(|c| c.spec.backend == "gifski")
        .map(|c| ConvergenceObservation {
            effort: c.spec.effort.as_deref(),
            quality: c.spec.quality,
            accepted: c.status == "accepted",
            mean_ssim: c.metric.as_ref().map(|m| m.mean_ssim),
        })
        .collect();
    Ok(convergence_evidence(
        options.min_quality,
        best.mean_ssim,
        &native,
    ))
}

pub fn convert(input: &Path, output: &Path, options: &Options) -> Result<Value> {
    let batch_ffmpeg = options.search_seconds == 0 && !options.limit_search_work;
    let mut batch = HashMap::<String, (PathBuf, Identity, String)>::new();
    let mut native_cache = native_cache::Cache::new(batch_ffmpeg);
    let mut report = convert_with_encoder(
        input,
        output,
        options,
        &mut |source, path, spec, palette, deadline, processes, scope| {
            if spec.backend == "gifski" {
                let quality = spec.quality.context("Missing gifski quality")?;
                let effort = spec.effort.as_deref().context("Missing effort")?;
                native_cache.encode(quality, effort, path, deadline, scope, || {
                    encode_gifski(source, path, quality, effort, deadline)
                        .context("Native gifski encoding failed")
                })
            } else if batch_ffmpeg {
                if !batch.contains_key(&spec.variant) {
                    *scope = EncodingScope::SharedFamilyBatch;
                    let (family, _) = spec
                        .variant
                        .split_once('_')
                        .context("Invalid FFmpeg variant")?;
                    batch.extend(encode_ffmpeg_family(
                        source,
                        path.parent().context("Missing candidate directory")?,
                        family,
                        processes,
                    )?);
                    if family == "global" {
                        *palette = true;
                    }
                } else {
                    *scope = EncodingScope::CachedFamilyCandidate;
                }
                let (cached, id, hash) = batch
                    .remove(&spec.variant)
                    .context("Missing FFmpeg batch output")?;
                ensure!(
                    identity(&cached)? == id
                        && util::sha256(&cached)? == hash
                        && identity(&cached)? == id,
                    "FFmpeg batch output changed before validation"
                );
                fs::rename(cached, path).context("Cannot stage FFmpeg batch candidate")?;
                Ok(())
            } else {
                encode_ffmpeg(
                    source,
                    path.parent().context("Missing candidate directory")?,
                    &spec.variant,
                    palette,
                    deadline,
                    processes,
                )
                .map(|_| ())
            }
        },
    )?;
    report["search"]["native_encoding_cache"] = native_cache.report();
    Ok(report)
}

fn convert_with_encoder<F>(
    input: &Path,
    output: &Path,
    options: &Options,
    encode: &mut F,
) -> Result<Value>
where
    F: FnMut(
        &Source,
        &Path,
        &Spec,
        &mut bool,
        Option<Instant>,
        &mut usize,
        &mut EncodingScope,
    ) -> Result<()>,
{
    options.validate()?;
    identity(input)?;
    ensure!(
        options.search_seconds == 0 || !compact::is_compact(input)?,
        "Timed GIF conversion is unavailable for compact archives; disable the optional time limit or restore the ZIP first. Source archive retained"
    );
    ensure!(
        output
            .extension()
            .and_then(|v| v.to_str())
            .is_some_and(|v| v.eq_ignore_ascii_case("gif")),
        "Output must have a .gif extension"
    );
    ensure!(
        !output.try_exists()? && fs::symlink_metadata(output).is_err(),
        "Output already exists; refusing overwrite"
    );
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    ensure!(parent.is_dir(), "Output directory does not exist");
    let started = Instant::now();
    let deadline =
        (options.search_seconds > 0).then(|| started + Duration::from_secs(options.search_seconds));
    let temporary = util::private_tempdir(Some(parent), ".ugoira-")?;
    let work = temporary.path();
    let audit_started = Instant::now();
    let mut source = audit_source(input, Some(work), deadline)?;
    let audit_elapsed = audit_started.elapsed();
    let finalization_reserve = deadline.map_or(Duration::ZERO, |_| {
        budget::reserve(audit_elapsed, Duration::from_secs(options.search_seconds))
    });
    let candidate_deadline = deadline.map(|deadline| deadline - finalization_reserve);
    let original_delays: Vec<u64> = source.frames.iter().map(|f| f.delay_ms).collect();
    let (quantized, max_error) = quantize(&original_delays, options.allow_rounding)?;
    if options.exact_fidelity {
        ensure!(
            !source.has_extra_files,
            "ZIP contains additional source files"
        );
        for frame in &source.prepared {
            apng::ensure_supported_frame(&frame.path)?;
            budget::remaining(deadline, "source display format")?;
        }
    }
    let mut merged_index = 0;
    for (index, (frame, delay)) in source.frames.iter().zip(&quantized).enumerate() {
        if index > 0 && frame.sha256 != source.frames[index - 1].sha256 {
            merged_index += 1;
        }
        source.prepared[merged_index].delay_ms = source.prepared[merged_index]
            .delay_ms
            .checked_add(*delay)
            .context("Merged hold overflow")?;
        ensure!(
            source.prepared[merged_index].delay_ms <= 655_350,
            "Merged identical frame hold exceeds GIF limit"
        );
    }
    let expected: Vec<u64> = source.prepared.iter().map(|f| f.delay_ms).collect();
    let references: Vec<PathBuf> = source.prepared.iter().map(|f| f.path.clone()).collect();
    let mut concat = String::from("ffconcat version 1.0\n");
    for frame in &source.prepared {
        concat.push_str(&format!(
            "file {}\noption framerate 1000\nduration {:.2}\n",
            frame
                .path
                .file_name()
                .context("Missing numeric frame name")?
                .to_string_lossy(),
            frame.delay_ms as f64 / 1000.0
        ));
    }
    fs::write(work.join("frames.ffconcat"), concat)?;
    let target = options
        .target_bytes
        .unwrap_or(MAX_GIF_BYTES)
        .min(MAX_GIF_BYTES);
    let frame_pixels = u64::from(source.dimensions[0])
        * u64::from(source.dimensions[1])
        * source.prepared.len() as u64;
    let ffmpeg_available = util::executable("ffmpeg").is_ok();
    ensure!(
        options.backend != "ffmpeg" || ffmpeg_available,
        "FFmpeg backend requested but installed FFmpeg was not found"
    );
    let planned_candidates = candidate_count(options, ffmpeg_available) as u64;
    let mut history = Vec::<Candidate>::new();
    let mut metric_context = visual_metrics::MetricContext::default();
    let mut best: Option<(usize, String, GifInfo)> = None;
    let best_path = work.join("best.gif");
    let mut palette_ready = false;
    let mut processes = 0;
    let mut used_pixels = 0_u64;
    let mut stop = "search_complete";
    while let Some(spec) = next_spec(options, &history, target, ffmpeg_available) {
        if sampled_convergence(options, &history)? {
            stop = "sampled_convergence";
            break;
        }
        if !budget::admits(
            candidate_deadline.map(|deadline| deadline.saturating_duration_since(Instant::now())),
            budget::estimate(&spec, &history, audit_elapsed),
        ) {
            stop = "time_budget";
            break;
        }
        if options.limit_search_work && history.len() >= MAX_CANDIDATES {
            stop = "candidate_budget";
            break;
        }
        let preparation = if spec.backend == "ffmpeg"
            && !work.join("ffmpeg.ffconcat").exists()
            && source.prepared.iter().any(|frame| {
                frame
                    .path
                    .extension()
                    .is_some_and(|extension| extension == "jpg")
            }) {
            frame_pixels
        } else {
            0
        };
        let cost = preparation
            + frame_pixels
                * (if spec.backend == "ffmpeg"
                    && spec.variant.starts_with("global")
                    && !palette_ready
                {
                    2
                } else {
                    1
                });
        if options.limit_search_work && used_pixels.saturating_add(cost) > MAX_SEARCH_PIXELS {
            stop = "pixel_budget";
            break;
        }
        used_pixels += cost;
        let candidate_started = Instant::now();
        let path = work.join("candidate.gif");
        if path.exists() {
            fs::remove_file(&path)?;
        }
        let mut item = Candidate {
            spec: spec.clone(),
            bytes: None,
            timing_verified: false,
            status: "encoded".into(),
            metric: None,
            timing_diagnostic: None,
            elapsed_seconds: 0.0,
            encoding_elapsed_seconds: 0.0,
            encoding_scope: EncodingScope::SingleCandidate,
            scoring_elapsed_seconds: 0.0,
        };
        source.staged_unchanged()?;
        let evaluated = (|| -> Result<()> {
            let encoding_started = Instant::now();
            let encoding_result = encode(
                &source,
                &path,
                &spec,
                &mut palette_ready,
                candidate_deadline,
                &mut processes,
                &mut item.encoding_scope,
            );
            item.encoding_elapsed_seconds = encoding_started.elapsed().as_secs_f64();
            encoding_result?;
            remaining(candidate_deadline)?;
            let bytes = identity(&path)?.length;
            ensure!(
                bytes <= MAX_GIF_BYTES,
                "Encoded GIF exceeds verification byte limit"
            );
            item.bytes = Some(bytes);
            let actual =
                gif_structure(&path).context("Encoder did not produce a structurally valid GIF")?;
            if actual.delays_ms != expected
                || [actual.width, actual.height] != source.dimensions
                || actual.loop_count != Some(0)
            {
                item.status = "timing_failed".into();
                item.timing_diagnostic = Some(format!(
                    "expected_frames={} actual_frames={} expected_duration_ms={} actual_duration_ms={} canvas={}x{} loop={:?} first_delay_mismatch={:?}",
                    expected.len(),
                    actual.frames,
                    expected.iter().sum::<u64>(),
                    actual.total_ms,
                    actual.width,
                    actual.height,
                    actual.loop_count,
                    expected
                        .iter()
                        .zip(&actual.delays_ms)
                        .position(|(expected, actual)| expected != actual),
                ));
            } else {
                item.timing_verified = true;
                if bytes > target {
                    item.status = "over_budget".into();
                } else if options.limit_search_work
                    && used_pixels.saturating_add(frame_pixels * 2) > MAX_SEARCH_PIXELS
                {
                    item.status = "metric_budget".into();
                    stop = "pixel_budget";
                } else {
                    used_pixels += frame_pixels * 2;
                    let candidate_hash = util::sha256(&path)?;
                    let candidate_identity = identity(&path)?;
                    let scoring_started = Instant::now();
                    let score = metric_context.score_candidate(
                        &references,
                        &path,
                        &expected,
                        source.dimensions,
                        candidate_deadline,
                    );
                    item.scoring_elapsed_seconds = scoring_started.elapsed().as_secs_f64();
                    item.metric = Some(score?);
                    ensure!(
                        identity(&path)? == candidate_identity
                            && util::sha256(&path)? == candidate_hash,
                        "Candidate changed while measuring fidelity"
                    );
                    source.staged_unchanged()?;
                    let metric = item.metric.as_ref().context("Missing metric")?;
                    if !fidelity_eligible(
                        metric.mean_ssim,
                        metric.worst_ssim,
                        metric.alpha_exact,
                        options.strict_fidelity,
                    ) || (options.exact_fidelity && metric.mean_mse != 0.0)
                    {
                        item.status = "quality_failed".into();
                    } else {
                        item.status = "accepted".into();
                        let replace = match best.as_ref() {
                            Some((index, _, _)) => better(&item, &history[*index])?,
                            None => true,
                        };
                        if replace {
                            fs::rename(&path, &best_path)
                                .context("Cannot retain verified best candidate")?;
                            best = Some((history.len(), candidate_hash, actual));
                        }
                    }
                }
            }
            source.staged_unchanged()?;
            Ok(())
        })();
        if let Err(error) = evaluated {
            if !budget::expired(&error) || candidate_deadline.is_none() {
                return Err(error);
            }
            // A partial candidate is never scored, selected, or called verified.
            item.status = "budget_incomplete".into();
            item.bytes = None;
            item.timing_verified = false;
            item.metric = None;
            stop = "time_budget";
        }
        item.elapsed_seconds = candidate_started.elapsed().as_secs_f64();
        history.push(item);
        if path.exists() {
            fs::remove_file(&path)?;
        }
        if matches!(stop, "pixel_budget" | "time_budget") {
            break;
        }
    }
    let exploration_elapsed = started.elapsed();
    let finalization_started = Instant::now();
    source.unchanged()?;
    source.staged_unchanged()?;
    let mut search = json!({"mode":if options.quality.is_some(){"fixed_quality_bounded"}else{"adaptive"},
        "strategy":"feedback_frontier_v4","planned_candidates":planned_candidates,"selection_scope":"bounded_tested_candidates_only",
        "exhaustive_search":options.exhaustive_search,
        "grid_candidates":candidate_count(&Options { limit_search_work: false, ..options.clone() }, ffmpeg_available),
        "ffmpeg_available":ffmpeg_available,
        "convergence_policy":{"method":"external_winner_native_plateau_v1","margin":CONVERGENCE_MARGIN,"spread":CONVERGENCE_SPREAD,"scope":"empirical_tested_candidates_not_global_bound"},
        "metric_cache":{"hits":metric_context.stats().0,"misses":metric_context.stats().1,"capacity":16384,"key":"blake3_reference_bytes_and_decoded_rgba",
            "whole_candidates":{"hits":metric_context.candidate_cache_stats().0,"misses":metric_context.candidate_cache_stats().1,"frames_reused":metric_context.candidate_frames_reused(),"capacity":128,"key":"blake3_encoded_gif_reference_bytes_delays_dimensions_v1"}},
        "selected_encoded_sha256":null,
        "pruned_candidates":if stop == "sampled_convergence" {
            candidate_count(&Options { limit_search_work: false, ..options.clone() }, ffmpeg_available).saturating_sub(history.len())
        } else { 0 },
        "source_bytes":source.id.length,"target_bytes":target,"explicit_limit":options.target_bytes,
        "strictly_smaller":options.require_smaller,"min_quality":options.quality.unwrap_or(options.min_quality),"requested_effort":options.effort,
        "quality_range":if let Some(quality)=options.quality{[quality,quality]}else{[options.min_quality,100]},"search_seconds":options.search_seconds,
        "time_limit_seconds":if options.search_seconds==0{None}else{Some(options.search_seconds)},"time_unlimited":options.search_seconds==0,
        "work_limited":options.limit_search_work,
        "max_candidates":if options.limit_search_work{Some(MAX_CANDIDATES)}else{None},
        "max_grid_pixels":if options.limit_search_work{Some(MAX_SEARCH_PIXELS)}else{None},"used_grid_pixels":used_pixels,
        "elapsed_seconds":started.elapsed().as_secs_f64(),"stop_reason":stop,"budget_exhausted":matches!(stop,"time_budget"|"candidate_budget"|"pixel_budget"),
        "metric_thresholds":{"mean_ssim":0.98,"worst_ssim":0.95,"alpha_exact":true},
        "fidelity_policy":if options.strict_fidelity{"thresholds_required"}else{"best_verified_candidate"},
        "quality_target_met":false,
        "metric_method":"native_rgb_8x8_population_ssim_full_pixel_mse_v1",
        "rank_policy":"ssim_mean_1e-5_then_worst_1e-5_then_mse_0.01_then_same_backend_higher_quality_then_smaller_bytes_then_normal_effort_stable",
        "budget_policy":{"scope":"source_audit_and_candidate_search","finalization":"checked_after_exploration","finalization_reserved_ms":finalization_reserve.as_millis(),"admission":if deadline.is_none(){"finite_resources_without_time_limit"}else{"measured_cost_with_margin"}},
        "exploration_elapsed_seconds":exploration_elapsed.as_secs_f64(),"finalization_elapsed_seconds":0.0,
        "candidates":history,"selected_index":null,"constraints_met":false});
    let mut report = source.report();
    report["expected_delays_ms"] = json!(expected);
    report["max_boundary_error_ms"] = json!(max_error);
    report["timing_rounded"] = json!(max_error != 0);
    report["source_preserved"] = json!(true);
    report["ffmpeg_processes"] = json!(processes);
    report["process_count_scope"] = json!("encoding_only_native_metrics_have_no_child_process");
    let Some((selected_index, hash, actual)) = best else {
        bail!(
            "Required GIF conversion failed: no candidate met the configured constraints after {} attempts (stop: {}); source archive retained. Candidate diagnostics: {}",
            history.len(),
            stop,
            rejection_diagnostics(&history),
        );
    };
    let selected = &history[selected_index];
    ensure!(
        util::sha256(&best_path)? == hash
            && identity(&best_path)?.length
                == selected.bytes.context("Selected candidate size missing")?
            && identity(&best_path)?.length <= target,
        "Selected candidate no longer matches scored bytes"
    );
    ensure!(
        verify_candidate(&best_path, &source, &expected)? == actual,
        "Selected candidate timeline changed"
    );
    source.unchanged()?;
    search["selected_index"] = json!(selected_index);
    search["constraints_met"] = json!(true);
    search["selected_encoded_sha256"] = json!(hash);
    let selected_metric = selected
        .metric
        .as_ref()
        .context("Selected GIF metric is missing")?;
    let target_met = quality_target_met(
        selected_metric.mean_ssim,
        selected_metric.worst_ssim,
        selected_metric.alpha_exact,
    );
    search["quality_target_met"] = json!(target_met);
    let optimized_path = work.join("lossless.gif");
    let optimization = lossless::optimize(&best_path, &optimized_path, None)?;
    let (final_path, final_bytes, final_hash) = if optimization["status"] == "optimized" {
        let bytes = optimization["output_bytes"]
            .as_u64()
            .context("Missing optimized GIF size")?;
        let digest = optimization["output_sha256"]
            .as_str()
            .context("Missing optimized GIF hash")?
            .to_owned();
        ensure!(
            bytes <= target && util::sha256(&optimized_path)? == digest,
            "Lossless output changed before publication"
        );
        (optimized_path.as_path(), bytes, digest)
    } else {
        (
            best_path.as_path(),
            selected.bytes.context("Missing selected GIF size")?,
            hash.clone(),
        )
    };
    ensure!(
        optimization["input_sha256"] == hash
            && optimization["input_bytes"]
                == selected.bytes.context("Missing selected GIF size")?,
        "Lossless proof does not bind the selected candidate"
    );
    source.unchanged()?;
    if options.require_smaller && final_bytes >= source.id.length {
        return Ok(
            json!({"outcome":"source_retained", "source_bytes":source.id.length, "candidate_bytes":final_bytes}),
        );
    }
    util::publish_noclobber(final_path, output)?;
    report["lossless_optimization"] = optimization;
    let completed = Instant::now();
    search["elapsed_seconds"] = json!(completed.duration_since(started).as_secs_f64());
    search["finalization_elapsed_seconds"] =
        json!(completed.duration_since(finalization_started).as_secs_f64());
    report["status"] = json!("converted");
    report["output_quality_target_met"] = json!(target_met);
    report["output_smaller_than_source"] = json!(final_bytes < source.id.length);
    report["output"] = json!(output);
    report["output_bytes"] = json!(final_bytes);
    report["output_sha256"] = json!(final_hash);
    report["encoded_frames"] = json!(actual.frames);
    report["output_delays_ms"] = json!(actual.delays_ms);
    report["output_total_ms"] = json!(actual.total_ms);
    report["loop_count"] = json!(actual.loop_count);
    report["infinite_loop_verified"] = json!(actual.loop_count == Some(0));
    report["total_error_ms"] = json!(actual.total_ms as i64 - source.total_ms() as i64);
    report["timing_exact"] = json!(max_error == 0);
    report["merged_duplicate_frames"] = json!(source.frames.len() - source.prepared.len());
    report["encoding"] = json!({"backend":selected.spec.backend,"engine":if selected.spec.backend=="gifski"{"gifski-rust-library"}else{"ffmpeg-vfr-palette"},
        "engine_version":if selected.spec.backend=="gifski"{Some("1.34.0")}else{None},
        "timestamp_mode":if selected.spec.backend=="gifski"{"independent_cumulative_timestamps"}else{"vfr_concat"},
        "requested_backend":options.backend,"requested_quality":options.quality,"applied_quality":selected.spec.quality,
        "effort":selected.spec.effort,"palette_strategy":selected.spec.variant,"visual_profile":"natural",
        "effects_applied":[],"interpolation":false,"upscale":false,"color_adjustment":false,
        "source_delays_ms":original_delays,"encoded_delays_ms":actual.delays_ms,
        "source_duration_ms":source.total_ms(),"output_duration_ms":actual.total_ms,
        "timing_rounded":max_error!=0,"max_boundary_error_ms":max_error,"internal_grid_fps":null,"internal_grid_role":null});
    report["search"] = search;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::quantize;

    #[test]
    fn irregular_pixiv_frame_delays_round_with_bounded_error() {
        let delays = [33, 33, 34];
        assert_eq!(
            quantize(&delays, true).expect("irregular frame delays can be rounded"),
            (vec![30, 40, 30], 4)
        );
        assert!(quantize(&delays, false).is_err());
        assert!(quantize(&[10, 20], true).is_err());
    }
}
