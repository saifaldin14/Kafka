//! The compression stage of building a batch. The codec is chosen here and nowhere else,
//! so adding one changes no caller.

use alluvium_types::CompressionType;
use bytes::BytesMut;

use crate::BuildError;

/// `batch`, which is a header and encoded records, with the records compressed. The
/// header's bytes are kept as they are, for the caller to fill. Without compression the
/// batch is returned untouched.
pub(crate) fn compress(codec: CompressionType, batch: BytesMut) -> Result<BytesMut, BuildError> {
    match codec {
        CompressionType::None => Ok(batch),
        CompressionType::Gzip
        | CompressionType::Snappy
        | CompressionType::Lz4
        | CompressionType::Zstd => Err(BuildError::UnsupportedCodec { codec }),
    }
}
