use super::*;
use std::io::Cursor;

#[test]
fn partial_tail_cannot_hide_the_last_complete_footer_behind_a_stale_locator() {
    let limits = CaptureLimits::default();
    for sealed in [false, true] {
        let mut writer = CaptureWriter::new(Cursor::new(Vec::new()), limits).unwrap();
        writer.enable_checkpoint_locators();
        writer.checkpoint().unwrap();
        writer
            .append(&crate::loss_record(7, 1, 1, "after checkpoint"))
            .unwrap();
        // The new footer reached storage but its locator did not.
        writer.locator = None;
        if sealed {
            writer.seal().unwrap();
        } else {
            writer.checkpoint().unwrap();
        }
        let committed = writer.bytes_written();
        let mut bytes = writer.into_inner().unwrap().into_inner();
        bytes.extend_from_slice(b"partial block");
        let result = CaptureReader::new(Cursor::new(bytes), limits);
        if sealed {
            assert!(matches!(result, Err(CaptureError::AuthenticationFailed)));
        } else {
            let mut reader = result.unwrap();
            assert_eq!(reader.valid_bytes(), committed);
            assert!(reader.truncated_tail());
            assert_eq!(reader.scan(false).unwrap().records, 1);
        }
    }
}

#[test]
fn authenticated_footer_with_impossible_length_cannot_select_an_older_checkpoint() {
    let limits = CaptureLimits::default();
    let mut writer = CaptureWriter::new(Cursor::new(Vec::new()), limits).unwrap();
    writer.enable_checkpoint_locators();
    writer.checkpoint().unwrap();
    writer
        .append(&crate::loss_record(0, 1, 1, "newer checkpoint"))
        .unwrap();
    writer.checkpoint().unwrap();
    let codec = writer.codec.clone();
    let index = writer.block - 1;
    let mut bytes = writer.into_inner().unwrap().into_inner();
    let last = bytes.len() - codec.block_bytes();
    let mut footer = codec.decode_block(index, &bytes[last..]).unwrap();
    assert_eq!(footer[0], FOOTER);
    footer[1..5].copy_from_slice(&u32::MAX.to_le_bytes());
    bytes[last..].copy_from_slice(&codec.encode_block(index, &footer).unwrap());
    assert!(matches!(
        CaptureReader::new(Cursor::new(bytes), limits),
        Err(CaptureError::InvalidMagic)
    ));
}

#[test]
fn recovery_does_not_hide_a_footer_read_error_behind_an_older_checkpoint() {
    struct FaultyDisk(Cursor<Vec<u8>>);
    impl Seek for FaultyDisk {
        fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
            self.0.seek(from)
        }
    }
    impl Read for FaultyDisk {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if self.0.position() == (self.0.get_ref().len() - BLOCK_BYTES) as u64 {
                return Err(io::Error::other("footer read failed"));
            }
            self.0.read(buffer)
        }
    }
    let limits = CaptureLimits::default();
    let mut writer = CaptureWriter::new(Vec::new(), limits).unwrap();
    writer.checkpoint().unwrap();
    writer.append(&super::tests::body(1, vec![7; 256])).unwrap();
    writer.seal().unwrap();
    let disk = FaultyDisk(Cursor::new(writer.into_inner().unwrap()));
    assert!(matches!(
        CaptureReader::new(disk, limits),
        Err(CaptureError::Io(_))
    ));
}

#[test]
fn sealed_extensions_are_readable_under_the_same_nesting_limits() {
    for limits in [CaptureLimits::default(), CaptureLimits::format_maximum()] {
        for depth in [126, 127, 128] {
            let mut payload = serde_json::Value::Null;
            for _ in 0..depth {
                payload = serde_json::Value::Array(vec![payload]);
            }
            let record = CaptureRecord {
                sequence: 1,
                exchange_id: 1,
                kind: CaptureRecordKind::Unknown {
                    kind: "extension".into(),
                    payload,
                },
            };
            let mut writer = CaptureWriter::new(Vec::new(), limits).unwrap();
            let fits = depth
                <= if limits.uses_format_maximum() {
                    127
                } else {
                    126
                };
            assert_eq!(writer.metadata_record_fits(&record).unwrap(), fits);
            if !fits {
                assert!(matches!(
                    writer.append(&record),
                    Err(CaptureError::QuotaExceeded)
                ));
                continue;
            }
            writer.append(&record).unwrap();
            writer.seal().unwrap();
            let mut reader =
                CaptureReader::new(Cursor::new(writer.into_inner().unwrap()), limits).unwrap();
            assert_eq!(reader.read_next().unwrap().unwrap().record, record);
        }
    }
}

