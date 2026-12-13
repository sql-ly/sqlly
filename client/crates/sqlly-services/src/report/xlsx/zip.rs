//! Minimal ZIP writer supporting STORE (0) and raw DEFLATE (8) compression,
//! hardware-accelerated CRC32 (`crc32fast`), a fixed timestamp so archives are
//! byte-for-byte reproducible, and a streaming [`ZipWriter`].

use std::borrow::Cow;
use std::io::{self, Write};

use flate2::Compression;
use flate2::write::DeflateEncoder;

const METHOD_STORE: u16 = 0;
const METHOD_DEFLATE: u16 = 8;

/// Entries smaller than this stay STORE (method 0): DEFLATE saves almost
/// nothing on tiny XML metadata parts (`_rels/.rels`, `workbook.xml`, etc.)
/// while adding compression overhead.
const DEFLATE_MIN_BYTES: usize = 1024;

/// DOS date 1980-01-01, time 00:00:00 — a fixed, valid timestamp.
const DOS_DATE: u16 = 0x0021;
const DOS_TIME: u16 = 0x0000;

pub fn crc32(data: &[u8]) -> u32 {
    crc32fast::hash(data)
}

fn should_deflate(name: &str, data: &[u8]) -> bool {
    if data.len() < DEFLATE_MIN_BYTES {
        return false;
    }
    // PNGs are already DEFLATE-compressed; re-compressing wastes CPU.
    let lower_ext = name.rsplit('.').next().unwrap_or("");
    !lower_ext.eq_ignore_ascii_case("png")
}

fn encode_payload<'a>(name: &str, data: &'a [u8]) -> (u16, Cow<'a, [u8]>) {
    if !should_deflate(name, data) {
        return (METHOD_STORE, Cow::Borrowed(data));
    }
    let mut encoder = DeflateEncoder::new(Vec::with_capacity(data.len() / 4), Compression::fast());
    if encoder.write_all(data).is_ok()
        && let Ok(compressed) = encoder.finish()
        && compressed.len() < data.len()
    {
        return (METHOD_DEFLATE, Cow::Owned(compressed));
    }
    (METHOD_STORE, Cow::Borrowed(data))
}

struct CentralMeta<'a> {
    name_bytes: &'a [u8],
    method: u16,
    crc: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    offset: u32,
}

struct OwnedCentralMeta {
    name_bytes: Vec<u8>,
    method: u16,
    crc: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    offset: u32,
}

fn local_header(
    method: u16,
    crc: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    name_len: u16,
) -> [u8; 30] {
    let mut h = [0u8; 30];
    h[0..4].copy_from_slice(&0x0403_4b50u32.to_le_bytes());
    h[4..6].copy_from_slice(&20u16.to_le_bytes());
    h[6..8].copy_from_slice(&0u16.to_le_bytes());
    h[8..10].copy_from_slice(&method.to_le_bytes());
    h[10..12].copy_from_slice(&DOS_TIME.to_le_bytes());
    h[12..14].copy_from_slice(&DOS_DATE.to_le_bytes());
    h[14..18].copy_from_slice(&crc.to_le_bytes());
    h[18..22].copy_from_slice(&compressed_size.to_le_bytes());
    h[22..26].copy_from_slice(&uncompressed_size.to_le_bytes());
    h[26..28].copy_from_slice(&name_len.to_le_bytes());
    h[28..30].copy_from_slice(&0u16.to_le_bytes());
    h
}

fn central_header(
    method: u16,
    crc: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    name_len: u16,
    offset: u32,
) -> [u8; 46] {
    let mut h = [0u8; 46];
    h[0..4].copy_from_slice(&0x0201_4b50u32.to_le_bytes());
    h[4..6].copy_from_slice(&20u16.to_le_bytes());
    h[6..8].copy_from_slice(&20u16.to_le_bytes());
    h[8..10].copy_from_slice(&0u16.to_le_bytes());
    h[10..12].copy_from_slice(&method.to_le_bytes());
    h[12..14].copy_from_slice(&DOS_TIME.to_le_bytes());
    h[14..16].copy_from_slice(&DOS_DATE.to_le_bytes());
    h[16..20].copy_from_slice(&crc.to_le_bytes());
    h[20..24].copy_from_slice(&compressed_size.to_le_bytes());
    h[24..28].copy_from_slice(&uncompressed_size.to_le_bytes());
    h[28..30].copy_from_slice(&name_len.to_le_bytes());
    h[30..32].copy_from_slice(&0u16.to_le_bytes());
    h[32..34].copy_from_slice(&0u16.to_le_bytes());
    h[34..36].copy_from_slice(&0u16.to_le_bytes());
    h[36..38].copy_from_slice(&0u16.to_le_bytes());
    h[38..42].copy_from_slice(&0u32.to_le_bytes());
    h[42..46].copy_from_slice(&offset.to_le_bytes());
    h
}

