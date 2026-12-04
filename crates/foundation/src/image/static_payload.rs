//! Encoded static-image payload measurement.
//!
//! Size decisions use only encoded image payload bytes. Container metadata is
//! never used as a substitute when measurement fails.

use super::format_detect::{FormatKind, detect_true_format};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

const JPEG_SOI: [u8; 2] = [0xFF, 0xD8];
const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
const JXL_CODESTREAM: [u8; 2] = [0xFF, 0x0A];
const JXL_CONTAINER: [u8; 12] = [
    0x00, 0x00, 0x00, 0x0C, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A,
];

/// Measure encoded image bytes while excluding container metadata.
///
/// # Errors
/// Fails closed when the format is not static image media or cannot be
/// measured exactly; callers must preserve the source rather than compare
/// complete file sizes.
pub fn measure(path: &Path) -> anyhow::Result<u64> {
    let format = detect_true_format(path).map_err(|error| anyhow::anyhow!("{error}"))?;
    measure_as(path, format)
}

/// Measure an already detected static format.
///
/// # Errors
/// Returns an error for unsupported/non-static formats and malformed payloads.
pub fn measure_as(path: &Path, format: FormatKind) -> anyhow::Result<u64> {
    match format {
        FormatKind::Jpeg => jpeg(path),
        FormatKind::Tiff => super::image_formats::tiff_family::measure_encoded_bytes(path),
        FormatKind::Png => png(path),
        FormatKind::Avif | FormatKind::Heic | FormatKind::Heif => isobmff_mdat(path),
        FormatKind::Jxl => jxl(path),
        FormatKind::WebP
        | FormatKind::Gif
        | FormatKind::Bmp
        | FormatKind::Qoi
        | FormatKind::Jp2
        | FormatKind::Ico
        | FormatKind::Exr
        | FormatKind::Flif
        | FormatKind::Psd
        | FormatKind::Pnm
        | FormatKind::Dds => crate::metadata::stripped_embedded_metadata_size(path)
            .map_err(|error| anyhow::anyhow!("metadata-free image measurement failed: {error}")),
        FormatKind::Mp4
        | FormatKind::Mov
        | FormatKind::Mkv
        | FormatKind::Webm
        | FormatKind::Unknown => {
            anyhow::bail!("pure static-image payload measurement is unsupported for {format:?}")
        }
    }
}

/// JPEG bytes excluding `APPn` and COM metadata segments.
///
/// # Errors
/// Returns an error for malformed or truncated JPEG streams.
pub fn jpeg(path: &Path) -> anyhow::Result<u64> {
    let file = std::fs::File::open(path)?;
    let total_size = file.metadata()?.len();
    jpeg_stream(file, total_size, false)
}

