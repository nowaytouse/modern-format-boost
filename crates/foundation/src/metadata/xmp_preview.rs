use quick_xml::XmlVersion;
use quick_xml::encoding::{DetectedEncoding, detect_encoding};
use quick_xml::events::Event;
use std::io::{self, BufRead};
use std::path::Path;

/// Compare the current document ID tag text in a candidate sidecar and media
/// file. Agreement is descriptive and cannot authorize a merge or cleanup.
#[must_use]
pub fn compare_xmp_document_ids(
    sidecar: &Path,
    media: &Path,
    deadline: std::time::Instant,
) -> Option<bool> {
    let sidecar = std::path::absolute(sidecar).ok()?;
    let media = std::path::absolute(media).ok()?;
    let paths = [sidecar.as_path(), media.as_path()];
    if !paths
        .iter()
        .all(|path| std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()))
    {
        return None;
    }
    // Group 4 preserves duplicate properties in JSON. rdf:about identifies
    // explicit subjects; a tag describing another resource cannot bind this pair.
    let output = super::preflight_metadata_output(
        &[
            "-q",
            "-j",
            "-G1:4",
            "-a",
            "-XMP-xmpMM:DocumentID",
            "-XMP-rdf:About",
            "-Warning",
            "-Error",
        ],
        &paths,
        deadline,
    )?;
    if !output.status.success() || !output.stderr.is_empty() {
        return None;
    }
    document_ids_agree(&output.stdout, paths)
}

fn document_ids_agree(stdout: &[u8], paths: [&Path; 2]) -> Option<bool> {
    let records: [serde_json::Map<String, serde_json::Value>; 2] =
        serde_json::from_slice(stdout).ok()?;
    let id = |index: usize| {
        let record = &records[index];
        // Refuse duplicate values, diagnostics and tagged RDF subjects.
        if record.len() != 2 || record.get("SourceFile")?.as_str()? != paths[index].to_str()? {
            return None;
        }
        let value = record.get("XMP-xmpMM:DocumentID")?.as_str()?;
        (!value.is_empty() && value == value.trim()).then_some(value)
    };
    Some(id(0)? == id(1)?)
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "unsupported XML preview encoding",
    )
}

#[derive(Clone, Copy)]
pub(super) struct Encoding {
    name: &'static str,
    bom: bool,
}

impl Encoding {
    fn check_declaration(self, declared: Option<&str>) -> io::Result<()> {
        let utf16 = self.name.starts_with("UTF-16");
        let Some(name) = declared else {
            return if utf16 && !self.bom {
                Err(unsupported())
            } else {
                Ok(())
            };
        };
        if name.eq_ignore_ascii_case(self.name)
            || (utf16 && self.bom && name.eq_ignore_ascii_case("UTF-16"))
        {
            return Ok(());
        }
        if self.bom
            || utf16
            || [
                "UTF-16", "UTF-16LE", "UTF-16BE", "UTF-32", "UTF-32LE", "UTF-32BE",
            ]
            .iter()
            .any(|label| name.eq_ignore_ascii_case(label))
        {
            return Err(invalid(
                "XML encoding declaration contradicts the observed bytes",
            ));
        }
        Err(unsupported())
    }
}

pub(super) fn validate(reader: &mut impl BufRead, path: &Path) -> io::Result<()> {
    let prefix = reader.fill_buf()?;
    if matches!(
        prefix,
        [0, 0, 0xfe, 0xff, ..] | [0xff, 0xfe, 0, 0, ..] | [0, 0, 0, b'<', ..] | [b'<', 0, 0, 0, ..]
    ) {
        return Err(unsupported());
    }
    let detected = detect_encoding(prefix);
    let bom_len = detected.as_ref().map_or(0, DetectedEncoding::bom_len);
    let little_endian = match detected {
        Some(DetectedEncoding::Utf16LeBom | DetectedEncoding::Utf16LeLike) => true,
        Some(DetectedEncoding::Utf16BeBom | DetectedEncoding::Utf16BeLike) => false,
        _ => {
            return super::validate_xmp_events(
                reader,
                path,
                Some(Encoding {
                    name: "UTF-8",
                    bom: bom_len > 0,
                }),
            );
        }
    };
    reader.consume(bom_len);
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes)?;
    let (words, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(invalid("truncated UTF-16 XML code unit"));
    }
    let units = words.iter().copied().map(|bytes| {
        if little_endian {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        }
    });
    let xml = char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .map_err(|_| invalid("invalid UTF-16 XML surrogate pair"))?;
    let encoding = Encoding {
        name: if little_endian {
            "UTF-16LE"
        } else {
            "UTF-16BE"
        },
        bom: bom_len > 0,
    };
    super::validate_xmp_events(xml.as_bytes(), path, Some(encoding))
}

