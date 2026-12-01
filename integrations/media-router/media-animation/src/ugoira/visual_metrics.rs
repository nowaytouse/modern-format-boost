//! Full native-resolution pixel fidelity metrics. This is a declared local proxy,
//! not a perceptual oracle or a claim of a globally optimal encode.

use anyhow::{Result, ensure};
use image::{AnimationDecoder, codecs::gif::GifDecoder};
use serde::Serialize;
use std::{
    collections::HashMap,
    fs::File,
    io::{BufReader, Read},
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Score {
    pub mean_ssim: f64,
    pub worst_ssim: f64,
    pub mean_mse: f64,
    pub frames_scored: usize,
    pub total_frames: usize,
    pub metric_scope: &'static str,
    pub metric_kind: &'static str,
    pub method: &'static str,
    pub reference: &'static str,
    pub sampled: bool,
    pub no_resize: bool,
    pub dimensions: [u32; 2],
    pub scored_duration_ms: u64,
    pub total_duration_ms: u64,
    pub coverage_fraction: f64,
    pub alpha_exact: bool,
}

/// Every pixel belongs to one block, including partial blocks on the right/bottom.
/// SSIM uses population moments, C1=(.01*255)^2, C2=(.03*255)^2, equal RGB
/// channel weighting, and pixel-weighted 8x8 blocks. MSE uses all visible RGB
/// pixels. Alpha must match exactly; hidden RGB beneath transparent pixels is
/// immaterial and is normalized to zero on both sides.
#[derive(Clone, Copy)]
struct Moments {
    sum: [u32; 3],
    squares: [u32; 3],
}

struct PreparedReference {
    image: image::RgbaImage,
    blocks: Arc<Vec<Moments>>,
}

impl PreparedReference {
    fn new(image: image::RgbaImage, deadline: Option<Instant>) -> Result<Self> {
        let (width, height) = image.dimensions();
        let block_count = (width as usize)
            .div_ceil(8)
            .saturating_mul((height as usize).div_ceil(8));
        let mut blocks = Vec::with_capacity(block_count);
        let raw = image.as_raw();
        for top in (0..height).step_by(8) {
            if let Some(deadline) = deadline {
                super::budget::remaining(deadline, "full pixel scoring")?;
            }
            for left in (0..width).step_by(8) {
                let mut moments = Moments {
                    sum: [0; 3],
                    squares: [0; 3],
                };
                for y in top..(top + 8).min(height) {
                    let start = ((y as usize * width as usize) + left as usize) * 4;
                    let end = start + ((left + 8).min(width) - left) as usize * 4;
                    for pixel in raw[start..end].as_chunks::<4>().0 {
                        for c in 0..3 {
                            let value = if pixel[3] == 0 {
                                0
                            } else {
                                u32::from(pixel[c])
                            };
                            moments.sum[c] += value;
                            moments.squares[c] += value * value;
                        }
                    }
                }
                blocks.push(moments);
            }
        }
        Ok(Self {
            image,
            blocks: Arc::new(blocks),
        })
    }

    fn bytes(&self) -> usize {
        self.image.as_raw().capacity()
    }
}

fn frame_score_prepared(
    reference: &PreparedReference,
    actual: &image::RgbaImage,
    deadline: Option<Instant>,
) -> Result<(f64, f64, bool)> {
    ensure!(
        reference.image.dimensions() == actual.dimensions(),
        "Scoring dimensions differ"
    );
    let (width, height) = reference.image.dimensions();
    let reference_raw = reference.image.as_raw();
    let actual_raw = actual.as_raw();
    let mut block_index = 0;
    let mut ssim_sum = 0.0;
    let mut mse_sum = 0.0;
    // GIF dimensions are at most 65535 per axis, so their complete RGB sum of
    // squared byte differences is below 2^53 and every old f64 addition is exact.
    let exact_integer_mse = width <= 65535 && height <= 65535;
    let mut integer_mse = 0u64;
    let mut alpha_exact = true;
    for top in (0..height).step_by(8) {
        if let Some(deadline) = deadline {
            super::budget::remaining(deadline, "full pixel scoring")?;
        }
        for left in (0..width).step_by(8) {
            let right = (left + 8).min(width);
            let bottom = (top + 8).min(height);
            let n = f64::from((right - left) * (bottom - top));
            let moments = reference.blocks[block_index];
            block_index += 1;
            let mut sy = [0u32; 3];
            let mut yy = [0u32; 3];
            let mut xy = [0u32; 3];
            for y in top..bottom {
                let start = ((y as usize * width as usize) + left as usize) * 4;
                let end = start + (right - left) as usize * 4;
                for (a, b) in reference_raw[start..end]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(actual_raw[start..end].as_chunks::<4>().0)
                {
                    alpha_exact &= a[3] == b[3];
                    let a = if a[3] == 0 { &[0; 4] } else { a };
                    let b = if b[3] == 0 { &[0; 4] } else { b };
                    for c in 0..3 {
                        let av = u32::from(a[c]);
                        let bv = u32::from(b[c]);
                        sy[c] += bv;
                        yy[c] += bv * bv;
                        xy[c] += av * bv;
                        if !exact_integer_mse {
                            mse_sum += (f64::from(av) - f64::from(bv)).powi(2);
                        }
                    }
                }
            }
            let mut block = 0.0;
            for c in 0..3 {
                if exact_integer_mse {
                    integer_mse +=
                        u64::from(moments.squares[c]) + u64::from(yy[c]) - 2 * u64::from(xy[c]);
                }
                let mx = f64::from(moments.sum[c]) / n;
                let my = f64::from(sy[c]) / n;
                let vx = (f64::from(moments.squares[c]) / n - mx * mx).max(0.0);
                let vy = (f64::from(yy[c]) / n - my * my).max(0.0);
                let cov = f64::from(xy[c]) / n - mx * my;
                block += ((2.0 * mx * my + 6.5025) * (2.0 * cov + 58.5225))
                    / ((mx * mx + my * my + 6.5025) * (vx + vy + 58.5225));
            }
            ssim_sum += block / 3.0 * n;
        }
    }
    let pixels = f64::from(width) * f64::from(height);
    if exact_integer_mse {
        mse_sum = integer_mse as f64;
    }
    Ok((
        (ssim_sum / pixels).clamp(-1.0, 1.0),
        mse_sum / (pixels * 3.0),
        alpha_exact,
    ))
}

#[derive(Clone, Copy, Default)]
struct BlockScore {
    ssim_weighted: f64,
    squared_error: u64,
    alpha_exact: bool,
}

// Workers compute independent blocks. The caller folds the results in the
// original row-major order, preserving the floating-point addition sequence.
fn frame_score_workers(
    reference: &PreparedReference,
    actual: &image::RgbaImage,
    deadline: Option<Instant>,
    workers: usize,
) -> Result<FrameScore> {
    ensure!(
        reference.image.dimensions() == actual.dimensions(),
        "Scoring dimensions differ"
    );
    let (width, height) = reference.image.dimensions();
    let cols = (width as usize).div_ceil(8);
    let rows = (height as usize).div_ceil(8);
    let count = cols
        .checked_mul(rows)
        .ok_or_else(|| anyhow::anyhow!("Scoring block count overflow"))?;
    let bytes = count
        .checked_mul(std::mem::size_of::<BlockScore>())
        .ok_or_else(|| anyhow::anyhow!("Scoring buffer size overflow"))?;
    if workers <= 1
        || u64::from(width) * u64::from(height) < 256 * 1024
        || width > 65535
        || height > 65535
        || bytes > 8 * 1024 * 1024
    {
        return frame_score_prepared(reference, actual, deadline);
    }
    let workers = workers.min(4).min(rows);
    let mut scores = Vec::new();
    scores.try_reserve_exact(count)?;
    scores.resize(count, BlockScore::default());
    let rows_per_worker = rows.div_ceil(workers);
    let reference_raw = reference.image.as_raw();
    let actual_raw = actual.as_raw();
    std::thread::scope(|scope| -> Result<()> {
        let mut handles = Vec::new();
        let mut spawn_error = None;
        for (chunk_index, chunk) in scores.chunks_mut(rows_per_worker * cols).enumerate() {
            let start_row = chunk_index * rows_per_worker;
            match std::thread::Builder::new().spawn_scoped(scope, move || -> Result<()> {
                for (row_offset, block_row) in chunk.chunks_mut(cols).enumerate() {
                    if let Some(deadline) = deadline {
                        super::budget::remaining(deadline, "full pixel scoring")?;
                    }
                    let block_row_index = start_row + row_offset;
                    let top = (block_row_index * 8) as u32;
                    let bottom = (top + 8).min(height);
                    for (col, output) in block_row.iter_mut().enumerate() {
                        let left = (col * 8) as u32;
                        let right = (left + 8).min(width);
                        let n = f64::from((right - left) * (bottom - top));
                        let moments = reference.blocks[block_row_index * cols + col];
                        let mut sy = [0u32; 3];
                        let mut yy = [0u32; 3];
                        let mut xy = [0u32; 3];
                        let mut alpha_exact = true;
                        for y in top..bottom {
                            let start = ((y as usize * width as usize) + left as usize) * 4;
                            let end = start + (right - left) as usize * 4;
                            for (a, b) in reference_raw[start..end]
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .zip(actual_raw[start..end].as_chunks::<4>().0)
                            {
                                alpha_exact &= a[3] == b[3];
                                for c in 0..3 {
                                    let av = if a[3] == 0 { 0 } else { u32::from(a[c]) };
                                    let bv = if b[3] == 0 { 0 } else { u32::from(b[c]) };
                                    sy[c] += bv;
                                    yy[c] += bv * bv;
                                    xy[c] += av * bv;
                                }
                            }
                        }
                        let mut block = 0.0;
                        let mut squared_error = 0u64;
                        for c in 0..3 {
                            squared_error += u64::from(moments.squares[c]) + u64::from(yy[c])
                                - 2 * u64::from(xy[c]);
                            let mx = f64::from(moments.sum[c]) / n;
                            let my = f64::from(sy[c]) / n;
                            let vx = (f64::from(moments.squares[c]) / n - mx * mx).max(0.0);
                            let vy = (f64::from(yy[c]) / n - my * my).max(0.0);
                            let cov = f64::from(xy[c]) / n - mx * my;
                            block += ((2.0 * mx * my + 6.5025) * (2.0 * cov + 58.5225))
                                / ((mx * mx + my * my + 6.5025) * (vx + vy + 58.5225));
                        }
                        *output = BlockScore {
                            ssim_weighted: block / 3.0 * n,
                            squared_error,
                            alpha_exact,
                        };
                    }
                }
                Ok(())
            }) {
                Ok(handle) => handles.push(handle),
                Err(error) => {
                    spawn_error = Some(error);
                    break;
                }
            }
        }
        let mut failure = spawn_error.map(anyhow::Error::from);
        for handle in handles {
            let result = handle
                .join()
                .map_err(|_| anyhow::anyhow!("Pixel scoring worker panicked"))
                .and_then(|result| result);
            if let Err(error) = result
                && failure.is_none()
            {
                failure = Some(error);
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(())
    })?;
    let mut ssim_sum = 0.0;
    let mut mse_sum = 0u64;
    let mut alpha_exact = true;
    for block in scores {
        ssim_sum += block.ssim_weighted;
        mse_sum += block.squared_error;
        alpha_exact &= block.alpha_exact;
    }
    let pixels = f64::from(width) * f64::from(height);
    Ok((
        (ssim_sum / pixels).clamp(-1.0, 1.0),
        mse_sum as f64 / (pixels * 3.0),
        alpha_exact,
    ))
}

type FrameContentKey = (blake3::Hash, blake3::Hash, [u32; 2]);
type FrameScore = (f64, f64, bool);
type ReferenceKey = (blake3::Hash, [u32; 2]);

// Hash the bytes actually read, rather than trusting paths, timestamps, or sizes.
fn candidate_input_key(
    references: &[PathBuf],
    candidate: &Path,
    delays: &[u64],
    dimensions: [u32; 2],
    deadline: Option<Instant>,
) -> Result<blake3::Hash> {
    fn hash_file(path: &Path, reference: bool, deadline: Option<Instant>) -> Result<blake3::Hash> {
        let limit = if reference {
            super::MAX_ENTRY
        } else {
            super::MAX_GIF_BYTES
        };
        ensure!(
            super::identity(path)?.length <= limit,
            "Scoring input exceeds byte limit"
        );
        let mut file = crate::platform::open_read_nofollow(path)?;
        let mut hasher = blake3::Hasher::new();
        let mut buffer = [0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            super::budget::remaining(deadline, "full-frame fidelity scoring")?;
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            total = total
                .checked_add(count as u64)
                .ok_or_else(|| anyhow::anyhow!("Input size overflow"))?;
            ensure!(total <= limit, "Scoring input grew beyond byte limit");
            hasher.update(&buffer[..count]);
        }
        Ok(hasher.finalize())
    }
    let mut key = blake3::Hasher::new();
    key.update(b"full-candidate-score-v1");
    key.update(hash_file(candidate, false, deadline)?.as_bytes());
    key.update(&(references.len() as u64).to_le_bytes());
    for (path, delay) in references.iter().zip(delays) {
        key.update(hash_file(path, true, deadline)?.as_bytes());
        key.update(&delay.to_le_bytes());
    }
    for dimension in dimensions {
        key.update(&dimension.to_le_bytes());
    }
    Ok(key.finalize())
}

/// Results are reusable only when both the encoded reference and the entire
/// decoded candidate frame have the same content. The bound limits memory, not
/// the amount of search work; eviction merely causes recomputation.
#[derive(Default)]
pub(crate) struct MetricContext {
    frames: HashMap<FrameContentKey, FrameScore>,
    references: HashMap<ReferenceKey, PreparedReference>,
    moments: HashMap<ReferenceKey, Arc<Vec<Moments>>>,
    reference_bytes: usize,
    moment_bytes: usize,
    hits: u64,
    misses: u64,
    candidates: HashMap<blake3::Hash, Score>,
    candidate_hits: u64,
    candidate_misses: u64,
    candidate_frames_reused: u64,
}

impl MetricContext {
    fn retain_reference(&mut self, key: ReferenceKey, reference: PreparedReference, limit: usize) {
        if !self.moments.contains_key(&key) {
            let bytes = reference
                .blocks
                .capacity()
                .saturating_mul(std::mem::size_of::<Moments>());
            if bytes > limit {
                return;
            }
            if self
                .reference_bytes
                .saturating_add(self.moment_bytes)
                .saturating_add(bytes)
                > limit
            {
                self.references.clear();
                self.reference_bytes = 0;
            }
            if self.moment_bytes.saturating_add(bytes) > limit {
                self.moments.clear();
                self.moment_bytes = 0;
            }
            self.moment_bytes += bytes;
            self.moments.insert(key, Arc::clone(&reference.blocks));
        }
        let bytes = reference.bytes();
        if bytes <= limit.saturating_sub(self.moment_bytes) {
            if self
                .reference_bytes
                .saturating_add(self.moment_bytes)
                .saturating_add(bytes)
                > limit
            {
                self.references.clear();
                self.reference_bytes = 0;
            }
            self.reference_bytes += bytes;
            self.references.insert(key, reference);
        }
    }

    pub(crate) fn stats(&self) -> (u64, u64) {
        (self.hits, self.misses)
    }

    pub(crate) fn candidate_cache_stats(&self) -> (u64, u64) {
        (self.candidate_hits, self.candidate_misses)
    }

    pub(crate) fn candidate_frames_reused(&self) -> u64 {
        self.candidate_frames_reused
    }

    pub(crate) fn score_candidate(
        &mut self,
        references: &[PathBuf],
        candidate: &Path,
        delays: &[u64],
        dimensions: [u32; 2],
        deadline: impl Into<Option<Instant>>,
    ) -> Result<Score> {
        let deadline = deadline.into();
        ensure!(
            !references.is_empty() && references.len() == delays.len(),
            "Incomplete metric references"
        );
        let key = candidate_input_key(references, candidate, delays, dimensions, deadline)?;
        if let Some(score) = self.candidates.get(&key).cloned() {
            ensure!(
                candidate_input_key(references, candidate, delays, dimensions, deadline)? == key,
                "Scoring inputs changed during cache validation"
            );
            super::budget::remaining(deadline, "full-frame fidelity scoring")?;
            self.candidate_hits = self.candidate_hits.saturating_add(1);
            self.candidate_frames_reused = self
                .candidate_frames_reused
                .saturating_add(score.frames_scored as u64);
            return Ok(score);
        }
        self.candidate_misses = self.candidate_misses.saturating_add(1);
        let mut decoder = GifDecoder::new(BufReader::new(File::open(candidate)?))?;
        let limits = super::image_limits()?;
        let scoring_workers = crate::util::codec_threads();
        let reference_limit = crate::FRAME_CACHE_BUDGET as usize;
        if self.reference_bytes.saturating_add(self.moment_bytes) > reference_limit {
            self.references.clear();
            self.reference_bytes = 0;
            self.moments.clear();
            self.moment_bytes = 0;
        }
        image::ImageDecoder::set_limits(&mut decoder, limits)?;
        let mut decoded = decoder.into_frames();
        let mut mean = 0.0;
        let mut worst: f64 = 1.0;
        let mut mse = 0.0;
        let mut alpha_exact = true;
        let duration: u64 = delays.iter().sum();
        for (path, delay) in references.iter().zip(delays) {
            super::budget::remaining(deadline, "full-frame fidelity scoring")?;
            let actual = decoded
                .next()
                .ok_or_else(|| anyhow::anyhow!("Missing decoded GIF frame"))??;
            ensure!(
                super::identity(path)?.length <= super::MAX_ENTRY,
                "Prepared frame exceeds byte limit"
            );
            let mut data = Vec::new();
            crate::platform::open_read_nofollow(path)?
                .take(super::MAX_ENTRY + 1)
                .read_to_end(&mut data)?;
            ensure!(
                data.len() as u64 <= super::MAX_ENTRY,
                "Prepared frame grew beyond byte limit"
            );
            ensure!(
                [actual.buffer().width(), actual.buffer().height()] == dimensions,
                "Scoring dimensions differ"
            );
            let key = (
                blake3::hash(&data),
                blake3::hash(actual.buffer().as_raw()),
                dimensions,
            );
            super::budget::remaining(deadline, "full-frame fidelity scoring")?;
            let (ssim, error, alpha) = if let Some(result) = self.frames.get(&key) {
                self.hits = self.hits.saturating_add(1);
                *result
            } else {
                self.misses = self.misses.saturating_add(1);
                let reference_key = (key.0, dimensions);
                let result = if let Some(reference) = self.references.get(&reference_key) {
                    frame_score_workers(reference, actual.buffer(), deadline, scoring_workers)?
                } else {
                    let reference = super::decode_frame(&data)?;
                    ensure!(
                        [reference.width(), reference.height()] == dimensions,
                        "Reference dimensions changed"
                    );
                    let reference = if let Some(blocks) = self.moments.get(&reference_key) {
                        PreparedReference {
                            image: reference,
                            blocks: Arc::clone(blocks),
                        }
                    } else {
                        PreparedReference::new(reference, deadline)?
                    };
                    let result = frame_score_workers(
                        &reference,
                        actual.buffer(),
                        deadline,
                        scoring_workers,
                    )?;
                    self.retain_reference(reference_key, reference, reference_limit);
                    result
                };
                if self.frames.len() >= 16_384 {
                    self.frames.clear();
                }
                self.frames.insert(key, result);
                result
            };
            ensure!(
                ssim.is_finite() && error.is_finite(),
                "Non-finite fidelity metric"
            );
            let weight = *delay as f64 / duration as f64;
            mean += ssim * weight;
            mse += error * weight;
            worst = worst.min(ssim);
            alpha_exact &= alpha;
        }
        ensure!(
            decoded.next().is_none(),
            "Unexpected extra decoded GIF frame"
        );
        super::budget::remaining(deadline, "full-frame fidelity scoring")?;
        let score = Score {
            // Each frame score is bounded; weighted summation can exceed the
            // mathematical range by a rounding ulp (for example, 20 × 0.05).
            mean_ssim: mean.clamp(-1.0, 1.0),
            worst_ssim: worst,
            mean_mse: mse,
            frames_scored: references.len(),
            total_frames: references.len(),
            metric_scope: "all_frames",
            metric_kind: "pixel_fidelity_proxy",
            method: "native_rgb_8x8_population_ssim_full_pixel_mse_v1",
            reference: "decoded_source",
            sampled: false,
            no_resize: true,
            dimensions,
            scored_duration_ms: duration,
            total_duration_ms: duration,
            coverage_fraction: 1.0,
            alpha_exact,
        };
        ensure!(
            candidate_input_key(references, candidate, delays, dimensions, deadline)? == key,
            "Scoring inputs changed during fidelity scoring"
        );
        super::budget::remaining(deadline, "full-frame fidelity scoring")?;
        if self.candidates.len() >= 128 {
            self.candidates.clear();
        }
        self.candidates.insert(key, score.clone());
        Ok(score)
    }
}
