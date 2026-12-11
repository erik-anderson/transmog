//! Validate and decode compressed browser logs without extracting files.
use super::{
    AppError, ArchiveSelection, AtomicBool, CancelReader, NetlogDocument, SourceReader,
    ValidatedArchiveMember, Value, decode_netlog, invalid, json_error,
};
use crate::trace_format::{is_gzip, is_zip};
use flate2::read::MultiGzDecoder;
use sha2::{Digest, Sha256};
use std::{
    cell::Cell,
    collections::BTreeMap,
    io::{self, Read, Seek, SeekFrom},
};
use zip::{CompressionMethod, ZipArchive};

const TEMPORARY_STORAGE_MIN_BYTES: u64 = 500_000_000;
const MAX_DECODED_LOG: u64 = 256 * 1024 * 1024;
const MAX_COMPRESSED_LOG: u64 = MAX_DECODED_LOG + 1024 * 1024;
const MAX_ZIP_SCAN: u64 = 2 * MAX_DECODED_LOG;
const MAX_ZIP_METADATA: u64 = 16 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 4096;

pub(super) enum Container {
    Plain,
    Gzip,
    Zip(String),
}

impl Container {
    pub(super) fn record(self, context: &mut Value) {
        match self {
            Self::Plain => {}
            Self::Gzip => context["container"] = "gzip".into(),
            Self::Zip(name) => {
                context["container"] = "zip".into();
                context["archiveMember"] = name.into();
            }
        }
    }
}

fn container_magic(reader: &SourceReader, canceled: &AtomicBool) -> Result<Vec<u8>, AppError> {
    let mut reader = CancelReader {
        reader: reader.clone(),
        canceled,
    };
    let mut magic = Vec::with_capacity(4);
    reader
        .seek(SeekFrom::Start(0))
        .and_then(|_| reader.take(4).read_to_end(&mut magic))
        .map_err(|_| json_error(canceled, "Browser log is unreadable"))?;
    Ok(magic)
}

pub(super) fn read(
    reader: SourceReader,
    mut selection: ArchiveSelection<'_>,
    canceled: &AtomicBool,
) -> Result<(NetlogDocument, Container), AppError> {
    let magic = container_magic(&reader, canceled)?;
    selection.netlog_disk_allowed &= reader.length() >= TEMPORARY_STORAGE_MIN_BYTES;
    if is_zip(&magic) {
        let compressed = Cell::new(MAX_ZIP_METADATA);
        let mut archive = BrowserZip::open(reader, canceled, &compressed)?;
        return archive.select(selection);
    }
    if selection.member.is_some() {
        return Err(invalid("The selected browser log requires a ZIP archive"));
    }
    if !is_gzip(&magic) {
        use super::netlog_store::{OriginalInput, Records};
        if selection.netlog_disk_allowed {
            let records = Records::disk()?;
            return Ok((
                decode_netlog(reader, canceled, Some(records))?,
                Container::Plain,
            ));
        }
        let records = Records::original(
            reader.clone(),
            u64::from(magic.starts_with(&[0xef, 0xbb, 0xbf])) * 3,
        );
        let mut input = OriginalInput::new(reader)?;
        let mut decoded = decode_netlog(&mut input, canceled, Some(records))?;
        input.finish(decoded.records.as_mut().expect("plain log records"));
        return Ok((decoded, Container::Plain));
    }
    if reader.length() > MAX_COMPRESSED_LOG {
        return Err(invalid("The compressed browser log exceeds its byte limit"));
    }
    let gzip = MultiGzDecoder::new(CancelReader { reader, canceled });
    let remaining = Cell::new(MAX_DECODED_LOG);
    let mut bounded = OutputReader::new(gzip, MAX_DECODED_LOG, &remaining);
    let records = super::netlog_store::Records::select(selection.netlog_disk_allowed)?;
    let decoded = decode_netlog(&mut bounded, canceled, Some(records));
    if bounded.overflow {
        return Err(invalid(
            "The decompressed browser log exceeds its byte limit",
        ));
    }
    Ok((decoded?, Container::Gzip))
}

