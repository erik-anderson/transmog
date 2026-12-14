//! Packed authenticated objects and bounded, single-hop body sharing.
use super::{
    BODY_CHUNK_BYTES, CaptureError, CompressedChunk, DATA, Deserialize, Digest, FrameCodec,
    HashMap, IndexedPage, Read, Seek, Serialize, Sha256, StoredBodyIndex, VecDeque, block,
};
use std::{
    io::{self, BufRead},
    sync::Arc,
};

pub(super) const OBJECT_HEADER: usize = 10;
const SHARED_CHUNKS: usize = 65_536;
const DICTIONARY_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BaseRef {
    pub offset: u64,
    pub descriptor: StoredBodyIndex,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BodyRef {
    pub offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dictionary: Option<BaseRef>,
}

#[derive(Clone)]
pub(crate) struct RecordLocation {
    pub(super) page: Arc<IndexedPage>,
    pub(super) index: u64,
    pub(super) offset: u64,
    pub(super) frame_bytes: u64,
}

#[derive(Clone)]
pub(super) struct Dictionary {
    pub reference: BaseRef,
    pub bytes: Arc<[u8]>,
    pub upstream: bool,
}
pub(super) type PairKey = (u128, bool, u64);

#[derive(Default)]
pub(super) struct BodySharing {
    chunks: HashMap<PairKey, (StoredBodyIndex, BodyRef, bool)>,
    chunk_order: VecDeque<PairKey>,
    dictionaries: HashMap<PairKey, Dictionary>,
    dictionary_order: VecDeque<PairKey>,
    dictionary_bytes: usize,
}
impl BodySharing {
    pub fn shared(
        &self,
        descriptor: &StoredBodyIndex,
        pair: Option<(PairKey, bool)>,
    ) -> Option<(StoredBodyIndex, BodyRef)> {
        let (key, upstream) = pair?;
        self.chunks
            .get(&key)
            .and_then(|(saved, reference, saved_upstream)| {
                (saved.bytes == descriptor.bytes
                    && saved.digest == descriptor.digest
                    && *saved_upstream != upstream)
                    .then(|| (*saved, reference.clone()))
            })
    }
    pub fn dictionary(&self, key: PairKey, upstream: bool) -> Option<Dictionary> {
        self.dictionaries
            .get(&key)
            .filter(|base| base.upstream != upstream)
            .cloned()
    }
    pub fn insert(
        &mut self,
        descriptor: StoredBodyIndex,
        reference: &BodyRef,
        pair: Option<(PairKey, bool)>,
        raw: &[u8],
    ) {
        let Some((key, upstream)) = pair else { return };
        if !self.chunks.contains_key(&key) {
            while self.chunks.len() >= SHARED_CHUNKS {
                if let Some(digest) = self.chunk_order.pop_front() {
                    self.chunks.remove(&digest);
                }
            }
            self.chunk_order.push_back(key);
            self.chunks
                .insert(key, (descriptor, reference.clone(), upstream));
        }
        // Dictionary-compressed chunks never become dictionaries: decoding has
        // exactly one dependency, even across arbitrarily many checkpoints.
        if reference.dictionary.is_some()
            || raw.len() < 1024
            || self.dictionaries.contains_key(&key)
        {
            return;
        }
        let charge = raw.len().saturating_add(256);
        while self.dictionary_bytes.saturating_add(charge) > DICTIONARY_BYTES {
            let Some(old) = self.dictionary_order.pop_front() else {
                return;
            };
            if let Some(old) = self.dictionaries.remove(&old) {
                self.dictionary_bytes -= old.bytes.len() + 256;
            }
        }
        self.dictionary_order.push_back(key);
        self.dictionary_bytes += charge;
        self.dictionaries.insert(
            key,
            Dictionary {
                reference: BaseRef {
                    offset: reference.offset,
                    descriptor,
                },
                bytes: raw.into(),
                upstream,
            },
        );
    }
}

pub(super) fn object_header(
    kind: u8,
    chunk: &CompressedChunk,
) -> Result<[u8; OBJECT_HEADER], CaptureError> {
    let mut bytes = [0; OBJECT_HEADER];
    bytes[..2].copy_from_slice(&[kind, chunk.codec]);
    bytes[2..6].copy_from_slice(
        &u32::try_from(chunk.expanded)
            .map_err(|_| CaptureError::QuotaExceeded)?
            .to_le_bytes(),
    );
    bytes[6..].copy_from_slice(
        &u32::try_from(chunk.bytes.len())
            .map_err(|_| CaptureError::QuotaExceeded)?
            .to_le_bytes(),
    );
    Ok(bytes)
}

pub(super) fn pack(kind: u8, chunk: &CompressedChunk) -> Result<Vec<u8>, CaptureError> {
    let mut bytes = Vec::with_capacity(OBJECT_HEADER + chunk.bytes.len());
    bytes.extend(object_header(kind, chunk)?);
    bytes.extend_from_slice(&chunk.bytes);
    Ok(bytes)
}

pub(super) fn span_end(codec: &FrameCodec, offset: u64, bytes: u64) -> Result<u64, CaptureError> {
    let relative = offset
        .checked_sub(codec.container_start())
        .ok_or(CaptureError::InvalidMagic)?;
    let stride = codec.block_bytes() as u64;
    let within = (relative % stride)
        .checked_sub(5)
        .ok_or(CaptureError::InvalidMagic)?;
    let payload = codec.payload() as u64;
    if within >= payload || bytes < OBJECT_HEADER as u64 {
        return Err(CaptureError::InvalidMagic);
    }
    let last = within
        .checked_add(bytes - 1)
        .ok_or(CaptureError::QuotaExceeded)?;
    (relative / stride)
        .checked_add(last / payload)
        .and_then(|block| block.checked_mul(stride))
        .and_then(|value| value.checked_add(codec.container_start()))
        .and_then(|value| value.checked_add(6 + last % payload))
        .ok_or(CaptureError::QuotaExceeded)
}

// One authenticated block at a time. Both materialization and verification
// must stop at the object's end, even when another object shares its block.
struct ObjectReader<'a, R> {
    input: &'a mut R,
    codec: &'a FrameCodec,
    ordinal: u64,
    within: usize,
    remaining: usize,
    data: Vec<u8>,
}

