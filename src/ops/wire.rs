//! The wire encoding of an op batch.
//!
//! A batch is one JSON object, `{"format":3,"doc":"schematic","ops":[...]}`.
//! `format` is [`FORMAT_VERSION`]. **Any** change to what an op can carry
//! bumps it: a new key kind, register or field, including a new field in a
//! core or pcb-contract model type an op embeds (serde would otherwise drop
//! the field silently on an older reader). The golden tests in
//! `tests/wire_golden.rs` fail on such a change so it cannot go unnoticed.
//! A reader refuses a newer format with [`DecodeError::UpgradeRequired`],
//! which the server turns into `Reject{UpgradeRequired}` (model §3.7 step 2)
//! rather than dropping the stream, and an older one with
//! [`DecodeError::WriterOutdated`]: until a format migration exists, a batch
//! is read only by the format that wrote it.

use crate::ops::op::{DocKind, Document, Op};
use serde::{Deserialize, Serialize};

/// The op format this build reads and writes.
/// 3: the PCB board carries its fabricator profile and team state (schema 12); BOM lines carry the accepted variant offer and the BOM its auto-add mode.
pub const FORMAT_VERSION: u32 = 3;

#[derive(Serialize)]
#[serde(bound = "")]
struct BatchOut<'a, D: Document> {
    format: u32,
    doc: DocKind,
    ops: &'a [Op<D>],
}

#[derive(Deserialize)]
#[serde(bound = "", deny_unknown_fields)]
struct BatchIn<D: Document> {
    format: u32,
    doc: DocKind,
    ops: Vec<Op<D>>,
}

/// Just enough of a batch to classify one this build cannot read.
#[derive(Deserialize)]
struct Header {
    format: u32,
    doc: Option<serde_json::Value>,
}

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("op format {format} is newer than this build reads ({FORMAT_VERSION})")]
    UpgradeRequired { format: u32 },
    /// Written by an older build. Refused rather than read: an older writer
    /// cannot carry fields added since, and would erase them.
    #[error("op format {format} is older than this build reads ({FORMAT_VERSION})")]
    WriterOutdated { format: u32 },
    #[error("ops for a {found:?} document, expected {expected:?}")]
    WrongDocument { expected: DocKind, found: DocKind },
    #[error("malformed op batch: {0}")]
    Malformed(#[from] serde_json::Error),
}

/// Encode a batch. Fails only on a value JSON cannot carry exactly (a
/// non-finite number), which no replica could decode.
pub fn encode<D: Document>(ops: &[Op<D>]) -> Result<Vec<u8>, EncodeError> {
    Ok(serde_json::to_vec(&BatchOut {
        format: FORMAT_VERSION,
        doc: D::KIND,
        ops,
    })?)
}

/// The ops' encoded size, counted without building the encoding.
pub fn encoded_len<D: Document>(ops: &[Op<D>]) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    // Only a non-finite number fails to encode; it still takes space.
    let _ = ops.serialize(&mut serde_json::Serializer::new(&mut count));
    count.0
}

#[derive(Debug, thiserror::Error)]
#[error("op batch cannot be encoded: {0}")]
pub struct EncodeError(#[from] serde_json::Error);

pub fn decode<D: Document>(bytes: &[u8]) -> Result<Vec<Op<D>>, DecodeError> {
    match serde_json::from_slice::<BatchIn<D>>(bytes) {
        Ok(batch) if batch.format > FORMAT_VERSION => Err(DecodeError::UpgradeRequired {
            format: batch.format,
        }),
        Ok(batch) if batch.format < FORMAT_VERSION => Err(DecodeError::WriterOutdated {
            format: batch.format,
        }),
        Ok(batch) if batch.doc != D::KIND => Err(DecodeError::WrongDocument {
            expected: D::KIND,
            found: batch.doc,
        }),
        Ok(batch) => Ok(batch.ops),
        // Only the failure path parses twice: a newer writer's ops may not
        // parse at all, and its format number is what says so.
        Err(error) => match serde_json::from_slice::<Header>(bytes) {
            Ok(header) if header.format > FORMAT_VERSION => Err(DecodeError::UpgradeRequired {
                format: header.format,
            }),
            Ok(header) if header.format < FORMAT_VERSION => Err(DecodeError::WriterOutdated {
                format: header.format,
            }),
            Ok(Header { doc: Some(doc), .. }) => match serde_json::from_value::<DocKind>(doc) {
                Ok(found) if found != D::KIND => Err(DecodeError::WrongDocument {
                    expected: D::KIND,
                    found,
                }),
                _ => Err(DecodeError::Malformed(error)),
            },
            _ => Err(DecodeError::Malformed(error)),
        },
    }
}