// Bound the effective work during both the metadata and decompression passes.
struct ZipSource<'a> {
    reader: SourceReader,
    compressed: &'a Cell<u64>,
}
impl Read for ZipSource<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let remaining = self.compressed.get();
        if remaining == 0 && !bytes.is_empty() {
            return Err(io::Error::other("Browser ZIP exceeds its read limit"));
        }
        let max = bytes
            .len()
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        let count = self.reader.read(&mut bytes[..max])?;
        self.compressed.set(remaining - count as u64);
        Ok(count)
    }
}
impl Seek for ZipSource<'_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.reader.seek(position)
    }
}

struct BrowserZip<'a> {
    archive: ZipArchive<CancelReader<'a, ZipSource<'a>>>,
    entries: BTreeMap<String, (usize, u64)>,
    canceled: &'a AtomicBool,
    compressed: &'a Cell<u64>,
    remaining: Cell<u64>,
}

impl<'a> BrowserZip<'a> {
    fn open(
        reader: SourceReader,
        canceled: &'a AtomicBool,
        compressed: &'a Cell<u64>,
    ) -> Result<Self, AppError> {
        let archive_error = || json_error(canceled, "The browser ZIP is invalid or unreadable");
        let mut archive = ZipArchive::new(CancelReader {
            reader: ZipSource { reader, compressed },
            canceled,
        })
        .map_err(|_| archive_error())?;
        if archive.len() > MAX_ZIP_ENTRIES {
            return Err(invalid("The browser ZIP contains too many files"));
        }
        archive
            .validate_header_consistency()
            .map_err(|_| archive_error())?;
        compressed.set(2 * MAX_COMPRESSED_LOG);
        let mut entries = BTreeMap::new();
        for index in 0..archive.len() {
            check_canceled(canceled)?;
            let entry = archive.by_index_data(index).map_err(|_| archive_error())?;
            if !entry.is_file()
                || entry.encrypted()
                || entry.size() > MAX_DECODED_LOG
                || entry.compressed_size() > MAX_COMPRESSED_LOG
                || !matches!(
                    entry.compression(),
                    CompressionMethod::Stored | CompressionMethod::Deflated
                )
            {
                continue;
            }
            let name = entry.name().map_err(|_| archive_error())?;
            if safe_member_name(&name)
                && entries
                    .insert(name.into_owned(), (index, entry.size()))
                    .is_some()
            {
                return Err(invalid("The browser ZIP contains duplicate member names"));
            }
        }
        Ok(Self {
            archive,
            entries,
            canceled,
            compressed,
            remaining: Cell::new(MAX_ZIP_SCAN),
        })
    }

    fn candidates(&mut self) -> Result<Vec<ValidatedArchiveMember>, AppError> {
        let entries = std::mem::take(&mut self.entries);
        let mut candidates = Vec::new();
        for (name, (index, size)) in &entries {
            if *size == 0 {
                check_canceled(self.canceled)?;
                continue;
            }
            let decoded = self.decode(*index, *size, None);
            check_canceled(self.canceled)?;
            if let Ok((_, digest)) = decoded {
                candidates.push(ValidatedArchiveMember {
                    name: name.clone(),
                    digest,
                });
            } else if self.remaining.get() == 0 || self.compressed.get() == 0 {
                return Err(invalid("The browser ZIP exceeds its scan limit"));
            }
        }
        self.entries = entries;
        Ok(candidates)
    }