impl<'a, R: Read + Seek> ObjectReader<'a, R> {
    fn new(
        input: &'a mut R,
        codec: &'a FrameCodec,
        offset: u64,
        length: u64,
        maximum: usize,
    ) -> Result<Self, CaptureError> {
        span_end(codec, offset, length)?;
        let remaining = usize::try_from(length).map_err(|_| CaptureError::QuotaExceeded)?;
        if remaining > maximum.saturating_add(OBJECT_HEADER) {
            return Err(CaptureError::QuotaExceeded);
        }
        let relative = offset - codec.container_start();
        let stride = codec.block_bytes() as u64;
        Ok(Self {
            input,
            codec,
            remaining,
            ordinal: relative / stride,
            within: usize::try_from(relative % stride - 5)
                .map_err(|_| CaptureError::QuotaExceeded)?,
            data: Vec::new(),
        })
    }

    fn part(&mut self) -> Result<&[u8], CaptureError> {
        if self.remaining == 0 {
            return Ok(&[]);
        }
        if self.data.is_empty() {
            let (kind, data) = block(self.input, self.codec, self.ordinal)?;
            if kind != DATA
                || self.within >= data.len()
                || (self.remaining > data.len() - self.within && data.len() != self.codec.payload())
            {
                return Err(CaptureError::InvalidMagic);
            }
            self.data = data;
            self.ordinal = self
                .ordinal
                .checked_add(1)
                .ok_or(CaptureError::QuotaExceeded)?;
        }
        let rest = &self.data[self.within..];
        Ok(&rest[..self.remaining.min(rest.len())])
    }
}

impl<R: Read + Seek> BufRead for ObjectReader<'_, R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.part().map_err(io::Error::other)
    }

    fn consume(&mut self, amount: usize) {
        self.within += amount;
        self.remaining -= amount;
        if self.within == self.data.len() {
            self.data.clear();
            self.within = 0;
        }
    }
}

impl<R: Read + Seek> Read for ObjectReader<'_, R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        let n = self.fill_buf()?.read(output)?;
        self.consume(n);
        Ok(n)
    }
}

fn check_header(
    bytes: &[u8],
    length: usize,
    kind: u8,
    maximum: usize,
    expected_expanded: Option<usize>,
) -> Result<usize, CaptureError> {
    if bytes[0] != kind {
        return Err(CaptureError::InvalidMagic);
    }
    let expanded = u32::from_le_bytes(bytes[2..6].try_into().unwrap()) as usize;
    let encoded = u32::from_le_bytes(bytes[6..10].try_into().unwrap()) as usize;
    if expanded > maximum {
        return Err(CaptureError::QuotaExceeded);
    }
    if expected_expanded.is_some_and(|expected| expanded != expected)
        || encoded != length - OBJECT_HEADER
    {
        return Err(CaptureError::InvalidMagic);
    }
    Ok(expanded)
}