/// A TIFF JPEG chunk must contain its own coding tables and a complete image.
pub(super) fn jpeg_stream(
    reader: impl Read,
    total_size: u64,
    standalone_chunk: bool,
) -> anyhow::Result<u64> {
    let mut file = BufReader::new(reader).take(total_size);
    let mut quantization = false;
    let mut huffman = false;
    let mut dct_frame = false;
    let mut scan = false;
    let mut signature = [0_u8; 2];
    file.read_exact(&mut signature)?;
    anyhow::ensure!(signature == JPEG_SOI, "invalid JPEG SOI marker");

    let mut metadata_size = 0_u64;
    let mut in_scan = false;
    loop {
        let mut byte = [0_u8; 1];
        let (marker, marker_size) = if in_scan {
            loop {
                let buffer = file.fill_buf()?;
                anyhow::ensure!(!buffer.is_empty(), "truncated JPEG scan");
                let length = buffer.len();
                let entropy = buffer
                    .iter()
                    .position(|&value| value == 0xFF)
                    .unwrap_or(length);
                file.consume(entropy);
                if entropy == length {
                    continue;
                }
                file.read_exact(&mut byte)?;
                let mut marker_size = 1_u64;
                let marker = loop {
                    file.read_exact(&mut byte)?;
                    marker_size += 1;
                    if byte[0] != 0xFF {
                        break byte[0];
                    }
                };
                if marker == 0x00 || (0xD0..=0xD7).contains(&marker) {
                    continue;
                }
                break (marker, marker_size);
            }
        } else {
            file.read_exact(&mut byte)?;
            anyhow::ensure!(byte[0] == 0xFF, "data outside JPEG scan");
            let mut marker_size = 1_u64;
            let marker = loop {
                file.read_exact(&mut byte)?;
                marker_size += 1;
                if byte[0] != 0xFF {
                    break byte[0];
                }
            };
            (marker, marker_size)
        };

        if marker == 0xD9 {
            anyhow::ensure!(
                !standalone_chunk
                    || (quantization && huffman && dct_frame && scan && file.limit() == 0),
                "TIFF JPEG chunk is not a complete standalone JPEG"
            );
            return (total_size - file.limit())
                .checked_sub(metadata_size)
                .ok_or_else(|| anyhow::anyhow!("JPEG metadata exceeds file size"));
        }
        anyhow::ensure!(marker != 0x00 && marker != 0xD8, "invalid JPEG marker");
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }

        match marker {
            0xDB => quantization = true,
            0xC4 => huffman = true,
            0xC0..=0xC2 => dct_frame = true,
            0xDA => scan = true,
            _ => {}
        }
        let mut length_bytes = [0_u8; 2];
        file.read_exact(&mut length_bytes)?;
        let segment_length = u16::from_be_bytes(length_bytes);
        anyhow::ensure!(segment_length >= 2, "invalid JPEG segment length");
        let payload_size = u64::from(segment_length - 2);
        anyhow::ensure!(file.limit() >= payload_size, "truncated JPEG segment");
        if (0xE0..=0xEF).contains(&marker) || marker == 0xFE {
            metadata_size = metadata_size
                .checked_add(marker_size + u64::from(segment_length))
                .ok_or_else(|| anyhow::anyhow!("JPEG metadata size overflow"))?;
        }
        let mut remaining = usize::from(segment_length - 2);
        while remaining > 0 {
            let count = remaining.min(file.fill_buf()?.len());
            anyhow::ensure!(count > 0, "truncated JPEG segment payload");
            file.consume(count);
            remaining -= count;
        }
        in_scan = marker == 0xDA;
    }
}

/// PNG structural and encoded pixel payload bytes.
///
/// # Errors
/// Returns an error for malformed or incomplete PNG streams.
pub fn png(path: &Path) -> anyhow::Result<u64> {
    let total_size = std::fs::metadata(path)?.len();
    let mut file = std::fs::File::open(path)?;
    let mut signature = [0_u8; 8];
    file.read_exact(&mut signature)?;
    anyhow::ensure!(signature == PNG_SIGNATURE, "invalid PNG signature");

    let mut pure_size = 0_u64;
    let mut saw_ihdr = false;
    let mut saw_idat = false;
    let mut saw_iend = false;
    while file.stream_position()? < total_size {
        let mut header = [0_u8; 8];
        file.read_exact(&mut header)?;
        let payload_size = u64::from(u32::from_be_bytes([
            header[0], header[1], header[2], header[3],
        ]));
        let chunk_type = &header[4..8];
        anyhow::ensure!(
            file.stream_position()?
                .checked_add(payload_size)
                .and_then(|end| end.checked_add(4))
                .is_some_and(|end| end <= total_size),
            "truncated PNG chunk"
        );
        if matches!(chunk_type, b"IHDR" | b"PLTE" | b"tRNS" | b"IDAT") {
            pure_size = pure_size
                .checked_add(payload_size)
                .ok_or_else(|| anyhow::anyhow!("PNG payload size overflow"))?;
        }
        saw_ihdr |= chunk_type == b"IHDR";
        saw_idat |= chunk_type == b"IDAT";
        saw_iend |= chunk_type == b"IEND";
        file.seek(SeekFrom::Current(i64::try_from(payload_size + 4)?))?;
        if saw_iend {
            break;
        }
    }
    anyhow::ensure!(saw_ihdr && saw_idat && saw_iend, "incomplete PNG image");
    Ok(pure_size)
}