fn valid_character(c: char, version: XmlVersion, reference: bool) -> bool {
    if matches!(c, '\0' | '\u{fffe}' | '\u{ffff}') {
        return false;
    }
    if version == XmlVersion::Explicit1_1 {
        return reference
            || !matches!(c, '\x01'..='\x08' | '\x0b' | '\x0c'
            | '\x0e'..='\x1f' | '\x7f'..='\u{84}' | '\u{86}'..='\u{9f}');
    }
    matches!(c, '\t' | '\n' | '\r' | ' '..)
}

pub(super) fn validate_event(
    event: &Event<'_>,
    depth: usize,
    event_index: usize,
    encoding: Encoding,
    version: &mut XmlVersion,
) -> io::Result<()> {
    if let Event::Decl(decl) = event {
        if event_index != 0 {
            return Err(invalid("misplaced XML declaration"));
        }
        *version = decl
            .xml_version()
            .map_err(|_| invalid("invalid XML version"))?;
        // BytesDecl::encoding() returns only the first encoding even if it is repeated.
        let header = quick_xml::events::BytesStart::from_content(decl.as_ref(), 3);
        let mut declared = None;
        let mut standalone = false;
        for attr in header.attributes().skip(1) {
            let attr = attr.map_err(|_| invalid("invalid XML declaration attribute"))?;
            match attr.key.as_ref() {
                "encoding" if !standalone => declared = Some(attr.value),
                "standalone" if matches!(attr.value.as_ref(), "yes" | "no") => standalone = true,
                _ => return Err(invalid("invalid XML declaration attribute")),
            }
        }
        encoding.check_declaration(declared.as_deref())?;
    } else if event_index == 0 {
        encoding.check_declaration(None)?;
    }
    if !event.chars().all(|c| valid_character(c, *version, false)) {
        return Err(invalid("invalid literal XML character"));
    }
    match event {
        Event::Start(element) | Event::Empty(element) => {
            for attribute in element.attributes() {
                let attribute =
                    attribute.map_err(|_| invalid("invalid or duplicate XML attribute"))?;
                if attribute.value.contains('<')
                    || !quick_xml::escape::unescape(&attribute.value).is_ok_and(|value| {
                        value.chars().all(|c| valid_character(c, *version, true))
                    })
                {
                    return Err(invalid("invalid XML attribute value"));
                }
            }
        }
        Event::Text(text) => {
            if (depth == 0
                && !text
                    .bytes()
                    .all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n')))
                || text.contains("]]>")
            {
                return Err(invalid("invalid XML character data"));
            }
        }
        Event::CData(_) if depth == 0 => return Err(invalid("CDATA outside the XML root")),
        Event::GeneralRef(reference)
            if depth == 0
                || !(matches!(reference.resolve_char_ref(), Ok(Some(c)) if valid_character(c, *version, true))
                    || quick_xml::escape::resolve_xml_entity(reference.as_ref()).is_some()) =>
        {
            return Err(invalid("invalid or undefined XML entity reference"));
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod document_id_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_one_current_document_id_from_each_requested_file_is_comparable() {
        let paths = [
            Path::new("/synthetic/clip.xmp"),
            Path::new("/synthetic/clip.jpg"),
        ];
        let sidecar = json!({"SourceFile": paths[0], "XMP-xmpMM:DocumentID": "id-a"});
        let media = json!({"SourceFile": paths[1], "XMP-xmpMM:DocumentID": "id-a"});
        let compare = |candidate| {
            document_ids_agree(
                &serde_json::to_vec(&[candidate, media.clone()]).unwrap(),
                paths,
            )
        };
        assert_eq!(compare(sidecar.clone()), Some(true));
        let mut different = sidecar.clone();
        different["XMP-xmpMM:DocumentID"] = json!("id-b");
        assert_eq!(compare(different), Some(false));
        for tag in [
            "XMP-xmpMM:Copy1:DocumentID",
            "XMP-rdf:About",
            "ExifTool:Warning",
        ] {
            let mut ambiguous = sidecar.clone();
            ambiguous[tag] = json!("other");
            assert_eq!(compare(ambiguous), None);
        }
        for incomplete in [
            json!({"SourceFile": paths[0]}),
            json!({"SourceFile": paths[0], "XMP-xmpMM:OriginalDocumentID": "id-a"}),
            json!({"SourceFile": paths[1], "XMP-xmpMM:DocumentID": "id-a"}),
            json!({"SourceFile": paths[0], "XMP-xmpMM:DocumentID": ""}),
        ] {
            assert_eq!(compare(incomplete), None);
        }
    }
}