#[allow(clippy::too_many_arguments)] // Independent encoded bound, exact body length, and dictionary.
pub(super) fn read_object(
    input: &mut (impl Read + Seek),
    codec: &FrameCodec,
    offset: u64,
    length: u64,
    kind: u8,
    maximum: usize,
    expected_expanded: Option<usize>,
    dictionary: Option<&[u8]>,
) -> Result<Vec<u8>, CaptureError> {
    let mut reader = ObjectReader::new(input, codec, offset, length, maximum)?;
    let length = reader.remaining;
    // Grow only after blocks authenticate. A declared large object must not
    // reserve gigabytes before even its first block has been read.
    let mut bytes = Vec::with_capacity(length.min(codec.payload()));
    while bytes.len() < length {
        let part = reader.part()?;
        let take = part.len();
        if bytes.len() + take > bytes.capacity() {
            // Cap geometric growth at the object size. A final partial block
            // should not double the space retained by an incompressible body.
            let capacity = bytes.capacity().saturating_mul(2).min(length);
            bytes.reserve_exact(capacity - bytes.len());
        }
        bytes.extend_from_slice(part);
        reader.consume(take);
    }
    let expanded = check_header(&bytes, length, kind, maximum, expected_expanded)?;
    let decoded = match (bytes[1], dictionary) {
        (0, None) => {
            bytes.drain(..OBJECT_HEADER);
            bytes
        }
        (1, None) => decompress(&bytes[OBJECT_HEADER..], expanded, &[])?,
        (2, Some(dictionary)) => decompress(&bytes[OBJECT_HEADER..], expanded, dictionary)?,
        _ => return Err(CaptureError::InvalidMagic),
    };
    if decoded.len() != expanded {
        return Err(CaptureError::InvalidMagic);
    }
    Ok(decoded)
}

fn decompress(bytes: &[u8], expanded: usize, dictionary: &[u8]) -> Result<Vec<u8>, CaptureError> {
    let decoder = zstd::stream::read::Decoder::with_dictionary(bytes, dictionary)?;
    let mut output = Vec::new();
    let mut reader = decoder.take(expanded as u64 + 1);
    // Keep growth proportional to actual decoded content. Once half of a large
    // object exists, cap the next doubling at its length plus one overflow byte.
    if expanded > BODY_CHUNK_BYTES {
        let half = expanded / 2;
        reader.by_ref().take(half as u64).read_to_end(&mut output)?;
        if output.len() == half {
            output.reserve_exact(expanded - half + 1);
        }
    }
    reader.read_to_end(&mut output)?;
    Ok(output)
}

pub(super) fn validate_body(
    reference: &BodyRef,
    descriptor: StoredBodyIndex,
    codec: &FrameCodec,
    before: u64,
    maximum: usize,
) -> Result<(), CaptureError> {
    if descriptor.frame_bytes < OBJECT_HEADER as u64 {
        return Err(CaptureError::InvalidMagic);
    }
    descriptor.validate(maximum)?;
    if span_end(codec, reference.offset, descriptor.frame_bytes)? > before {
        return Err(CaptureError::InvalidMagic);
    }
    if let Some(base) = &reference.dictionary {
        base.descriptor.validate(maximum.min(BODY_CHUNK_BYTES))?;
        if base.descriptor.bytes == 0
            || span_end(codec, base.offset, base.descriptor.frame_bytes)? > reference.offset
        {
            return Err(CaptureError::InvalidMagic);
        }
    }
    Ok(())
}