#[test]
fn verified_reader_keeps_the_original_checkpoint_when_more_records_arrive() {
    let limits = CaptureLimits::default();
    let mut writer = CaptureWriter::new(Vec::new(), limits).unwrap();
    let first = super::tests::body(1, vec![1; 1000]);
    writer.append(&first).unwrap();
    writer.checkpoint().unwrap();
    let mut reader =
        CaptureReader::open_verified(Cursor::new(writer.output.clone()), limits, None).unwrap();
    writer
        .append(&super::tests::body(2, vec![2; 1000]))
        .unwrap();
    writer.seal().unwrap();
    *reader.input.get_mut() = writer.into_inner().unwrap();
    assert_eq!(
        reader.records().collect::<Result<Vec<_>, _>>().unwrap(),
        [first]
    );
    assert!(!reader.sealed());
    assert!(
        CaptureReader::new(Cursor::new(reader.input.into_inner()), limits)
            .unwrap()
            .sealed()
    );
}

#[test]
fn stream_observed_count_bounds_payload_but_excludes_sse_syntax() {
    use transmog_core::stream::StreamMessage;
    let limits = CaptureLimits::default();
    for raw in [None, Some(String::new()), Some("data: test\n\n".to_owned())] {
        let mut message = StreamMessage::new("server", "event", b"test".as_slice().into());
        message.raw = raw;
        let record = |message| CaptureRecord {
            sequence: 1,
            exchange_id: 1,
            kind: CaptureRecordKind::StreamMessage(message),
        };
        let mut writer = CaptureWriter::new(Vec::new(), limits).unwrap();
        writer.small = None;
        writer.append(&record(message.clone())).unwrap();
        writer.entries[0].stored.payload["byteCount"] = 3.into();
        let mut reader =
            CaptureReader::new(Cursor::new(writer.into_inner().unwrap()), limits).unwrap();
        let frame = reader.read_next_indexed().unwrap().unwrap();
        let mut random = IndexedFrameReader::new(reader.input.clone(), limits).unwrap();
        assert!(
            random
                .read_at(frame.offset, frame.frame_bytes, &frame.codec, frame.index)
                .is_err()
        );
        assert!(
            CaptureReader::open_verified(Cursor::new(reader.input.into_inner()), limits, None)
                .is_err()
        );
        message.byte_count = 3;
        let mut writer = CaptureWriter::new(Vec::new(), limits).unwrap();
        assert!(writer.append(&record(message)).is_err());
    }
}

#[test]
fn indexed_frame_rejects_rewritten_metadata_at_the_same_location() {
    let limits = CaptureLimits::default();
    let mut original = CaptureWriter::new(Vec::new(), limits).unwrap();
    let mut changed = CaptureWriter::new(Vec::new(), limits).unwrap();
    // Model an in-place rewrite with a valid checksum under the same plaintext header.
    changed.bootstrap.clone_from(&original.bootstrap);
    changed.codec = original.codec.clone();
    changed.start = original.start;
    let make_frame = |writer: &mut CaptureWriter<Vec<u8>>, reason| {
        writer.append(&crate::loss_record(7, 1, 1, reason)).unwrap();
        writer.checkpoint().unwrap();
        let mut reader = CaptureReader::new(Cursor::new(&writer.output), limits).unwrap();
        reader.read_next_indexed().unwrap().unwrap()
    };
    let first = make_frame(&mut original, "A");
    let replacement = make_frame(&mut changed, "B");
    assert_eq!(first.offset, replacement.offset);
    assert_eq!(first.frame_bytes, replacement.frame_bytes);
    assert_ne!(first.record, replacement.record);
    let mut cursor = IndexedFrameReader::new(Cursor::new(changed.output), limits).unwrap();
    assert!(matches!(
        cursor.read_pinned(&first.codec),
        Err(CaptureError::AuthenticationFailed)
    ));
}