/// Sum `mdat` payload bytes in an AVIF/HEIF container.
///
/// # Errors
/// Returns an error for malformed boxes or a missing media payload.
pub fn isobmff_mdat(path: &Path) -> anyhow::Result<u64> {
    let total_size = std::fs::metadata(path)?.len();
    let mut file = std::fs::File::open(path)?;
    let mut offset = 0_u64;
    let mut pure_size = 0_u64;
    let mut box_count = 0_u32;

    while offset < total_size {
        box_count = box_count.saturating_add(1);
        anyhow::ensure!(
            box_count <= crate::infra::constants::MAX_AVIF_BOXES,
            "ISOBMFF payload probe exceeded box count limit"
        );
        anyhow::ensure!(total_size - offset >= 8, "truncated ISOBMFF box header");
        let mut header = [0_u8; 8];
        file.read_exact(&mut header)?;
        let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let mut header_size = 8_u64;
        let box_size = match size32 {
            0 => total_size - offset,
            1 => {
                let mut extended = [0_u8; 8];
                file.read_exact(&mut extended)?;
                header_size = 16;
                u64::from_be_bytes(extended)
            }
            size => u64::from(size),
        };
        anyhow::ensure!(
            box_size >= header_size && box_size <= total_size - offset,
            "invalid ISOBMFF box size"
        );
        if &header[4..8] == b"mdat" {
            pure_size = pure_size
                .checked_add(box_size - header_size)
                .ok_or_else(|| anyhow::anyhow!("ISOBMFF payload size overflow"))?;
        }
        offset += box_size;
        file.seek(SeekFrom::Start(offset))?;
    }
    anyhow::ensure!(pure_size > 0, "ISOBMFF container has no mdat payload");
    Ok(pure_size)
}

/// JXL codestream bytes excluding all container metadata boxes.
///
/// # Errors
/// Returns an error for malformed/truncated JXL streams.
pub fn jxl(path: &Path) -> anyhow::Result<u64> {
    inspect_jxl_boxes(path, |_, _, _| Ok(()))
}

/// Compare the ordered contents of boxes that are independent of the JPEG reconstruction.
///
/// # Errors
/// Rejects malformed containers and any added, removed, or changed ancillary box.
pub fn verify_jxl_recompression_boxes(source: &Path, candidate: &Path) -> anyhow::Result<()> {
    let boxes = |path: &Path| {
        let mut receipts = Vec::new();
        inspect_jxl_boxes(path, |kind, file, size| {
            if !matches!(&kind, b"JXL " | b"jxll" | b"jbrd" | b"jxlc" | b"jxlp") {
                anyhow::ensure!(
                    receipts.len() < 1024,
                    "too many JXL ancillary boxes to normalize"
                );
                let mut hasher = blake3::Hasher::new();
                let read = std::io::copy(&mut file.take(size), &mut hasher)?;
                anyhow::ensure!(read == size, "truncated JXL ancillary box");
                receipts.push((kind, size, hasher.finalize()));
            }
            Ok(())
        })?;
        Ok::<_, anyhow::Error>(receipts)
    };
    anyhow::ensure!(
        boxes(source)? == boxes(candidate)?,
        "JXL normalization would change independent container metadata or auxiliary data"
    );
    Ok(())
}

