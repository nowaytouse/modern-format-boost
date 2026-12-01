use crate::Error;

const MAX_HEADER: usize = 16 * 1024 * 1024;
const MAX_PIXELS: u64 = 100_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Header {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) orientation: u8,
}

pub(crate) fn check_dimensions(width: u32, height: u32) -> Result<(), Error> {
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(Error::GeometryLimit);
    }
    Ok(())
}

pub(crate) fn inspect(bytes: &[u8]) -> Result<Header, Error> {
    let capped_header = &bytes[..bytes.len().min(MAX_HEADER)];
    let mut rest = capped_header
        .strip_prefix(&[0xff, 0xd8])
        .ok_or(Error::InvalidJpeg)?;
    let mut orientation = None;
    let mut dimensions = None;
    let mut gain_map = false;
    let mut multipicture = false;
    for _ in 0..65_536 {
        rest = rest.strip_prefix(&[0xff]).ok_or(Error::InvalidJpeg)?;
        let marker_index = rest
            .iter()
            .position(|&byte| byte != 0xff)
            .ok_or(Error::InvalidJpeg)?;
        let (&marker, after_marker) = rest[marker_index..]
            .split_first()
            .ok_or(Error::InvalidJpeg)?;
        rest = after_marker;
        match marker {
            0xda => {
                if gain_map && multipicture {
                    return Err(Error::GainMap);
                }
                let (width, height) = dimensions.ok_or(Error::InvalidJpeg)?;
                return Ok(Header {
                    width,
                    height,
                    orientation: orientation.unwrap_or(1),
                });
            }
            0x00 | 0xd8 | 0xd9 => return Err(Error::InvalidJpeg),
            0x01 | 0xd0..=0xd7 => continue,
            _ => {}
        }
        let length = usize::from(be_u16(rest, 0)?);
        if length < 2 || length > rest.len() {
            return Err(Error::InvalidJpeg);
        }
        let (segment, after_segment) = rest.split_at(length);
        rest = after_segment;
        let payload = &segment[2..];
        match marker {
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                if dimensions.is_some() {
                    return Err(Error::InvalidJpeg);
                }
                let width = u32::from(be_u16(payload, 3)?);
                let height = u32::from(be_u16(payload, 1)?);
                check_dimensions(width, height)?;
                dimensions = Some((width, height));
            }
            0xe1 | 0xe2 => {
                if marker == 0xe1
                    && let Some(exif) = payload.strip_prefix(b"Exif\0\0")
                    && let Some(value) = exif_orientation(exif)?
                {
                    if orientation.is_some_and(|previous| previous != value) {
                        return Err(Error::InvalidJpeg);
                    }
                    orientation = Some(value);
                }
                if marker == 0xe2 {
                    multipicture |= payload.starts_with(b"MPF\0") || payload.starts_with(b"XMPF");
                    gain_map |= payload.starts_with(b"urn:iso:std:iso:ts:21496:-1\0");
                }
                if let Some(xmp) = payload.strip_prefix(b"http://ns.adobe.com/xap/1.0/\0") {
                    let xmp = String::from_utf8_lossy(xmp);
                    gain_map |= xmp.contains("hdrgm:")
                        || xmp.contains("GainMap")
                        || xmp.contains("gainmap");
                }
            }
            _ => {}
        }
    }
    Err(Error::InvalidJpeg)
}

fn be_u16(bytes: &[u8], offset: usize) -> Result<u16, Error> {
    Ok(u16::from_be_bytes(read_array(bytes, offset)?))
}

fn read_array<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N], Error> {
    bytes
        .get(offset..offset.saturating_add(N))
        .and_then(|slice| slice.try_into().ok())
        .ok_or(Error::InvalidJpeg)
}

fn exif_orientation(tiff: &[u8]) -> Result<Option<u8>, Error> {
    let is_little_endian = match read_array(tiff, 0)? {
        [b'I', b'I'] => true,
        [b'M', b'M'] => false,
        _ => return Err(Error::InvalidJpeg),
    };
    let get_u16 = |offset| -> Result<u16, Error> {
        let bytes = read_array(tiff, offset)?;
        Ok(if is_little_endian {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        })
    };
    let get_u32 = |offset| -> Result<u32, Error> {
        let bytes = read_array(tiff, offset)?;
        Ok(if is_little_endian {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        })
    };
    if get_u16(2)? != 42 {
        return Err(Error::InvalidJpeg);
    }
    let offset = usize::try_from(get_u32(4)?).map_err(|_| Error::InvalidJpeg)?;
    let entries = usize::from(get_u16(offset)?);
    let offset = offset.checked_add(2).ok_or(Error::InvalidJpeg)?;
    let directory = tiff
        .get(offset..offset.saturating_add(entries * 12))
        .ok_or(Error::InvalidJpeg)?;
    let mut orientation = None;
    for (index, _) in directory.as_chunks::<12>().0.iter().enumerate() {
        let entry = offset + index * 12;
        if get_u16(entry)? != 0x0112 {
            continue;
        }
        if orientation.is_some() || get_u16(entry + 2)? != 3 || get_u32(entry + 4)? != 1 {
            return Err(Error::InvalidJpeg);
        }
        orientation = match get_u16(entry + 8)? {
            value @ 1..=8 => Some(value as u8),
            _ => return Err(Error::InvalidJpeg),
        };
    }
    Ok(orientation)
}