pub(super) fn read_body(
    input: &mut (impl Read + Seek),
    codec: &FrameCodec,
    reference: &BodyRef,
    descriptor: StoredBodyIndex,
    before: u64,
    maximum: usize,
) -> Result<Vec<u8>, CaptureError> {
    validate_body(reference, descriptor, codec, before, maximum)?;
    let dictionary = reference
        .dictionary
        .as_ref()
        .map(|base| {
            let bytes = read_object(
                input,
                codec,
                base.offset,
                base.descriptor.frame_bytes,
                DATA,
                maximum.min(BODY_CHUNK_BYTES),
                Some(base.descriptor.bytes),
                None,
            )?;
            check_digest(&bytes, base.descriptor)?;
            Ok::<_, CaptureError>(bytes)
        })
        .transpose()?;
    let bytes = read_object(
        input,
        codec,
        reference.offset,
        descriptor.frame_bytes,
        DATA,
        maximum,
        Some(descriptor.bytes),
        dictionary.as_deref(),
    )?;
    check_digest(&bytes, descriptor)?;
    Ok(bytes)
}
pub(super) fn verified_http_chunk(
    chunk: &CompressedChunk,
    descriptor: StoredBodyIndex,
) -> Result<Option<Vec<u8>>, CaptureError> {
    if descriptor.bytes > BODY_CHUNK_BYTES || chunk.expanded != descriptor.bytes {
        return Err(CaptureError::InvalidMagic);
    }
    let raw = match chunk.codec {
        0 => None,
        1 => Some(zstd::bulk::decompress(&chunk.bytes, descriptor.bytes)?),
        _ => return Err(CaptureError::InvalidMagic),
    };
    check_digest(raw.as_deref().unwrap_or(&chunk.bytes), descriptor)?;
    Ok(raw)
}

pub(super) fn scan_stream(
    input: &mut (impl Read + Seek),
    codec: &FrameCodec,
    offset: u64,
    descriptor: StoredBodyIndex,
    observed: u64,
) -> Result<(), CaptureError> {
    let maximum = u32::MAX as usize;
    let mut object = ObjectReader::new(input, codec, offset, descriptor.frame_bytes, maximum)?;
    let length = object.remaining;
    let mut header = [0; OBJECT_HEADER];
    // Restore typed block failures carried through Read and the zstd decoder.
    let result = object
        .read_exact(&mut header)
        .map_err(CaptureError::Io)
        .and_then(|()| {
            check_header(&header, length, DATA, maximum, Some(descriptor.bytes))?;
            verify_stream(object, header[1], descriptor, observed)
        });
    match result {
        Err(CaptureError::Io(error)) => Err(error
            .downcast::<CaptureError>()
            .unwrap_or_else(CaptureError::Io)),
        other => other,
    }
}

// Both circular export and validation must verify the content layout as well
// as the digest, without retaining a potentially multi-gigabyte message.
pub(super) fn verify_stream(
    input: impl BufRead,
    encoding: u8,
    descriptor: StoredBodyIndex,
    observed: u64,
) -> Result<(), CaptureError> {
    match encoding {
        0 => verify_content(input, descriptor, observed),
        1 => verify_content(
            zstd::stream::read::Decoder::with_buffer(input)?,
            descriptor,
            observed,
        ),
        _ => Err(CaptureError::InvalidMagic),
    }
}

fn verify_content(
    input: impl Read,
    descriptor: StoredBodyIndex,
    observed: u64,
) -> Result<(), CaptureError> {
    let mut reader = input.take(descriptor.bytes as u64 + 1);
    let mut prefix = [0; 4];
    reader.read_exact(&mut prefix)?;
    let remaining = descriptor
        .bytes
        .checked_sub(4)
        .ok_or(CaptureError::InvalidMagic)?;
    let (text_start, _) = crate::stream_layout_from_prefix(prefix, remaining, observed)?;
    let mut digest = Sha256::new();
    digest.update(prefix);
    let mut buffer = [0; 8192];
    let mut total = 4;
    let mut carry = 0;
    loop {
        let n = reader.read(&mut buffer[carry..])?;
        if n == 0 {
            break;
        }
        let end = carry + n;
        digest.update(&buffer[carry..end]);
        // Skip arbitrary binary payload. Keep at most three bytes of an
        // incomplete UTF-8 character for the next read of the SSE field text.
        let start = text_start.saturating_sub(total).min(n);
        total = total.checked_add(n).ok_or(CaptureError::QuotaExceeded)?;
        carry = match std::str::from_utf8(&buffer[start..end]) {
            Ok(_) => 0,
            Err(error) if error.error_len().is_none() => {
                let incomplete = start + error.valid_up_to();
                buffer.copy_within(incomplete..end, 0);
                end - incomplete
            }
            Err(_) => return Err(CaptureError::InvalidMagic),
        };
    }
    if carry != 0 {
        return Err(CaptureError::InvalidMagic);
    }
    if total != descriptor.bytes || <[u8; 32]>::from(digest.finalize()) != descriptor.digest {
        return Err(CaptureError::AuthenticationFailed);
    }
    Ok(())
}

