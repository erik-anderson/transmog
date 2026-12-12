//! Validate and decode compressed browser logs without extracting files.
use super::{
    AppError, ArchiveSelection, AtomicBool, CancelReader, NetlogDocument, SourceReader,
    ValidatedArchiveMember, Value, decode_netlog, invalid, json_error,
};
use crate::trace_format::{is_gzip, is_zip};
use flate2::read::MultiGzDecoder;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{self, Read, Seek, SeekFrom},
};
use zip::{CompressionMethod, ZipArchive};

const TEMPORARY_STORAGE_MIN_BYTES: u64 = 500_000_000;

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
        let mut archive = BrowserZip::open(reader, canceled)?;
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
    let gzip = MultiGzDecoder::new(CancelReader { reader, canceled });
    let records = super::netlog_store::Records::select(selection.netlog_disk_allowed)?;
    Ok((
        decode_netlog(gzip, canceled, Some(records))?,
        Container::Gzip,
    ))
}

struct BrowserZip<'a> {
    archive: ZipArchive<CancelReader<'a, SourceReader>>,
    entries: BTreeMap<String, (usize, u64)>,
    canceled: &'a AtomicBool,
}

impl<'a> BrowserZip<'a> {
    fn open(reader: SourceReader, canceled: &'a AtomicBool) -> Result<Self, AppError> {
        let archive_error = || json_error(canceled, "The browser ZIP is invalid or unreadable");
        let mut archive =
            ZipArchive::new(CancelReader { reader, canceled }).map_err(|_| archive_error())?;
        archive
            .validate_header_consistency()
            .map_err(|_| archive_error())?;
        let mut entries = BTreeMap::new();
        for index in 0..archive.len() {
            check_canceled(canceled)?;
            let entry = archive.by_index_data(index).map_err(|_| archive_error())?;
            if !entry.is_file()
                || entry.encrypted()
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
            inner: entry,
            bytes: 0,
            digest: Sha256::new(),
        };
        let document = decode_netlog(&mut reader, self.canceled, records)?;
        if reader.bytes != size {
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
    bytes: u64,
    digest: Sha256,
}

impl<R: Read> Read for DigestReader<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(bytes)?;
        self.bytes += count as u64;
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
    !name.contains(['\\', ':'])
        && !name.chars().any(char::is_control)
        && name.split('/').all(|part| !matches!(part, "" | "." | ".."))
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
    fn netlog_compressed_spools_keep_oversized_records() {
        let payload = "x".repeat(2 * 1024 * 1024);
        let log = format!(
            r#"{{"constants":{{}},"events":[{{"type":"SOCKET_ALIVE","source":{{"id":1,"type":"SOCKET"}},"params":{{"details":"{payload}"}}}}]}}"#
        );
        for archive in [
            gzip(log.as_bytes()),
            zip(&[("netlog.json", CompressionMethod::Deflated, &log)]),
        ] {
            let (decoded, _) = read(
                source(&archive),
                ArchiveSelection::default(),
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(
                decoded.records.unwrap().test_first()["params"]["details"],
                payload
            );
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
    fn netlog_zip_accepts_long_safe_member_paths() {
        let name = format!("{}log.jsonl", "browser/".repeat(150));
        let archive = zip(&[(&name, CompressionMethod::Deflated, JSONL)]);
        let (_, container) = read(
            source(&archive),
            ArchiveSelection::default(),
            &AtomicBool::default(),
        )
        .unwrap();
        assert!(matches!(container, Container::Zip(path) if path == name));
        assert!(!safe_member_name(&format!("../{name}")));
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
    fn netlog_zip_rejects_a_member_with_the_wrong_decoded_length() {
        let canceled = AtomicBool::new(false);
        let mut archive = BrowserZip::open(
            source(&zip(&[("capture.json", CompressionMethod::Stored, LOG)])),
            &canceled,
        )
        .unwrap();
        let error = archive.decode(0, LOG.len() as u64 - 1, None).err().unwrap();
        assert!(error.message.contains("stored length"));
    }
}
