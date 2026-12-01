//! Reversible JPEG XL transcoding and reconstruction.

mod jpeg_header;

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;

use jpegxl_rs::decode::{Event, Events, PixelFormat};
use jpegxl_rs::encode::EncoderSpeed;
use jpegxl_rs::{decoder_builder, encoder_builder};
use thiserror::Error;

use crate::jpeg_header::{Header, inspect};

const MAX_BYTES: usize = 512 * 1024 * 1024;
const DEFAULT_EFFORT: u8 = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Optimized,
    NotSmaller,
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("could not {operation}: {source}")]
    Io {
        operation: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("JPEG or JPEG XL file is empty or exceeds the processing size limit")]
    SizeLimit,
    #[error("input must be a regular media file")]
    NotRegular,
    #[error("invalid or unsupported JPEG header")]
    InvalidJpeg,
    #[error("JPEG or JPEG XL dimensions exceed the processing limit")]
    GeometryLimit,
    #[error("JPEG contains an HDR gain map that cannot be safely transcoded")]
    GainMap,
    #[error("JPEG effort must be between 1 and 10")]
    InvalidEffort,
    #[error("JPEG XL encoding failed: {0}")]
    Encode(#[from] jpegxl_rs::EncodeError),
    #[error("JPEG XL decoding failed: {0}")]
    Decode(#[from] jpegxl_rs::DecodeError),
    #[error("JPEG XL contains no complete JPEG reconstruction")]
    NoReconstruction,
    #[error("the reconstructed JPEG differs from the original bytes")]
    ReconstructionMismatch,
    #[error("JPEG XL dimensions or orientation differ from the source JPEG")]
    GeometryMismatch,
    #[error("JPEG XL does not contain a supported preview image")]
    UnsupportedPreview,
    #[error("source file changed during processing")]
    SourceChanged,
}

/// Recompress a JPEG and publish a separate, byte-exactly reversible JPEG XL
/// only when it is smaller. A preexisting output is never replaced.
pub fn optimize(input: &Path, output: &Path) -> Result<Outcome, Error> {
    optimize_with_effort(input, output, DEFAULT_EFFORT)
}

pub fn optimize_with_effort(input: &Path, output: &Path, effort: u8) -> Result<Outcome, Error> {
    let original = read_media(input)?;
    let encoded = transcode_jpeg(&original, effort)?;
    if encoded.len() >= original.len() {
        return Ok(Outcome::NotSmaller);
    }
    verify_input(input, &original)?;
    write_new(output, &encoded)?;
    Ok(Outcome::Optimized)
}

/// Publish a byte-exactly reversible JPEG XL when the caller has selected JPEG XL
/// as its output format. A preexisting output is never replaced.
pub fn convert(input: &Path, output: &Path) -> Result<(), Error> {
    let original = read_media(input)?;
    let encoded = transcode_jpeg(&original, DEFAULT_EFFORT)?;
    verify_input(input, &original)?;
    write_new(output, &encoded)
}

/// Verify a staged JPEG XL against its original JPEG before resuming publication.
pub fn verify_conversion(input: &Path, output: &Path) -> Result<(), Error> {
    let original = read_media(input)?;
    let encoded = read_media(output)?;
    let (reconstructed, header) = decode_jpeg(&encoded, Some(original.len()))?;
    if reconstructed != original {
        return Err(Error::ReconstructionMismatch);
    }
    if header != inspect(&original)? {
        return Err(Error::GeometryMismatch);
    }
    verify_input(input, &original)
}

/// Decode a static 8-bit JPEG XL within the caller's pixel budget. Preview
/// mode does not subscribe to reconstruction or metadata-box buffers.
pub fn preview_rgba(bytes: &[u8], max_pixels: u64) -> Result<(u32, u32, Vec<u8>), Error> {
    check_size(bytes.len())?;
    let mut decoder = decoder_builder().build()?;
    let mut session = decoder.session(Events::FULL_IMAGE)?;
    let mut input = bytes;
    let mut geometry = None;
    loop {
        match session.process(&mut input)? {
            Event::BasicInfo(info) => {
                jpeg_header::check_dimensions(info.xsize, info.ysize)?;
                if u64::from(info.xsize) * u64::from(info.ysize) > max_pixels {
                    return Err(Error::GeometryLimit);
                }
                if info.have_animation == true.into() || info.bits_per_sample > 8 {
                    return Err(Error::UnsupportedPreview);
                }
                geometry = Some((info.xsize, info.ysize));
            }
            Event::NeedImageOutBuffer if geometry.is_some() => {
                session.alloc_image_buffer(
                    PixelFormat {
                        num_channels: 4,
                        ..Default::default()
                    },
                    None,
                )?;
            }
            Event::FullImage(Some(image)) => {
                let (width, height) = geometry.ok_or(Error::UnsupportedPreview)?;
                return Ok((width, height, image.data));
            }
            Event::NeedMoreInput | Event::NeedImageOutBuffer | Event::Success => {
                return Err(Error::UnsupportedPreview);
            }
            _ => {}
        }
    }
}

/// Restore the stored JPEG bytes to a separate, previously absent file.
pub fn restore(input: &Path, output: &Path) -> Result<(), Error> {
    let encoded = read_media(input)?;
    let reconstructed = decode_jpeg(&encoded, None)?.0;
    verify_input(input, &encoded)?;
    write_new(output, &reconstructed)
}

/// Encode a frame with reconstruction metadata and verify original JPEG bytes,
/// dimensions and display orientation before returning it to the caller.
pub fn transcode_jpeg(bytes: &[u8], effort: u8) -> Result<Vec<u8>, Error> {
    check_size(bytes.len())?;
    let source = inspect(bytes)?;
    let speed = match effort {
        1 => EncoderSpeed::Lightning,
        2 => EncoderSpeed::Thunder,
        3 => EncoderSpeed::Falcon,
        4 => EncoderSpeed::Cheetah,
        5 => EncoderSpeed::Hare,
        6 => EncoderSpeed::Wombat,
        7 => EncoderSpeed::Squirrel,
        8 => EncoderSpeed::Kitten,
        9 => EncoderSpeed::Tortoise,
        10 => EncoderSpeed::Glacier,
        _ => return Err(Error::InvalidEffort),
    };
    let mut encoder = encoder_builder()
        .speed(speed)
        .use_container(true)
        .uses_original_profile(true)
        .build()?;
    let candidate = encoder.encode_jpeg(bytes)?;
    let (reconstructed, output) = decode_jpeg(&candidate, Some(bytes.len()))?;
    if reconstructed != bytes {
        return Err(Error::ReconstructionMismatch);
    }
    if output != source {
        return Err(Error::GeometryMismatch);
    }
    Ok(candidate)
}

/// Read an actual JPEG reconstruction from the container. The expected length
/// comes from the archive manifest and must match the resulting bytes.
pub fn reconstruct_jpeg(bytes: &[u8], expected_len: usize) -> Result<Vec<u8>, Error> {
    decode_jpeg(bytes, Some(expected_len)).map(|(bytes, _)| bytes)
}

fn decode_jpeg(bytes: &[u8], expected_len: Option<usize>) -> Result<(Vec<u8>, Header), Error> {
    check_size(bytes.len())?;
    if let Some(length) = expected_len {
        check_size(length)?;
    }
    let initial_buffer = expected_len.unwrap_or(512 * 1024).min(4 * 1024 * 1024);
    let mut decoder = decoder_builder()
        .skip_reorientation(true)
        .init_jpeg_buffer(initial_buffer)
        .build()?;
    let mut session = decoder.session(Events::JPEG_RECONSTRUCTION | Events::FULL_IMAGE)?;
    let mut input = bytes;
    let mut geometry = None;
    let mut reconstructed = None;
    loop {
        match session.process(&mut input)? {
            Event::BasicInfo(info) => {
                jpeg_header::check_dimensions(info.xsize, info.ysize)?;
                if info.have_animation == true.into() || info.alpha_bits != 0 {
                    return Err(Error::NoReconstruction);
                }
                geometry = Some(Header {
                    width: info.xsize,
                    height: info.ysize,
                    orientation: info.orientation as u8,
                });
            }
            Event::Jpeg(jpeg) if reconstructed.is_none() => {
                check_size(jpeg.len())?;
                if expected_len.is_some_and(|length| length != jpeg.len()) {
                    return Err(Error::ReconstructionMismatch);
                }
                reconstructed = Some(jpeg);
            }
            Event::Success => {
                return reconstructed.zip(geometry).ok_or(Error::NoReconstruction);
            }
            Event::Jpeg(_) | Event::NeedImageOutBuffer | Event::NeedMoreInput => {
                return Err(Error::NoReconstruction);
            }
            _ => {}
        }
    }
}

fn check_size(length: usize) -> Result<(), Error> {
    if (1..=MAX_BYTES).contains(&length) {
        Ok(())
    } else {
        Err(Error::SizeLimit)
    }
}

fn io_error(operation: &'static str, source: io::Error) -> Error {
    Error::Io { operation, source }
}

fn open_media(path: &Path) -> Result<File, Error> {
    let metadata = fs::symlink_metadata(path).map_err(|error| io_error("inspect input", error))?;
    if !metadata.is_file() {
        return Err(Error::NotRegular);
    }
    let file = File::open(path).map_err(|error| io_error("open input", error))?;
    let opened = file
        .metadata()
        .map_err(|error| io_error("inspect opened input", error))?;
    if !opened.is_file() {
        return Err(Error::NotRegular);
    }
    check_size(usize::try_from(opened.len()).map_err(|_| Error::SizeLimit)?)?;
    Ok(file)
}

fn read_media(path: &Path) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    open_media(path)?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| io_error("read input", error))?;
    check_size(bytes.len())?;
    Ok(bytes)
}

fn verify_input(path: &Path, original: &[u8]) -> Result<(), Error> {
    let mut file = open_media(path)?;
    let mut buffer = [0; 16 * 1024];
    for chunk in original.chunks(buffer.len()) {
        let actual = &mut buffer[..chunk.len()];
        file.read_exact(actual)
            .map_err(|error| io_error("verify input", error))?;
        if actual != chunk {
            return Err(Error::SourceChanged);
        }
    }
    if file
        .read(&mut buffer[..1])
        .map_err(|error| io_error("verify input length", error))?
        != 0
    {
        return Err(Error::SourceChanged);
    }
    Ok(())
}

fn write_new(output: &Path, bytes: &[u8]) -> Result<(), Error> {
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut staged =
        tempfile::NamedTempFile::new_in(parent).map_err(|error| io_error("stage output", error))?;
    staged
        .write_all(bytes)
        .map_err(|error| io_error("write staged output", error))?;
    staged
        .as_file()
        .sync_all()
        .map_err(|error| io_error("synchronize staged output", error))?;
    staged.persist_noclobber(output).map_err(|error| {
        io_error(
            "publish output without replacing existing file",
            error.error,
        )
    })?;
    Ok(())
}