fn check_digest(bytes: &[u8], descriptor: StoredBodyIndex) -> Result<(), CaptureError> {
    if bytes.len() != descriptor.bytes
        || <[u8; 32]>::from(Sha256::digest(bytes)) != descriptor.digest
    {
        return Err(CaptureError::AuthenticationFailed);
    }
    Ok(())
}

#[cfg(test)]
mod allocation_tests {
    use super::*;

    #[test]
    fn stream_validation_handles_partial_characters_and_arbitrary_binary_payload() {
        struct ShortReads<'a>(&'a [u8], usize);
        impl Read for ShortReads<'_> {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                let size = output.len().min(self.1);
                self.0.read(&mut output[..size])
            }
        }
        let mut bytes = 1_u32.to_le_bytes().to_vec();
        bytes.push(0xff);
        bytes.extend_from_slice("aé中🙂".as_bytes());
        for width in 1..=bytes.len() {
            for removed in 0..4 {
                let content = &bytes[..bytes.len() - removed];
                let descriptor = StoredBodyIndex {
                    frame_bytes: 0,
                    bytes: content.len(),
                    digest: Sha256::digest(content).into(),
                };
                let result = verify_content(ShortReads(content, width), descriptor, 1);
                assert_eq!(result.is_ok(), removed == 0);
            }
        }
        // An invalid continuation in a later read cannot complete a prefix.
        *bytes.last_mut().unwrap() = b'x';
        let descriptor = StoredBodyIndex {
            frame_bytes: 0,
            bytes: bytes.len(),
            digest: Sha256::digest(&bytes).into(),
        };
        assert!(verify_stream(bytes.as_slice(), 0, descriptor, 1).is_err());
    }

    #[test]
    fn circular_stream_verifier_checks_the_digest_length_and_end_of_frame() {
        let mut original = vec![7; 4 * BODY_CHUNK_BYTES];
        original[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        let descriptor = StoredBodyIndex {
            frame_bytes: 0,
            bytes: original.len(),
            digest: Sha256::digest(&original).into(),
        };
        let mut compressed = zstd::bulk::compress(&original, 1).unwrap();
        let verify =
            |bytes: &[u8], descriptor| verify_stream(bytes, 1, descriptor, original.len() as u64);
        verify(&compressed, descriptor).unwrap();
        let changed = StoredBodyIndex {
            digest: [0; 32],
            ..descriptor
        };
        assert!(matches!(
            verify(&compressed, changed),
            Err(CaptureError::AuthenticationFailed)
        ));
        assert!(
            verify(
                &compressed,
                StoredBodyIndex {
                    bytes: 12,
                    ..descriptor
                }
            )
            .is_err()
        );
        compressed.pop();
        assert!(verify(&compressed, descriptor).is_err());
    }

    #[test]
    fn dictionary_rejects_unrecognized_body_descriptor_fields() {
        let reference = BaseRef {
            offset: 4096,
            descriptor: StoredBodyIndex {
                frame_bytes: 11,
                bytes: 1,
                digest: [7; 32],
            },
        };
        let mut value = serde_json::to_value(reference).unwrap();
        value["descriptor"]["extra"] = true.into();
        assert!(serde_json::from_value::<BaseRef>(value).is_err());
    }

    #[test]
    fn large_decoded_messages_do_not_retain_a_second_message_of_slack() {
        let original = vec![b'a'; 1024 * 1024 + 4];
        let encoded = zstd::bulk::compress(&original, 1).unwrap();
        let decoded = decompress(&encoded, original.len(), &[]).unwrap();
        assert_eq!(decoded, original);
        assert!(
            decoded.capacity() <= decoded.len() + 1,
            "capacity {}",
            decoded.capacity()
        );
    }

    #[test]
    fn output_grows_from_content_instead_of_the_size_declaration() {
        let encoded = zstd::bulk::compress(b"small", 1).unwrap();
        let decoded = decompress(&encoded, u32::MAX as usize, &[]).unwrap();
        assert_eq!(decoded, b"small");
        assert!(decoded.capacity() < 1024 * 1024);
        // Read at most one byte beyond the declaration, so the caller can reject
        // its length mismatch without materializing the entire oversized value.
        assert_eq!(decompress(&encoded, 1, &[]).unwrap().len(), 2);
        assert!(decompress(&encoded[..encoded.len() - 1], 5, &[]).is_err());
    }
}