fn eocd_record(entry_count: u16, central_size: u32, central_offset: u32) -> [u8; 22] {
    let mut e = [0u8; 22];
    e[0..4].copy_from_slice(&0x0605_4b50u32.to_le_bytes());
    e[4..6].copy_from_slice(&0u16.to_le_bytes());
    e[6..8].copy_from_slice(&0u16.to_le_bytes());
    e[8..10].copy_from_slice(&entry_count.to_le_bytes());
    e[10..12].copy_from_slice(&entry_count.to_le_bytes());
    e[12..16].copy_from_slice(&central_size.to_le_bytes());
    e[16..20].copy_from_slice(&central_offset.to_le_bytes());
    e[20..22].copy_from_slice(&0u16.to_le_bytes());
    e
}

/// Builds a ZIP archive into a single pre-sized `Vec<u8>`, compressing XML
/// parts with fast raw DEFLATE.
pub fn zip_archive(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut prepared: Vec<(CentralMeta<'_>, Cow<'_, [u8]>)> = Vec::with_capacity(entries.len());
    let mut total_bytes = 22usize;
    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let crc = crc32(data);
        let (method, payload) = encode_payload(name, data);
        let compressed_size = payload.len() as u32;
        let uncompressed_size = data.len() as u32;
        total_bytes += 30 + name_bytes.len() + payload.len() + 46 + name_bytes.len();
        prepared.push((
            CentralMeta {
                name_bytes,
                method,
                crc,
                compressed_size,
                uncompressed_size,
                offset: 0,
            },
            payload,
        ));
    }

    let mut archive = Vec::with_capacity(total_bytes);
    for (meta, payload) in &mut prepared {
        meta.offset = archive.len() as u32;
        let header = local_header(
            meta.method,
            meta.crc,
            meta.compressed_size,
            meta.uncompressed_size,
            meta.name_bytes.len() as u16,
        );
        archive.extend_from_slice(&header);
        archive.extend_from_slice(meta.name_bytes);
        archive.extend_from_slice(payload);
    }

    let central_offset = archive.len() as u32;
    for (meta, _) in &prepared {
        let header = central_header(
            meta.method,
            meta.crc,
            meta.compressed_size,
            meta.uncompressed_size,
            meta.name_bytes.len() as u16,
            meta.offset,
        );
        archive.extend_from_slice(&header);
        archive.extend_from_slice(meta.name_bytes);
    }
    let central_size = archive.len() as u32 - central_offset;
    let eocd = eocd_record(prepared.len() as u16, central_size, central_offset);
    archive.extend_from_slice(&eocd);
    archive
}

/// Streaming ZIP writer that writes each entry directly to `W` as it arrives
/// so multi-sheet workbooks never hold every uncompressed worksheet in memory
/// at once.
pub struct ZipWriter<W: Write> {
    out: W,
    written: u64,
    entries: Vec<OwnedCentralMeta>,
}

impl<W: Write> ZipWriter<W> {
    pub fn new(out: W) -> Self {
        Self {
            out,
            written: 0,
            entries: Vec::new(),
        }
    }

    /// Writes one archive entry, compressing with fast raw DEFLATE when
    /// beneficial.
    pub fn write_entry(&mut self, name: &str, data: &[u8]) -> io::Result<()> {
        let name_bytes = name.as_bytes();
        let crc = crc32(data);
        let (method, payload) = encode_payload(name, data);
        let compressed_size = payload.len() as u32;
        let uncompressed_size = data.len() as u32;
        let offset = self.written as u32;

        let header = local_header(
            method,
            crc,
            compressed_size,
            uncompressed_size,
            name_bytes.len() as u16,
        );
        self.out.write_all(&header)?;
        self.out.write_all(name_bytes)?;
        self.out.write_all(&payload)?;
        self.written += (header.len() + name_bytes.len() + payload.len()) as u64;

        self.entries.push(OwnedCentralMeta {
            name_bytes: name_bytes.to_vec(),
            method,
            crc,
            compressed_size,
            uncompressed_size,
            offset,
        });
        Ok(())
    }

    /// Writes the central directory and end-of-central-directory record,
    /// returning the inner writer.
    pub fn finish(mut self) -> io::Result<W> {
        let central_offset = self.written as u32;
        let mut central_size = 0u32;
        for meta in &self.entries {
            let header = central_header(
                meta.method,
                meta.crc,
                meta.compressed_size,
                meta.uncompressed_size,
                meta.name_bytes.len() as u16,
                meta.offset,
            );
            self.out.write_all(&header)?;
            self.out.write_all(&meta.name_bytes)?;
            central_size += (header.len() + meta.name_bytes.len()) as u32;
        }
        let eocd = eocd_record(self.entries.len() as u16, central_size, central_offset);
        self.out.write_all(&eocd)?;
        self.out.flush()?;
        Ok(self.out)
    }
}

