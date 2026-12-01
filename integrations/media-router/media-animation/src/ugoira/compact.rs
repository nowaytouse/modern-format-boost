//! Byte-exact, bounded Ugoira ZIP archival format.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
};

const MAGIC: &[u8; 8] = b"MRUJXL01";
const MAX_MANIFEST: u64 = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u8,
    original_bytes: u64,
    original_sha256: String,
    animation_json_sha256: String,
    segments: Vec<Segment>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Segment {
    offset: u64,
    original_len: u64,
    stored_len: u64,
    kind: String,
    sha256: String,
    name: Option<String>,
}
fn hash(bytes: &[u8]) -> String {
    crate::util::hex(Sha256::digest(bytes).as_ref())
}
fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}
fn absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(io::Error::new(io::ErrorKind::AlreadyExists, "Output already exists").into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("Could not inspect archive output"),
    }
}
fn copy_exact(input: &mut File, output: &mut impl Write, mut count: u64) -> Result<()> {
    let mut buf = [0_u8; 65536];
    while count != 0 {
        let n = usize::try_from(count.min(buf.len() as u64))?;
        input.read_exact(&mut buf[..n])?;
        output.write_all(&buf[..n])?;
        count -= n as u64;
    }
    Ok(())
}
pub fn is_compact(input: &Path) -> Result<bool> {
    let mut f = crate::platform::open_read_nofollow(input)?;
    let mut magic = [0; 8];
    match f.read_exact(&mut magic) {
        Ok(()) => Ok(&magic == MAGIC),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error.into()),
    }
}
/// Restore without overwriting an existing file, and verify the full ZIP digest.
pub fn restore(input: &Path, output: &Path) -> Result<Value> {
    absent(output)?;
    let mut file = crate::platform::open_read_nofollow(input)?;
    let file_len = file.metadata()?.len();
    ensure!(file_len <= super::MAX_TOTAL, "Archive exceeds 1GiB limit");
    let mut header = [0; 16];
    file.read_exact(&mut header)?;
    ensure!(&header[..8] == MAGIC, "Not a Media Router Ugoira archive");
    let len = u64::from_le_bytes(header[8..].try_into()?);
    ensure!(
        len <= MAX_MANIFEST && len <= file_len.saturating_sub(16),
        "Invalid manifest size"
    );
    let mut bytes = vec![0; usize::try_from(len)?];
    file.read_exact(&mut bytes)?;
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    ensure!(
        manifest.version == 1 && manifest.original_bytes <= super::MAX_TOTAL,
        "Unsupported archive version or size"
    );
    ensure!(
        manifest.segments.len() <= super::MAX_FRAMES * 2 + 1,
        "Too many segments"
    );
    let mut target = tempfile::NamedTempFile::new_in(parent(output))?;
    let mut position = 0_u64;
    let mut consumed = 16 + len;
    let mut frame_count = 0;
    for segment in &manifest.segments {
        ensure!(
            segment.offset == position && segment.original_len > 0,
            "Invalid or overlapping segment"
        );
        position = position
            .checked_add(segment.original_len)
            .context("Segment overflow")?;
        consumed = consumed
            .checked_add(segment.stored_len)
            .context("Payload overflow")?;
        ensure!(
            position <= manifest.original_bytes && consumed <= file_len,
            "Segment exceeds bounds"
        );
        match segment.kind.as_str() {
            "raw" => {
                ensure!(
                    segment.original_len == segment.stored_len && segment.name.is_none(),
                    "Invalid raw segment"
                );
                copy_exact(&mut file, target.as_file_mut(), segment.stored_len)?;
            }
            "jpeg" => {
                ensure!(
                    segment.original_len <= super::MAX_ENTRY
                        && segment.stored_len <= super::MAX_ENTRY
                        && segment.name.as_deref().is_some_and(super::safe_entry),
                    "Invalid JPEG segment"
                );
                let mut encoded = vec![0; usize::try_from(segment.stored_len)?];
                file.read_exact(&mut encoded)?;
                let restored = fluxdown_media_jpeg::reconstruct_jpeg(
                    &encoded,
                    usize::try_from(segment.original_len)?,
                )
                .context("Could not reconstruct archived JPEG frame")?;
                ensure!(
                    restored.starts_with(b"\xff\xd8\xff") && hash(&restored) == segment.sha256,
                    "Restored JPEG hash differs"
                );
                target.write_all(&restored)?;
                frame_count += 1;
            }
            _ => anyhow::bail!("Unknown segment kind"),
        }
    }
    ensure!(
        position == manifest.original_bytes && consumed == file_len,
        "Archive length differs"
    );
    target.as_file().sync_all()?;
    ensure!(
        crate::util::sha256(target.path())? == manifest.original_sha256,
        "Restored ZIP hash differs"
    );
    let audited = super::audit_zip(target.path(), None, None)?;
    ensure!(
        audited.hash == manifest.original_sha256
            && audited.metadata_hash == manifest.animation_json_sha256,
        "Restored Ugoira audit differs"
    );
    let mut archive = zip::ZipArchive::new(crate::platform::open_read_nofollow(target.path())?)?;
    for frame in &audited.frames {
        let mut entry = archive.by_name(&frame.file)?;
        let mut signature = [0; 3];
        entry.read_exact(&mut signature)?;
        ensure!(
            signature == [0xff, 0xd8, 0xff],
            "Archive contains a non-JPEG frame"
        );
    }
    for segment in manifest.segments.iter().filter(|s| s.kind == "jpeg") {
        let name = segment.name.as_deref().context("Missing frame name")?;
        ensure!(
            audited
                .frames
                .iter()
                .any(|f| f.file == name && f.sha256 == segment.sha256),
            "JPEG segment is not an audited frame"
        );
        let entry = archive.by_name(name)?;
        ensure!(
            entry.compression() == zip::CompressionMethod::Stored
                && entry.data_start() == Some(segment.offset)
                && entry.size() == segment.original_len,
            "JPEG segment does not match the ZIP entry"
        );
    }
    crate::util::publish_noclobber(target.path(), output)?;
    Ok(
        json!({"schema_version":1,"status":"restored","original_zip_sha256":manifest.original_sha256,"original_zip_bytes":manifest.original_bytes,"animation_json_sha256":manifest.animation_json_sha256,"jpeg_frame_count":audited.frames.len(),"transcoded_jpeg_count":frame_count,"frames":audited.frames.iter().map(|f| json!({"name":f.file,"restored_sha256":f.sha256})).collect::<Vec<_>>(),"full_zip_roundtrip_verified":true}),
    )
}
/// Compress eligible stored JPEG members. The input is always retained.
pub fn pack(input: &Path, output: &Path) -> Result<Value> {
    absent(output)?;
    let source = super::audit_zip(input, None, None)?;
    if source.frames.iter().any(|frame| !frame.is_jpeg) {
        ensure!(crate::util::sha256(input)? == source.hash, "Source changed");
        return Ok(
            json!({"schema_version":1,"status":"source_fallback","reason":"non_jpeg_frame","original_zip_sha256":source.hash,"original_zip_bytes":source.id.length}),
        );
    }
    let job = crate::util::private_tempdir(Some(parent(output)), ".ugoira-compact-")?;
    let mut zip = zip::ZipArchive::new(crate::platform::open_read_nofollow(input)?)?;
    let mut frames = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for frame in &source.frames {
        if !seen.insert(frame.file.clone()) {
            continue;
        }
        let mut entry = zip.by_name(&frame.file)?;
        let mut jpeg = Vec::new();
        entry
            .by_ref()
            .take(super::MAX_ENTRY + 1)
            .read_to_end(&mut jpeg)?;
        ensure!(jpeg.starts_with(b"\xff\xd8\xff"), "Source frame changed");
        if entry.compression() != zip::CompressionMethod::Stored {
            continue;
        }
        ensure!(
            jpeg.len() as u64 == entry.size() && hash(&jpeg) == frame.sha256,
            "Frame changed during archive preparation"
        );
        let start = entry.data_start().context("Missing ZIP data offset")?;
        let encoded = fluxdown_media_jpeg::transcode_jpeg(&jpeg, 5)
            .context("Could not reversibly transcode an archived JPEG frame")?;
        let encoded_len = u64::try_from(encoded.len())?;
        if encoded_len < jpeg.len() as u64 {
            let encoded_path = job.path().join(format!("{}.jxl", seen.len()));
            fs::write(&encoded_path, &encoded)?;
            frames.push((
                start,
                jpeg.len() as u64,
                encoded_path,
                encoded_len,
                frame.file.clone(),
                frame.sha256.clone(),
            ));
        }
    }
    frames.sort_by_key(|f| f.0);
    let mut segments = Vec::new();
    let mut cursor = 0;
    for (offset, original_len, _, stored_len, name, digest) in &frames {
        ensure!(
            *offset >= cursor
                && offset
                    .checked_add(*original_len)
                    .is_some_and(|x| x <= source.id.length),
            "Overlapping ZIP entry"
        );
        if *offset > cursor {
            segments.push(Segment {
                offset: cursor,
                original_len: offset - cursor,
                stored_len: offset - cursor,
                kind: "raw".into(),
                sha256: String::new(),
                name: None,
            });
        }
        segments.push(Segment {
            offset: *offset,
            original_len: *original_len,
            stored_len: *stored_len,
            kind: "jpeg".into(),
            sha256: digest.clone(),
            name: Some(name.clone()),
        });
        cursor = offset + original_len;
    }
    if cursor < source.id.length {
        segments.push(Segment {
            offset: cursor,
            original_len: source.id.length - cursor,
            stored_len: source.id.length - cursor,
            kind: "raw".into(),
            sha256: String::new(),
            name: None,
        });
    }
    let manifest = Manifest {
        version: 1,
        original_bytes: source.id.length,
        original_sha256: source.hash.clone(),
        animation_json_sha256: source.metadata_hash.clone(),
        segments,
    };
    let manifest_bytes = serde_json::to_vec(&manifest)?;
    ensure!(
        manifest_bytes.len() as u64 <= MAX_MANIFEST,
        "Manifest exceeds limit"
    );
    let estimated = 16
        + manifest_bytes.len() as u64
        + manifest.segments.iter().map(|s| s.stored_len).sum::<u64>();
    if frames.is_empty() || estimated >= source.id.length {
        ensure!(crate::util::sha256(input)? == source.hash, "Source changed");
        return Ok(
            json!({"schema_version":1,"status":"source_fallback","reason":"not_smaller","original_zip_sha256":source.hash,"original_zip_bytes":source.id.length}),
        );
    }
    let mut staged = tempfile::NamedTempFile::new_in(parent(output))?;
    staged.write_all(MAGIC)?;
    staged.write_all(&(manifest_bytes.len() as u64).to_le_bytes())?;
    staged.write_all(&manifest_bytes)?;
    let mut original = crate::platform::open_read_nofollow(input)?;
    let mut next_frame = 0;
    for segment in &manifest.segments {
        original.seek(SeekFrom::Start(segment.offset))?;
        if segment.kind == "raw" {
            copy_exact(&mut original, staged.as_file_mut(), segment.original_len)?;
        } else {
            let mut encoded = File::open(&frames[next_frame].2)?;
            copy_exact(&mut encoded, staged.as_file_mut(), segment.stored_len)?;
            next_frame += 1;
        }
    }
    staged.as_file().sync_all()?;
    ensure!(
        staged.as_file().metadata()?.len() == estimated,
        "Archive size differs from manifest"
    );
    ensure!(
        crate::util::sha256(input)? == source.hash,
        "Source changed during archive preparation"
    );
    let restored = job.path().join("roundtrip.zip");
    restore(staged.path(), &restored)?;
    ensure!(
        crate::util::sha256(&restored)? == source.hash,
        "ZIP roundtrip failed"
    );
    let compact_sha256 = crate::util::sha256(staged.path())?;
    crate::util::publish_noclobber(staged.path(), output)?;
    Ok(
        json!({"schema_version":1,"status":"optimized","original_zip_sha256":source.hash,"original_zip_bytes":source.id.length,"compact_sha256":compact_sha256,"compact_bytes":estimated,"full_zip_roundtrip_verified":true,"jpeg_frame_count":source.frames.len(),"transcoded_jpeg_count":frames.len(),"frames":source.frames.iter().map(|f| json!({"name":f.file,"restored_sha256":f.sha256})).collect::<Vec<_>>(),"animation_json_sha256":source.metadata_hash,"source_retained":true}),
    )
}