fn inspect_jxl_boxes(
    path: &Path,
    mut inspect: impl FnMut([u8; 4], &mut std::fs::File, u64) -> anyhow::Result<()>,
) -> anyhow::Result<u64> {
    let total_size = std::fs::metadata(path)?.len();
    let mut file = std::fs::File::open(path)?;
    let mut magic = [0_u8; 2];
    file.read_exact(&mut magic)?;
    if magic == JXL_CODESTREAM {
        return Ok(total_size);
    }

    file.seek(SeekFrom::Start(0))?;
    let mut container_magic = [0_u8; 12];
    file.read_exact(&mut container_magic)?;
    anyhow::ensure!(
        container_magic == JXL_CONTAINER,
        "unrecognized JXL container"
    );

    file.seek(SeekFrom::Start(0))?;
    let mut offset = 0_u64;
    let mut pure_size = 0_u64;
    while offset < total_size {
        anyhow::ensure!(total_size - offset >= 8, "truncated JXL box header");
        let mut header = [0_u8; 8];
        file.read_exact(&mut header)?;
        let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let mut header_size = 8_u64;
        let box_size = match size32 {
            0 => total_size - offset,
            1 => {
                let mut extended = [0_u8; 8];
                file.read_exact(&mut extended)?;
                header_size = 16;
                u64::from_be_bytes(extended)
            }
            size => u64::from(size),
        };
        anyhow::ensure!(
            box_size >= header_size && box_size <= total_size - offset,
            "invalid JXL box size"
        );
        let payload = box_size - header_size;
        inspect(
            [header[4], header[5], header[6], header[7]],
            &mut file,
            payload,
        )?;
        match &header[4..8] {
            b"jxlp" => {
                anyhow::ensure!(payload >= 4, "short JXL jxlp sequence header");
                pure_size = pure_size
                    .checked_add(payload - 4)
                    .ok_or_else(|| anyhow::anyhow!("JXL payload size overflow"))?;
            }
            b"jxlc" => {
                pure_size = pure_size
                    .checked_add(payload)
                    .ok_or_else(|| anyhow::anyhow!("JXL payload size overflow"))?;
            }
            _ => {}
        }
        offset += box_size;
        file.seek(SeekFrom::Start(offset))?;
    }
    anyhow::ensure!(pure_size > 0, "JXL container has no codestream payload");
    Ok(pure_size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn synthetic_tiff(tags: &[(u16, u32)], next: u32, chunks: &[u8]) -> Vec<u8> {
        let mut data = b"II\x2a\0\x08\0\0\0".to_vec();
        data.extend(u16::try_from(tags.len()).unwrap().to_le_bytes());
        for &(tag, value) in tags {
            data.extend(tag.to_le_bytes());
            let kind: u16 = if matches!(tag, 258 | 259 | 262 | 277 | 284) {
                3
            } else {
                4
            };
            data.extend(kind.to_le_bytes());
            data.extend(1u32.to_le_bytes());
            data.extend(value.to_le_bytes());
        }
        data.extend(next.to_le_bytes());
        data.extend(chunks);
        data
    }

    #[test]
    fn tiff_counts_disjoint_strips_and_padded_tiles() -> anyhow::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let mut strips = synthetic_tiff(
            &[
                (256, 3),
                (257, 2),
                (258, 8),
                (259, 1),
                (262, 1),
                (273, 122),
                (277, 1),
                (278, 1),
                (279, 130),
            ],
            0,
            &[],
        );
        for index in [5, 8] {
            let count = 10 + index * 12 + 4;
            strips[count..count + 4].copy_from_slice(&2_u32.to_le_bytes());
        }
        for v in [138_u32, 143, 3, 3] {
            strips.extend(v.to_le_bytes());
        }
        strips.extend([1, 2, 3, 0, 0, 4, 5, 6]);
        std::fs::write(file.path(), &strips)?;
        assert_eq!(measure_as(file.path(), FormatKind::Tiff)?, 6);
        for (offset, value) in [(126, 140_u32), (126, 130), (130, 4)] {
            let mut bad = strips.clone();
            bad[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            std::fs::write(file.path(), bad)?;
            assert!(measure_as(file.path(), FormatKind::Tiff).is_err());
        }
        let tiled = synthetic_tiff(
            &[
                (256, 3),
                (257, 3),
                (258, 8),
                (259, 1),
                (262, 1),
                (277, 1),
                (322, 16),
                (323, 16),
                (324, 134),
                (325, 256),
            ],
            0,
            &[0; 256],
        );
        std::fs::write(file.path(), tiled)?;
        assert_eq!(measure_as(file.path(), FormatKind::Tiff)?, 256);
        Ok(())
    }

    #[test]
    fn tiff_chunks_exclude_headers_alignment_and_jpeg_metadata() -> anyhow::Result<()> {
        let img = image::GrayImage::from_pixel(3, 3, image::Luma([64]));
        let mut jpeg = Vec::new();
        image::DynamicImage::ImageLuma8(img).write_to(
            &mut std::io::Cursor::new(&mut jpeg),
            image::ImageFormat::Jpeg,
        )?;
        let file = tempfile::NamedTempFile::new()?;
        let tags = [
            (256, 3),
            (257, 3),
            (258, 8),
            (259, 7),
            (262, 1),
            (273, 122),
            (277, 1),
            (278, 3),
            (279, u32::try_from(jpeg.len())?),
        ];
        let pure = jpeg_stream(jpeg.as_slice(), u64::try_from(jpeg.len())?, false)?;
        assert!(pure < u64::try_from(jpeg.len())?);
        let mut data = synthetic_tiff(&tags, 0, &jpeg);
        data.extend([0; 5]);
        std::fs::write(file.path(), &data)?;
        assert_eq!(measure_as(file.path(), FormatKind::Tiff)?, pure);
        // Derive a metadata-free JPEG from this fixture's single leading JFIF segment.
        assert_eq!(&jpeg[2..4], &[0xff, 0xe0]);
        let jfif_end = 4 + usize::from(u16::from_be_bytes([jpeg[4], jpeg[5]]));
        let raster = [&jpeg[..2], &jpeg[jfif_end..]].concat();
        let mut clean_tags = tags;
        clean_tags[8].1 = u32::try_from(raster.len())?;
        std::fs::write(file.path(), synthetic_tiff(&clean_tags, 0, &raster))?;
        let digest = crate::image_formats::tiff_family::primary_jpeg_strip_digest;
        let length = u64::try_from(raster.len())?;
        assert_eq!(
            digest(file.path(), 122, length)?,
            Some(blake3::hash(&raster))
        );
        assert_eq!(digest(file.path(), 123, length)?, None);
        let comment = [&raster[..2], b"\xff\xfe\x00\x06note", &raster[2..]].concat();
        clean_tags[8].1 = u32::try_from(comment.len())?;
        std::fs::write(file.path(), synthetic_tiff(&clean_tags, 0, &comment))?;
        assert_eq!(
            digest(file.path(), 122, u64::try_from(comment.len())?)?,
            None
        );
        for (i, value) in [(5, 121), (5, u32::MAX), (7, 1), (8, 0)] {
            let mut modified = tags;
            modified[i].1 = value;
            std::fs::write(file.path(), synthetic_tiff(&modified, 0, &jpeg))?;
            assert!(measure_as(file.path(), FormatKind::Tiff).is_err());
        }
        std::fs::write(file.path(), synthetic_tiff(&tags, 8, &jpeg))?;
        assert!(measure_as(file.path(), FormatKind::Tiff).is_err());
        let mut shared = tags.to_vec();
        shared.push((347, 0));
        std::fs::write(file.path(), synthetic_tiff(&shared, 0, &jpeg))?;
        assert!(measure_as(file.path(), FormatKind::Tiff).is_err());
        let mut raw = tags;
        raw[3].1 = 1;
        raw[8].1 = 9;
        std::fs::write(file.path(), synthetic_tiff(&raw, 0, &[0; 9]))?;
        assert_eq!(measure_as(file.path(), FormatKind::Tiff)?, 9);
        Ok(())
    }

    #[test]
    fn metadata_never_counts_as_jpeg_payload() -> anyhow::Result<()> {
        let mut file = tempfile::Builder::new().suffix(".jpg").tempfile()?;
        let bytes = [
            &[0xFF, 0xD8][..],
            &[0xFF, 0xE1, 0x00, 0x06, 1, 2, 3, 4],
            &[0xFF, 0xDA, 0x00, 0x04, 5, 6, 7, 8],
            &[0xFF, 0xD9],
        ]
        .concat();
        file.write_all(&bytes)?;
        assert_eq!(jpeg(file.path())?, u64::try_from(bytes.len() - 8)?);
        Ok(())
    }

    #[test]
    fn malformed_payload_fails_instead_of_using_complete_file_size() -> anyhow::Result<()> {
        let mut file = tempfile::Builder::new().suffix(".png").tempfile()?;
        file.write_all(&PNG_SIGNATURE)?;
        file.write_all(&10_u32.to_be_bytes())?;
        file.write_all(b"IDAT")?;
        file.write_all(&[1, 2])?;
        assert!(png(file.path()).is_err());
        Ok(())
    }
}