/// Test helper that extracts and inflates a named entry from either a STORE or
/// DEFLATE ZIP archive.
#[cfg(test)]
pub(crate) fn unzip_entry(bytes: &[u8], name: &str) -> Option<String> {
    use std::io::Read;

    let needle = name.as_bytes();
    let mut pos = 0usize;
    while pos + 30 <= bytes.len() && bytes[pos..pos + 4] == [0x50, 0x4B, 3, 4] {
        let method = u16::from_le_bytes([bytes[pos + 8], bytes[pos + 9]]);
        let comp_size = u32::from_le_bytes(bytes[pos + 18..pos + 22].try_into().ok()?) as usize;
        let name_len = u16::from_le_bytes([bytes[pos + 26], bytes[pos + 27]]) as usize;
        let extra_len = u16::from_le_bytes([bytes[pos + 28], bytes[pos + 29]]) as usize;
        let name_start = pos + 30;
        let data_start = name_start + name_len + extra_len;
        let data_end = data_start + comp_size;
        if data_end > bytes.len() {
            return None;
        }
        if &bytes[name_start..name_start + name_len] == needle {
            let raw = &bytes[data_start..data_end];
            return match method {
                METHOD_STORE => String::from_utf8(raw.to_vec()).ok(),
                METHOD_DEFLATE => {
                    let mut dec = flate2::read::DeflateDecoder::new(raw);
                    let mut out = String::new();
                    dec.read_to_string(&mut out).ok()?;
                    Some(out)
                }
                _ => None,
            };
        }
        pos = data_end;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_known_values() {
        // CRC32 of "123456789" is 0xCBF43926
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        // CRC32 of empty data
        assert_eq!(crc32(b""), 0x0000_0000);
    }

    #[test]
    fn zip_archive_basic() {
        let entries = vec![
            ("a.txt".to_string(), b"hello".to_vec()),
            ("b.txt".to_string(), b"world".to_vec()),
        ];
        let archive = zip_archive(&entries);
        // Starts with local file header
        assert!(archive.starts_with(&0x0403_4b50u32.to_le_bytes()));
        // Ends with end of central directory record
        let eocd = &archive[archive.len() - 22..];
        assert_eq!(&eocd[0..4], &0x0605_4b50u32.to_le_bytes());
        // Entry count in EOCD
        let count = u16::from_le_bytes([eocd[10], eocd[11]]);
        assert_eq!(count, 2);
    }

    #[test]
    fn zip_archive_contains_file_data() {
        let entries = vec![("test.txt".to_string(), b"hello world".to_vec())];
        let archive = zip_archive(&entries);
        let text = String::from_utf8_lossy(&archive);
        assert!(text.contains("hello world"));
        assert!(text.contains("test.txt"));
    }

    #[test]
    fn zip_archive_deflates_large_xml_and_round_trips() {
        let xml: String = (0..500)
            .map(|i| format!("<row r=\"{i}\"><c r=\"A{i}\"><v>{i}</v></c></row>"))
            .collect();
        let entries = vec![(
            "xl/worksheets/sheet1.xml".to_string(),
            xml.clone().into_bytes(),
        )];
        let archive = zip_archive(&entries);
        // Compressed archive must be dramatically smaller than raw XML.
        assert!(
            archive.len() * 4 < xml.len(),
            "expected >=4x compression, got {} vs {} bytes",
            archive.len(),
            xml.len()
        );
        // Compression method in local header is DEFLATE (8).
        assert_eq!(u16::from_le_bytes([archive[8], archive[9]]), METHOD_DEFLATE);
        // Inflates back byte-for-byte.
        assert_eq!(
            unzip_entry(&archive, "xl/worksheets/sheet1.xml").as_deref(),
            Some(xml.as_str())
        );
    }

    #[test]
    fn streaming_zip_writer_matches_zip_archive() {
        let xml: String = (0..200)
            .map(|i| format!("<row r=\"{i}\"><c r=\"A{i}\"><v>{i}</v></c></row>"))
            .collect();
        let entries = vec![
            ("tiny.xml".to_string(), b"<a/>".to_vec()),
            ("big.xml".to_string(), xml.into_bytes()),
        ];
        let expected = zip_archive(&entries);
        let mut zw = ZipWriter::new(Vec::new());
        for (name, data) in &entries {
            zw.write_entry(name, data).unwrap();
        }
        let streamed = zw.finish().unwrap();
        assert_eq!(streamed, expected);
    }
}