    fn select(
        &mut self,
        selection: ArchiveSelection<'_>,
    ) -> Result<(NetlogDocument, Container), AppError> {
        let (selected, expected_digest) = if let Some(requested) = selection.member {
            (requested.to_owned(), selection.expected_digest.copied())
        } else {
            let candidates = self.candidates()?;
            match candidates.as_slice() {
                [] => {
                    return Err(invalid(
                        "The ZIP contains no supported Chromium NetLog files",
                    ));
                }
                [member] => (member.name.clone(), Some(member.digest)),
                _ => {
                    if let Some(choices) = selection.choices {
                        *choices = candidates;
                    }
                    if let Some(required) = selection.required {
                        required.store(true, std::sync::atomic::Ordering::Release);
                    }
                    return Err(invalid("Choose a browser log from this ZIP."));
                }
            }
        };
        let (index, size) = *self
            .entries
            .get(&selected)
            .ok_or_else(|| invalid("The selected browser log is unavailable in this ZIP"))?;
        self.compressed.set(MAX_COMPRESSED_LOG);
        self.remaining.set(MAX_DECODED_LOG);
        let (decoded, digest) = self.decode(
            index,
            size,
            Some(super::netlog_store::Records::select(
                selection.netlog_disk_allowed,
            )?),
        )?;
        if expected_digest.is_some_and(|expected| expected != digest) {
            return Err(super::unavailable(
                "The browser ZIP member changed. Open the archive again.",
            ));
        }
        Ok((decoded, Container::Zip(selected)))
    }

    fn decode(
        &mut self,
        index: usize,
        size: u64,
        records: Option<super::netlog_store::Records>,
    ) -> Result<(NetlogDocument, [u8; 32]), AppError> {
        check_canceled(self.canceled)?;
        let entry = self
            .archive
            .by_index(index)
            .map_err(|_| json_error(self.canceled, "The browser ZIP member is unreadable"))?;
        let mut reader = DigestReader {
            inner: OutputReader::new(entry, size, &self.remaining),
            digest: Sha256::new(),
        };
        let document = decode_netlog(&mut reader, self.canceled, records)?;
        if reader.inner.remaining != 0 || reader.inner.overflow {
            return Err(invalid(
                "The browser ZIP member does not match its stored length",
            ));
        }
        if !document.document.candidate {
            return Err(json_error(
                self.canceled,
                "The ZIP member is not a Chromium NetLog",
            ));
        }
        Ok((document, reader.digest.finalize().into()))
    }
}

struct DigestReader<R> {
    inner: R,
    digest: Sha256,
}

impl<R: Read> Read for DigestReader<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(bytes)?;
        self.digest.update(&bytes[..count]);
        Ok(count)
    }
}

fn check_canceled(canceled: &AtomicBool) -> Result<(), AppError> {
    if canceled.load(std::sync::atomic::Ordering::Acquire) {
        Err(super::unavailable("Trace import canceled"))
    } else {
        Ok(())
    }
}

fn safe_member_name(name: &str) -> bool {
    name.len() <= 1024
        && !name.contains(['\\', ':'])
        && !name.chars().any(char::is_control)
        && name.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

struct OutputReader<'a, R> {
    reader: R,
    remaining: u64,
    total: &'a Cell<u64>,
    overflow: bool,
}

impl<'a, R> OutputReader<'a, R> {
    const fn new(reader: R, remaining: u64, total: &'a Cell<u64>) -> Self {
        Self {
            reader,
            remaining,
            total,
            overflow: false,
        }
    }
}