#[test]
fn indexed_reads_only_measure_the_source_for_finite_file_limits() {
    struct CountEndSeeks(Cursor<Vec<u8>>, usize);
    impl Seek for CountEndSeeks {
        fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
            self.1 += usize::from(matches!(from, SeekFrom::End(_)));
            self.0.seek(from)
        }
    }
    impl Read for CountEndSeeks {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.0.read(buffer)
        }
    }
    let mut limits = CaptureLimits::default();
    let record = super::tests::body(1, vec![9; 2048]);
    let mut writer = CaptureWriter::new(Vec::new(), limits).unwrap();
    writer.append(&record).unwrap();
    writer.seal().unwrap();
    let bytes = writer.into_inner().unwrap();
    let mut reader = CaptureReader::new(Cursor::new(&bytes), limits).unwrap();
    let frame = reader.read_next_indexed().unwrap().unwrap();
    let unpinned = reader.codec();
    limits.max_file_bytes = bytes.len() as u64 - 1;
    let mut file = CountEndSeeks(Cursor::new(bytes), 0);
    for policy in [CaptureLimits::format_maximum(), limits] {
        let mut cursor = IndexedFrameReader::new(&mut file, policy).unwrap();
        assert!(matches!(
            cursor.read_pinned(&unpinned),
            Err(CaptureError::InvalidMagic)
        ));
        let result = cursor.read_pinned(&frame.codec);
        if policy.max_file_bytes == u64::MAX {
            assert_eq!(result.unwrap(), record);
            assert_eq!(file.1, 0);
        } else {
            assert!(matches!(result, Err(CaptureError::QuotaExceeded)));
            assert_eq!(file.1, 1);
        }
    }
}

#[test]
fn body_cursor_reuses_one_leaf_but_checks_every_piece() {
    let limits = CaptureLimits::default();
    let mut writer = CaptureWriter::new(Vec::new(), limits).unwrap();
    let record = super::tests::body(1, super::tests::binary()[..2048].to_vec());
    for _ in 0..64 {
        writer.append(&record).unwrap();
    }
    writer.checkpoint().unwrap();
    writer.seal().unwrap();
    let bytes = writer.into_inner().unwrap();
    let mut reader = CaptureReader::new(Cursor::new(&bytes), limits).unwrap();
    let first = reader.read_next_indexed().unwrap().unwrap();
    let second = reader.read_next_indexed().unwrap().unwrap();
    let mut cursor = IndexedFrameReader::new(
        super::tests::Counted {
            cursor: Cursor::new(bytes.clone()),
            read: 0,
        },
        limits,
    )
    .unwrap();
    let read = |cursor: &mut IndexedFrameReader<super::tests::Counted>, frame: &CaptureFrame| {
        cursor.read_at(frame.offset, frame.frame_bytes, &frame.codec, frame.index)
    };
    read(&mut cursor, &first).unwrap();
    cursor.input.read = 0;
    read(&mut cursor, &second).unwrap();
    assert_eq!(cursor.input.read, BLOCK_BYTES);
    assert!(
        cursor
            .read_at(first.offset, first.frame_bytes, &first.codec, second.index)
            .is_err()
    );
    let page = first.codec.record.as_ref().unwrap().page.node.offset;
    cursor.input.cursor.get_mut()[usize::try_from(page).unwrap()] ^= 1;
    // An independent index walk cannot hit a page by numeric offset alone.
    let mut other = CaptureReader::new(Cursor::new(&bytes), limits).unwrap();
    assert!(read(&mut cursor, &other.read_next_indexed().unwrap().unwrap()).is_err());
    cursor.input.cursor.get_mut()[usize::try_from(page).unwrap()] ^= 1;
    read(&mut cursor, &first).unwrap();
    cursor.input.cursor.get_mut()[usize::try_from(second.offset).unwrap() + 10] ^= 1;
    assert!(read(&mut cursor, &second).is_err());
}

