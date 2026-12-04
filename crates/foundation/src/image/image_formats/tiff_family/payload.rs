//! Measure only the primary image's encoded chunks, excluding TIFF structures and padding.

use super::{probe_ifds, read_tiff_u16, read_tiff_u32, read_tiff_u64};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Default)]
pub(super) struct Layout {
    structures: Vec<(u64, u64)>,
    values: BTreeMap<u16, Vec<u64>>,
}

impl Layout {
    pub(super) fn reserve_structure(&mut self, start: u64, end: u64) {
        self.structures.push((start, end));
    }

    pub(super) fn observe(
        &mut self,
        file: &mut File,
        tag: u16,
        little: bool,
        big: bool,
        length: u64,
    ) -> Result<()> {
        // An offset into a separate IFD or a shared JPEG table needs a different proof.
        ensure!(
            !matches!(tag, 330 | 347 | 34665 | 34853),
            "shared tables or auxiliary TIFF directories"
        );
        let typ = read_tiff_u16(file, little)?;
        let count = if big {
            read_tiff_u64(file, little)?
        } else {
            u64::from(read_tiff_u32(file, little)?)
        };
        let width = match typ {
            1 | 2 | 6 | 7 => 1,
            3 | 8 => 2,
            4 | 9 | 11 => 4,
            5 | 10 | 12 | 16 | 17 => 8,
            _ => bail!("unknown TIFF field storage"),
        };
        let bytes = count
            .checked_mul(width)
            .context("TIFF field size overflow")?;
        ensure!(bytes > 0, "empty TIFF descriptor");
        let inline = if big { 8 } else { 4 };
        let value_start = if bytes > inline {
            let at = if big {
                read_tiff_u64(file, little)?
            } else {
                u64::from(read_tiff_u32(file, little)?)
            };
            let end = at
                .checked_add(bytes)
                .context("TIFF field offset overflow")?;
            ensure!(end <= length, "TIFF field outside file");
            self.reserve_structure(at, end);
            at
        } else {
            file.stream_position()?
        };
        if !matches!(tag, 256 | 257 | 258 | 259 | 273 | 277..=279 | 284 | 322..=325) {
            return Ok(());
        }
        ensure!(
            matches!(typ, 3 | 4 | 16),
            "invalid TIFF chunk descriptor type"
        );
        let array = matches!(tag, 258 | 273 | 279 | 324 | 325);
        ensure!(
            count == 1 || (array && count <= 65_536),
            "invalid or excessive TIFF chunk descriptor count"
        );
        file.seek(SeekFrom::Start(value_start))?;
        let values = (0..count)
            .map(|_| match typ {
                3 => read_tiff_u16(file, little).map(u64::from),
                4 => read_tiff_u32(file, little).map(u64::from),
                _ => read_tiff_u64(file, little),
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        self.values.insert(tag, values);
        Ok(())
    }

    fn scalar(&self, tag: u16, default: u64) -> u64 {
        self.values
            .get(&tag)
            .and_then(|values| values.first())
            .copied()
            .unwrap_or(default)
    }

    fn raw_chunk_size(&self, index: u64, chunks_per_plane: u64, strips: bool) -> Result<u64> {
        let samples = self.scalar(277, 1);
        let bits = self.values.get(&258).map_or(&[1][..], Vec::as_slice);
        ensure!(
            bits.len() == 1 || u64::try_from(bits.len())? == samples,
            "invalid TIFF sample depths"
        );
        let bits_per_pixel = if self.scalar(284, 1) == 2 {
            bits[if bits.len() == 1 {
                0
            } else {
                usize::try_from(index / chunks_per_plane)?
            }]
        } else if bits.len() == 1 {
            bits[0]
                .checked_mul(samples)
                .context("TIFF sample size overflow")?
        } else {
            bits.iter().sum()
        };
        let (columns, rows) = if strips {
            let rows = self.scalar(278, u64::from(u32::MAX));
            let start_row = (index % chunks_per_plane)
                .checked_mul(rows)
                .context("TIFF strip position overflow")?;
            (
                self.scalar(256, 0),
                rows.min(self.scalar(257, 0) - start_row),
            )
        } else {
            (self.scalar(322, 0), self.scalar(323, 0))
        };
        columns
            .checked_mul(bits_per_pixel)
            .map(|bits| bits.div_ceil(8))
            .and_then(|bytes| bytes.checked_mul(rows))
            .context("TIFF raw chunk size overflow")
    }

    fn measure(mut self, file: &mut File, file_len: u64) -> Result<u64> {
        let width = self.scalar(256, 0);
        let height = self.scalar(257, 0);
        let samples = self.scalar(277, 1);
        ensure!(
            width > 0 && height > 0 && samples > 0,
            "missing raster geometry"
        );
        let planes = match self.scalar(284, 1) {
            1 => 1,
            2 => samples,
            _ => bail!("unknown TIFF planar configuration"),
        };
        let compression = self.scalar(259, 1);
        ensure!(
            matches!(compression, 1 | 5 | 7 | 8 | 32_946 | 32_773),
            "unproven TIFF chunk compression"
        );
        let strips = self.values.contains_key(&273) || self.values.contains_key(&279);
        let tiles = (322..=325).any(|tag| self.values.contains_key(&tag));
        ensure!(strips != tiles, "conflicting or missing TIFF chunk layout");
        let (offset_tag, size_tag, per_plane) = if strips {
            let rows = self.scalar(278, u64::from(u32::MAX));
            ensure!(rows > 0, "empty TIFF strip height");
            (273, 279, height.div_ceil(rows))
        } else {
            let w = self.scalar(322, 0);
            let h = self.scalar(323, 0);
            ensure!(w > 0 && h > 0, "empty TIFF tile geometry");
            (
                324,
                325,
                width
                    .div_ceil(w)
                    .checked_mul(height.div_ceil(h))
                    .context("tile count overflow")?,
            )
        };
        let expected = per_plane
            .checked_mul(planes)
            .context("TIFF chunk count overflow")?;
        let offsets = self
            .values
            .get(&offset_tag)
            .context("missing TIFF chunk offsets")?;
        let sizes = self
            .values
            .get(&size_tag)
            .context("missing TIFF chunk sizes")?;
        ensure!(
            offsets.len() == sizes.len() && u64::try_from(offsets.len())? == expected,
            "TIFF chunk count disagrees with raster"
        );
        let mut ranges = std::mem::take(&mut self.structures);
        for (index, (&start, &bytes)) in offsets.iter().zip(sizes).enumerate() {
            if compression == 1 {
                ensure!(
                    self.raw_chunk_size(u64::try_from(index)?, per_plane, strips)? == bytes,
                    "raw TIFF chunk size disagrees with raster"
                );
            }
            let end = start
                .checked_add(bytes)
                .context("TIFF chunk end overflow")?;
            ensure!(bytes > 0 && end <= file_len, "TIFF chunk outside file");
            ranges.push((start, end));
        }
        ranges.sort_unstable();
        ensure!(
            ranges.windows(2).all(|pair| pair[0].1 <= pair[1].0),
            "overlapping TIFF data or metadata"
        );
        let mut total = 0u64;
        for (&offset, &bytes) in offsets.iter().zip(sizes) {
            total += if compression == 7 {
                file.seek(SeekFrom::Start(offset))?;
                crate::image::static_payload::jpeg_stream(&mut *file, bytes, true)?
            } else {
                bytes
            };
        }
        Ok(total) // Disjoint in-file ranges bound the sum by file_len.
    }
}

/// Measure one ordinary static TIFF raster with independently bounded strips or tiles.
/// # Errors
/// Rejects unsupported structures, shared data or extents that cannot be proven.
pub fn measure_encoded_bytes(path: &Path) -> Result<u64> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut layout = Layout::default();
    ensure!(
        !probe_ifds(&mut file, None, Some(&mut layout))?,
        "TIFF requires original-container preservation"
    );
    layout.measure(&mut file, file_len)
}

/// `ExifTool` can expose the sole primary JPEG strip as `IFD0:PreviewImage`.
/// An independent preview, nested metadata or an unsupported layout stays subject to audit.
///
/// # Errors
/// Returns an error when the TIFF structure or strip cannot be read and measured.
pub fn primary_jpeg_strip_digest(
    path: &Path,
    start: u64,
    length: u64,
) -> Result<Option<blake3::Hash>> {
    let mut file = File::open(path)?;
    let mut layout = Layout::default();
    if probe_ifds(&mut file, None, Some(&mut layout))?
        || layout.scalar(259, 1) != 7
        || layout.values.get(&273).map(Vec::as_slice) != Some(&[start])
        || layout.values.get(&279).map(Vec::as_slice) != Some(&[length])
    {
        return Ok(None);
    }
    let file_len = file.metadata()?.len();
    let image_bytes = layout.measure(&mut file, file_len)?;
    if image_bytes != length {
        // Accept only the exact default codec header. A thumbnail, density, custom
        // APP payload or comment has independent meaning and must remain visible.
        const ADOBE: &[u8] = b"\xff\xd8\xff\xee\x00\x0eAdobe\x00\x64\x00\x00\x00\x00\x00";
        const JFIF: &[u8] = b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00";
        let Some(header) = [ADOBE, JFIF]
            .into_iter()
            .find(|bytes| u64::try_from(bytes.len() - 2).ok() == length.checked_sub(image_bytes))
        else {
            return Ok(None);
        };
        file.seek(SeekFrom::Start(start))?;
        let mut prefix = [0_u8; JFIF.len()];
        file.read_exact(&mut prefix[..header.len()])?;
        if &prefix[..header.len()] != header {
            return Ok(None);
        }
    }
    file.seek(SeekFrom::Start(start))?;
    let mut hasher = blake3::Hasher::new();
    let bytes = std::io::copy(&mut file.take(length), &mut hasher)?;
    Ok((bytes == length).then(|| hasher.finalize()))
}
