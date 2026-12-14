//! Header byte encodings shared by native and Extended SAZ evidence.
use boring::base64::{decode_block, encode_block};
use serde::{Deserialize, Serialize};

use crate::{CaptureError, CapturedHeader};

/// A serialized header list using either byte arrays or compact Base64 strings.
#[derive(Deserialize, Serialize)]
#[serde(transparent)]
pub struct SavedHeaderFields(HeaderList);

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum HeaderList {
    Ordinary(Vec<CapturedHeader>),
    Compact(EncodedHeaderList),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct EncodedHeaderList {
    base64: Vec<EncodedHeader>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EncodedHeader {
    name: String,
    value: Option<String>,
    original_value_bytes: Option<usize>,
}

impl SavedHeaderFields {
    /// Encodes the retained fields without changing their order or redaction evidence.
    ///
    /// # Errors
    /// Returns a size error if a header exceeds the encoding limit.
    pub fn compact(fields: &[CapturedHeader], limit: usize) -> Result<Self, CaptureError> {
        let encode = |bytes: &[u8]| {
            if bytes.len() > limit {
                return Err(CaptureError::RecordTooLarge {
                    actual: bytes.len(),
                    limit,
                });
            }
            Ok(encode_block(bytes))
        };
        let base64 = fields
            .iter()
            .map(|field| {
                Ok(EncodedHeader {
                    name: encode(&field.name)?,
                    value: field.value.as_deref().map(encode).transpose()?,
                    original_value_bytes: field.original_value_bytes,
                })
            })
            .collect::<Result<_, CaptureError>>()?;
        Ok(Self(HeaderList::Compact(EncodedHeaderList { base64 })))
    }

    /// Restores the original byte arrays, including redacted field lengths.
    ///
    /// # Errors
    /// Returns a size or encoding error for invalid compact data.
    pub fn into_decoded(self, limit: usize) -> Result<Vec<CapturedHeader>, CaptureError> {
        let decode = |text: &str| {
            if text.len() > limit {
                return Err(CaptureError::RecordTooLarge {
                    actual: text.len(),
                    limit,
                });
            }
            decode_block(text)
                .map_err(|_| CaptureError::MalformedRecord("invalid base64 in saved headers"))
        };
        match self.0 {
            HeaderList::Ordinary(fields) => Ok(fields),
            HeaderList::Compact(EncodedHeaderList { base64 }) => base64
                .into_iter()
                .map(|field| {
                    Ok(CapturedHeader {
                        name: decode(&field.name)?,
                        value: field.value.as_deref().map(decode).transpose()?,
                        original_value_bytes: field.original_value_bytes,
                    })
                })
                .collect(),
        }
    }
}

/// Avoid constructing a JSON number for every byte of a large header.
/// For lists dominated by many short fields, the Base64 field wrappers
/// can cost more than the ordinary representation. Keep those as arrays.
pub(crate) fn native_fields(
    fields: &[CapturedHeader],
) -> Result<impl Serialize + '_, CaptureError> {
    #[derive(Serialize)]
    #[serde(untagged)]
    enum Fields<'a> {
        Ordinary(&'a [CapturedHeader]),
        Compact(SavedHeaderFields),
    }
    let bytes = fields.iter().fold(0_usize, |total, field| {
        total
            .saturating_add(field.name.len())
            .saturating_add(field.value.as_ref().map_or(0, Vec::len))
    });
    if bytes >= 64 * 1024 && bytes >= fields.len().saturating_mul(64) {
        Ok(Fields::Compact(SavedHeaderFields::compact(
            fields,
            u32::MAX as usize,
        )?))
    } else {
        Ok(Fields::Ordinary(fields))
    }
}