#[test]
fn jsonl_never_retries_a_failed_write_during_cleanup() {
    #[derive(Default)]
    struct FailOnce {
        attempts: usize,
        accepted: usize,
    }
    impl Write for FailOnce {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.attempts += 1;
            if self.attempts == 1 {
                return Err(io::Error::other("output unavailable"));
            }
            self.accepted += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    for length in [1, BODY_CHUNK_BYTES] {
        let mut exporter = crate::JsonLinesExporter::new(FailOnce::default());
        let record = super::tests::body(1, vec![255; length]);
        assert!(matches!(
            exporter.export_records([Ok(record)]),
            Err(CaptureError::Io(_))
        ));
        let destination = exporter.into_inner();
        assert_eq!(destination.attempts, 1);
        assert_eq!(destination.accepted, 0);
    }
}

#[test]
fn jsonl_discards_unpublished_lines_on_a_source_error() {
    let mut exporter = crate::JsonLinesExporter::new(Vec::new());
    let record = super::tests::body(1, vec![1]);
    let result = exporter.export_records([Ok(record), Err(CaptureError::AuthenticationFailed)]);
    assert!(matches!(result, Err(CaptureError::AuthenticationFailed)));
    assert_eq!(exporter.into_inner(), b"");
}

#[test]
fn jsonl_preserves_output_errors_during_serialization_and_flush() {
    for length in [1, BODY_CHUNK_BYTES] {
        let record = super::tests::body(1, vec![255; length]);
        let mut capacity = [0; 16];
        let mut exporter = crate::JsonLinesExporter::new(&mut capacity[..]);
        let result = exporter.export_records([Ok(record)]);
        assert!(matches!(result, Err(CaptureError::Io(e)) if e.kind() == io::ErrorKind::WriteZero));
    }
}

#[test]
fn large_native_headers_are_compact_but_json_lines_keeps_byte_arrays() {
    let headers = vec![
        crate::CapturedHeader {
            name: b"X-Test".to_vec(),
            value: Some((0..=255).cycle().take(64 * 1024).collect()),
            original_value_bytes: Some(64 * 1024),
        },
        crate::CapturedHeader {
            name: b"X-Test".to_vec(),
            value: Some(Vec::new()),
            original_value_bytes: None,
        },
        crate::CapturedHeader {
            name: b"Authorization".to_vec(),
            value: None,
            original_value_bytes: Some(42),
        },
    ];
    let record = CaptureRecord {
        sequence: 1,
        exchange_id: 1,
        kind: CaptureRecordKind::RequestHead {
            boundary: transmog_core::observe::ExchangeBoundary::ClientRequest,
            method: "GET".into(),
            target: "/path".into(),
            headers: headers.clone(),
        },
    };
    let stored = store(&record).unwrap();
    assert!(stored.payload["headers"]["base64"].is_array());
    assert_eq!(crate::load(stored).unwrap(), record);

    let mut json = Vec::new();
    crate::JsonLinesExporter::new(&mut json)
        .export_records([Ok(&record)])
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&json).unwrap();
    assert_eq!(
        value["payload"]["headers"],
        serde_json::to_value(headers).unwrap()
    );
}

#[test]
fn streamed_json_preserves_the_record_schema_and_reports_bytes() {
    let mut message =
        transmog_core::stream::StreamMessage::new("server", "event", b"test".as_slice().into());
    message.raw = Some(String::new());
    let records = [
        super::tests::body(1, vec![0, 128, 255]),
        CaptureRecord {
            sequence: 2,
            exchange_id: 1,
            kind: CaptureRecordKind::StreamMessage(message),
        },
        CaptureRecord {
            sequence: 3,
            exchange_id: 1,
            kind: CaptureRecordKind::Unknown {
                kind: "extension".into(),
                payload: serde_json::json!({"nested": [{"key": [1, 2, 3]}]}),
            },
        },
    ];
    let mut exporter = crate::JsonLinesExporter::new(Vec::new());
    let report = exporter.export_records(records.iter().map(Ok)).unwrap();
    let bytes = exporter.into_inner();
    assert_eq!(report.bytes, bytes.len() as u64);
    assert_eq!(report.records, records.len());
    let lines = std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .collect::<Vec<_>>();
    assert_eq!(lines.len(), records.len());
    for (line, record) in lines.iter().zip(&records) {
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(line).unwrap(),
            serde_json::to_value(store(record).unwrap()).unwrap(),
        );
    }
}

#[test]
fn impossible_counts_are_rejected_before_splitting_and_on_indexed_read() {
    for length in [2, BODY_CHUNK_BYTES + 1] {
        let mut record = super::tests::body(1, vec![0; length]);
        if let CaptureRecordKind::BodySegment { byte_count, .. } = &mut record.kind {
            *byte_count = 1;
        }
        let mut writer = CaptureWriter::new(Vec::new(), CaptureLimits::default()).unwrap();
        assert!(writer.append(&record).is_err());
        assert_eq!(writer.records, 0);
    }
    let bytes = reference_fixture(|entry, _| entry.stored.payload["byte_count"] = 1.into());
    let mut reader = CaptureReader::new(Cursor::new(bytes), CaptureLimits::default()).unwrap();
    assert!(reader.read_next_indexed().is_err());
}