impl<R: Read> Read for OutputReader<'_, R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let total = self.total.get();
        let limit = self.remaining.min(total);
        if limit == 0 {
            // A synthetic EOF would turn a size-limit error into successful truncated recovery.
            if self.reader.read(&mut [0])? == 0 {
                return Ok(0);
            }
            self.overflow = true;
            return Err(io::Error::other(
                "Decompressed browser log exceeds its byte limit",
            ));
        }
        let max = bytes
            .len()
            .min(usize::try_from(limit).unwrap_or(usize::MAX));
        let count = self.reader.read(&mut bytes[..max])?;
        self.remaining -= count as u64;
        self.total.set(total - count as u64);
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use std::io::{Cursor, Write};
    use zip::{ZipWriter, write::SimpleFileOptions};

    const LOG: &str = r#"{"events":[{"time":"10","type":"URL_REQUEST_START_JOB","phase":"PHASE_BEGIN","source":{"id":7,"type":"URL_REQUEST"},"params":{"url":"https://example.invalid/"}}],"constants":{}}"#;
    const JSONL: &str = concat!(
        "{\"type\":\"constants\",\"constants\":{}}\n",
        "{\"type\":\"event\",\"event\":{\"type\":2,\"source\":{\"type\":1,\"id\":9}}}\n",
        "{\"type\":\"end\"}\n"
    );

    fn source(bytes: &[u8]) -> SourceReader {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(bytes).unwrap();
        SourceReader::new(file).unwrap()
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
        gzip.write_all(bytes).unwrap();
        gzip.finish().unwrap()
    }

    fn zip(entries: &[(&str, CompressionMethod, &str)]) -> Vec<u8> {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, method, text) in entries {
            zip.start_file(
                *name,
                SimpleFileOptions::default().compression_method(*method),
            )
            .unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    fn legacy_prefix() -> String {
        format!(
            r#"{{"constants":{{}},"events":[{},"#,
            serde_json::from_str::<Value>(LOG).unwrap()["events"][0]
        )
    }

    fn selected(member: &str) -> ArchiveSelection<'_> {
        ArchiveSelection {
            member: Some(member),
            ..ArchiveSelection::default()
        }
    }

    #[test]
    fn netlog_small_sources_stay_in_memory_even_with_the_disk_option() {
        let canceled = AtomicBool::new(false);
        let archives = [
            LOG.as_bytes().to_vec(),
            gzip(LOG.as_bytes()),
            zip(&[("capture.json", CompressionMethod::Stored, LOG)]),
        ];
        for archive in archives {
            let (document, _) = read(
                source(&archive),
                ArchiveSelection {
                    netlog_disk_allowed: true,
                    ..ArchiveSelection::default()
                },
                &canceled,
            )
            .unwrap();
            let index = document.records.unwrap().finish(&canceled).unwrap();
            assert!(index.directory().is_none());
        }
    }

    #[test]
    fn netlog_gzip_checks_integrity_and_recovers_only_valid_uncompressed_prefixes() {
        let canceled = AtomicBool::new(false);
        let mut bytes = gzip(format!("\u{feff}{JSONL}").as_bytes());
        let (decoded, container) =
            read(source(&bytes), ArchiveSelection::default(), &canceled).unwrap();
        assert!(matches!(container, Container::Gzip));
        assert_eq!(decoded.document.notes, [] as [String; 0]);
        assert_eq!(decoded.records.unwrap().test_first()["source"]["id"], 9);
        let checksum = bytes.len() - 8;
        bytes[checksum] ^= 1;
        assert!(read(source(&bytes), ArchiveSelection::default(), &canceled).is_err());

        let mut bytes = gzip(legacy_prefix().as_bytes());
        let (decoded, _) = read(source(&bytes), ArchiveSelection::default(), &canceled).unwrap();
        assert_eq!(decoded.records.unwrap().test_count(), 1);
        assert_eq!(decoded.document.notes.len(), 1);
        let checksum = bytes.len() - 8;
        bytes[checksum] ^= 1;
        assert!(read(source(&bytes), ArchiveSelection::default(), &canceled).is_err());
        let trailing = gzip(format!("{LOG} {{\"type\":").as_bytes());
        assert!(read(source(&trailing), ArchiveSelection::default(), &canceled).is_err());
        assert!(read(source(LOG.as_bytes()), selected("inside.json"), &canceled).is_err());
    }

    #[test]
    fn netlog_zip_lists_only_valid_members_and_requires_selection_when_ambiguous() {
        use CompressionMethod::{Deflated, Stored};
        let canceled = AtomicBool::new(false);
        let archive = source(&zip(&[
            ("z/log.txt", Deflated, LOG),
            (
                "not-a-log.json",
                Stored,
                r#"{"constants":{},"events":[{}]}"#,
            ),
            ("a/second.jsonl", Stored, JSONL),
            ("after.json", Deflated, &format!("{LOG} {{\"type\":")),
            (
                "bad.json",
                Deflated,
                r#"{"constants":{},"events":[{broken}]}"#,
            ),
        ]));
        let mut choices = Vec::new();
        let required = AtomicBool::new(false);
        let (error, choices) = {
            let error = read(
                archive.clone(),
                ArchiveSelection {
                    choices: Some(&mut choices),
                    required: Some(&required),
                    ..ArchiveSelection::default()
                },
                &canceled,
            )
            .err()
            .unwrap();
            (error, choices)
        };
        assert!(!error.message.contains("z/log.txt"));
        assert!(required.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(
            choices
                .iter()
                .map(|choice| choice.name.as_str())
                .collect::<Vec<_>>(),
            ["a/second.jsonl", "z/log.txt"]
        );
        let (decoded, container) = read(
            archive.clone(),
            ArchiveSelection {
                expected_digest: Some(&choices[1].digest),
                ..selected("z/log.txt")
            },
            &canceled,
        )
        .unwrap();
        assert!(matches!(container, Container::Zip(ref name) if name == "z/log.txt"));
        assert_eq!(decoded.records.unwrap().test_first()["source"]["id"], 7);
        let changed = source(&zip(&[("z/log.txt", Deflated, JSONL)]));
        assert!(
            read(
                changed,
                ArchiveSelection {
                    expected_digest: Some(&choices[1].digest),
                    ..selected("z/log.txt")
                },
                &canceled
            )
            .is_err()
        );
        assert!(read(archive.clone(), selected("not-a-log.json"), &canceled).is_err());
        assert!(read(archive.clone(), selected("missing"), &canceled).is_err());
        let canceled = AtomicBool::new(true);
        assert!(read(archive, ArchiveSelection::default(), &canceled).is_err());
    }

    #[test]
    fn netlog_zip_automatically_selects_sole_candidate_and_checks_crc() {
        use CompressionMethod::Stored;
        let canceled = AtomicBool::new(false);
        let prefix = legacy_prefix();
        let mut bytes = zip(&[
            ("logs/capture.json", Stored, &prefix),
            ("readme", Stored, "documentation"),
        ]);
        let (decoded, container) =
            read(source(&bytes), ArchiveSelection::default(), &canceled).unwrap();
        assert!(matches!(container, Container::Zip(ref name) if name == "logs/capture.json"));
        assert_eq!(decoded.document.notes.len(), 1);
        let offset = bytes
            .windows(prefix.len())
            .position(|bytes| bytes == prefix.as_bytes())
            .unwrap();
        let changed = prefix.find("\"10\"").unwrap() + 1;
        bytes[offset + changed] = b'2';
        assert!(read(source(&bytes), ArchiveSelection::default(), &canceled).is_err());
        assert!(read(source(&bytes), selected("logs/capture.json"), &canceled).is_err());
    }

    #[test]
    fn netlog_zip_accepts_a_candidate_at_the_exact_scan_limit() {
        let canceled = AtomicBool::new(false);
        let compressed = Cell::new(MAX_ZIP_METADATA);
        let mut archive = BrowserZip::open(
            source(&zip(&[
                ("capture.json", CompressionMethod::Stored, LOG),
                ("empty.txt", CompressionMethod::Stored, ""),
            ])),
            &canceled,
            &compressed,
        )
        .unwrap();
        archive.remaining.set(LOG.len() as u64);
        let candidates = archive.candidates().unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].name, "capture.json");
        archive.remaining.set(LOG.len() as u64 - 1);
        let error = archive.candidates().err().unwrap();
        assert!(error.message.contains("scan limit"));
    }

    #[test]
    fn output_limit_cannot_look_like_a_recoverable_json_eof() {
        let bytes = format!(
            r#"{{"constants":{{}},"events":[{}],"#,
            serde_json::from_str::<Value>(LOG).unwrap()["events"][0]
        );
        let remaining = Cell::new(bytes.len() as u64 - 1);
        let mut limited = OutputReader::new(bytes.as_bytes(), u64::MAX, &remaining);
        assert!(decode_netlog(&mut limited, &AtomicBool::new(false), None).is_err());
        assert!(limited.overflow);
    }
}