#[test]
fn extensions_cannot_be_reinterpreted_as_builtin_records() {
    for name in ["request-head", "completed", "stream-message"] {
        let mut writer = CaptureWriter::new(Vec::new(), CaptureLimits::default()).unwrap();
        assert!(
            writer
                .append(&CaptureRecord {
                    sequence: 1,
                    exchange_id: 1,
                    kind: CaptureRecordKind::Unknown {
                        kind: name.into(),
                        payload: serde_json::json!({"test":true})
                    },
                })
                .is_err()
        );
    }
}

#[test]
fn stream_scan_crosses_block_boundaries_and_propagates_authentication_failures() {
    use transmog_core::stream::StreamMessage;
    let limits = CaptureLimits::default();
    for room in [1, packed::OBJECT_HEADER + 2, packed::OBJECT_HEADER + 4 + 3] {
        for length in [32, 512 * 1024] {
            let mut writer = CaptureWriter::new(Vec::new(), limits).unwrap();
            writer.small = None;
            writer.append_data(&vec![0; PAYLOAD - room]).unwrap();
            let mut message = StreamMessage::new("server", "event", vec![0xff; length].into());
            message.raw = Some("event: 記録🙂\n".repeat(5000));
            writer
                .append(&CaptureRecord {
                    sequence: 1,
                    exchange_id: 1,
                    kind: CaptureRecordKind::StreamMessage(message),
                })
                .unwrap();
            let second_block =
                usize::try_from(writer.codec.container_start()).unwrap() + BLOCK_BYTES;
            writer.seal().unwrap();
            let mut bytes = writer.into_inner().unwrap();
            let mut reader = CaptureReader::new(Cursor::new(&bytes), limits).unwrap();
            assert_eq!(reader.scan(false).unwrap().records, 2);
            bytes[second_block + 5] ^= 1;
            let mut reader = CaptureReader::new(Cursor::new(&bytes), limits).unwrap();
            assert!(matches!(
                reader.scan(false),
                Err(CaptureError::AuthenticationFailed)
            ));
        }
    }
}

#[test]
fn stream_scan_materialization_and_circular_copy_reject_the_same_invalid_content() {
    let limits = CaptureLimits::default();
    for content in [
        vec![0, 0, 0],
        vec![1, 0, 0, 0],
        vec![1, 0, 0, 0, 1],
        vec![0, 0, 0, 0, 0xff],
    ] {
        let mut writer = CaptureWriter::new(Vec::new(), limits).unwrap();
        writer.small = None;
        writer
            .append(&super::tests::body(1, content.clone()))
            .unwrap();
        // Keep the valid packed object and digest, but interpret its bytes as a stream.
        let stored = &mut writer.entries[0].stored;
        let index = stored.body_index;
        *stored = store(&CaptureRecord {
            sequence: 1,
            exchange_id: 1,
            kind: CaptureRecordKind::StreamMessage(transmog_core::stream::StreamMessage::new(
                "server",
                "event",
                Vec::new().into(),
            )),
        })
        .unwrap();
        stored.body_index = index;
        for codec in [0, 1] {
            let chunk = CompressedChunk {
                codec,
                expanded: content.len(),
                bytes: if codec == 0 {
                    content.clone()
                } else {
                    zstd::bulk::compress(&content, 1).unwrap()
                },
            };
            let mut target = CaptureWriter::new(Vec::new(), limits).unwrap();
            assert!(target.append_compressed(stored.clone(), chunk).is_err());
            assert!(target.seal().is_err());
        }
        let file = writer.into_inner().unwrap();
        let open = || CaptureReader::new(Cursor::new(&file), limits).unwrap();
        assert!(open().read_next().is_err());
        assert!(open().scan(false).is_err());
        if content.len() < 4 {
            assert!(open().read_next_indexed().is_err());
        }
    }
}

#[test]
fn stream_content_distinguishes_absent_empty_and_nonempty_raw_text() {
    use transmog_core::stream::StreamMessage;
    for raw in [
        None,
        Some(String::new()),
        Some("é".into()),
        Some("data: test\n".into()),
    ] {
        let mut message = StreamMessage::new("server", "event", b"test".as_slice().into());
        message.raw = raw;
        let record = CaptureRecord {
            sequence: 1,
            exchange_id: 1,
            kind: CaptureRecordKind::StreamMessage(message),
        };
        let mut writer = CaptureWriter::new(Vec::new(), CaptureLimits::default()).unwrap();
        writer.append(&record).unwrap();
        writer.seal().unwrap();
        let mut reader = CaptureReader::open_verified(
            Cursor::new(writer.into_inner().unwrap()),
            CaptureLimits::default(),
            None,
        )
        .unwrap();
        assert_eq!(reader.read_next().unwrap().unwrap().record, record);
    }
}

#[test]
fn hostile_branch_level_returns_an_error_without_panicking() {
    for password in [None, Some(CapturePassword::new("malformed branch".into()))] {
        let options = CaptureEncoding {
            password: password.clone(),
        };
        let mut writer =
            CaptureWriter::with_encoding(Vec::new(), CaptureLimits::default(), &options).unwrap();
        writer.small = None;
        let mut child = writer.object(LEAF, b"[]", 0, 1, 0).unwrap();
        child.level = 255;
        let root = writer
            .object(BRANCH, &serde_json::to_vec(&vec![child]).unwrap(), 0, 1, 1)
            .unwrap();
        writer.levels = vec![vec![root]];
        writer.records = 1;
        let bytes = writer.into_inner().unwrap();
        let mut reader = CaptureReader::with_password(
            Cursor::new(bytes),
            CaptureLimits::default(),
            password.as_ref(),
        )
        .unwrap();
        assert!(reader.read_next_indexed().is_err());
    }
}
#[test]
fn sealed_footer_cannot_omit_the_seal_record() {
    for password in [None, Some(CapturePassword::new("missing seal".into()))] {
        let mut writer = CaptureWriter::with_encoding(
            Vec::new(),
            CaptureLimits::default(),
            &CaptureEncoding {
                password: password.clone(),
            },
        )
        .unwrap();
        writer.small = None;
        writer.commit(true).unwrap();
        writer.sealed = true;
        assert!(
            CaptureReader::with_password(
                Cursor::new(writer.into_inner().unwrap()),
                CaptureLimits::default(),
                password.as_ref()
            )
            .is_err()
        );
    }
}
#[test]
fn unsealed_empty_checkpoint_remains_valid() {
    let writer = CaptureWriter::new(Vec::new(), CaptureLimits::default()).unwrap();
    let mut reader = CaptureReader::new(
        Cursor::new(writer.into_inner().unwrap()),
        CaptureLimits::default(),
    )
    .unwrap();
    assert!(!reader.sealed());
    assert!(reader.read_next().unwrap().is_none());
}
fn reference_fixture(change: impl FnOnce(&mut Entry, u64)) -> Vec<u8> {
    let mut writer = CaptureWriter::new(Vec::new(), CaptureLimits::default()).unwrap();
    writer.small = None;
    writer
        .append(&super::tests::body(1, vec![42; 1000]))
        .unwrap();
    change(&mut writer.entries[0], writer.start);
    writer.into_inner().unwrap()
}
#[test]
fn index_rejects_impossible_data_references_without_reading_bodies() {
    for scenario in 0..9 {
        let bytes = reference_fixture(|entry, start| match scenario {
            0 => entry.body.as_mut().unwrap().offset = start,
            1 => entry.body.as_mut().unwrap().offset = start + BLOCK_PLAIN as u64,
            2 => entry.body.as_mut().unwrap().offset = start + BLOCK_BYTES as u64 + 5,
            3 => entry.stored.body_index.as_mut().unwrap().frame_bytes = 0,
            4 => entry.stored.body_index.as_mut().unwrap().frame_bytes = PAYLOAD as u64 + 1,
            5 => entry.body = None,
            6 => {
                entry.body.as_mut().unwrap().dictionary = Some(packed::BaseRef {
                    offset: start + 5,
                    descriptor: entry.stored.body_index.unwrap(),
                });
            }
            7 => entry.stored.body_index = None,
            _ => entry.body.as_mut().unwrap().offset = u64::MAX,
        });
        let mut reader = CaptureReader::new(Cursor::new(bytes), CaptureLimits::default()).unwrap();
        assert!(
            reader.read_next_indexed().is_err(),
            "accepted impossible reference {scenario}"
        );
    }
}
#[test]
fn caller_supplied_seals_cannot_create_an_unreadable_capture() {
    let mut writer = CaptureWriter::new(Vec::new(), CaptureLimits::default()).unwrap();
    assert!(
        writer
            .append(&CaptureRecord {
                sequence: 0,
                exchange_id: 0,
                kind: CaptureRecordKind::Seal { record_count: 0 },
            })
            .is_err()
    );
}

#[test]
fn leaf_count_is_bounded_before_page_deserialization() {
    let mut writer = CaptureWriter::new(Vec::new(), CaptureLimits::default()).unwrap();
    writer.small = None;
    let count = metadata::LEAF_ENTRIES as u64 + 1;
    let leaf = writer.object(LEAF, b"[]", 0, count, 0).unwrap();
    writer.levels = vec![vec![leaf]];
    writer.records = count;
    assert!(
        CaptureReader::new(
            Cursor::new(writer.into_inner().unwrap()),
            CaptureLimits::default()
        )
        .is_err()
    );
}

#[test]
fn oversized_later_payload_does_not_prevent_random_access_to_bounded_record() {
    let mut writer = CaptureWriter::new(Vec::new(), CaptureLimits::default()).unwrap();
    writer.small = None;
    let oversized = format!("{}null{}", "[".repeat(256), "]".repeat(256));
    let page = format!(
        r#"[{{"index":0,"stored":{{"revision":1,"sequence":0,"exchange_id":1,"kind":"completed","payload":null}}}},{{"index":1,"stored":{oversized}}}]"#
    );
    let leaf = writer.object(LEAF, page.as_bytes(), 0, 2, 0).unwrap();
    writer.levels = vec![vec![leaf]];
    writer.records = 2;
    let bytes = writer.into_inner().unwrap();
    let limits = CaptureLimits {
        max_record_bytes: 128,
        ..CaptureLimits::default()
    };
    let mut reader = CaptureReader::new(Cursor::new(&bytes), limits).unwrap();
    let first = reader.read_next_indexed().unwrap().unwrap();
    let mut cursor = Cursor::new(&bytes);
    cursor.set_position(first.offset);
    let random =
        read_indexed_frame_with_codec(cursor, first.frame_bytes, limits, &first.codec, first.index)
            .unwrap();
    assert_eq!(first.record, random);
    assert!(matches!(
        reader.read_next_indexed(),
        Err(CaptureError::RecordTooLarge { .. })
    ));
    let mut cursor = Cursor::new(&bytes);
    cursor.set_position(first.offset);
    assert!(matches!(
        read_indexed_frame_with_codec(
            cursor,
            first.frame_bytes,
            CaptureLimits {
                max_file_bytes: bytes.len() as u64 - 1,
                ..limits
            },
            &first.codec,
            first.index
        ),
        Err(CaptureError::QuotaExceeded)
    ));
}

#[test]
fn writer_rejects_metadata_that_exceeds_reader_allocation_budget() {
    let limits = CaptureLimits {
        max_record_bytes: 128 * 1024,
        ..CaptureLimits::default()
    };
    let mut writer = CaptureWriter::new(Vec::new(), limits).unwrap();
    let payload = serde_json::from_str(&format!("[{}null]", r#"{"a":0},"#.repeat(2048))).unwrap();
    let record = CaptureRecord {
        sequence: 0,
        exchange_id: 0,
        kind: CaptureRecordKind::Unknown {
            kind: "extension".into(),
            payload,
        },
    };
    assert!(matches!(
        writer.append(&record),
        Err(CaptureError::QuotaExceeded)
    ));
    let mut ring =
        crate::CircularCapture::new(None, None, CaptureEncoding::default(), limits).unwrap();
    let retained = crate::loss_record(0, 1, 1, "before oversized metadata");
    ring.append(&retained).unwrap();
    assert!(matches!(
        ring.append(&record),
        Err(CaptureError::QuotaExceeded)
    ));
    let mut output = Vec::new();
    ring.write(&mut output).unwrap();
    let saved = crate::recover(Cursor::new(output), limits).unwrap();
    assert_eq!(saved.records[0], retained);
    assert!(saved.sealed);
}
