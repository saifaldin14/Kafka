//! zstd, through libzstd (ADR-0023), read as zstd-jni's `ZstdInputStream` reads it:
//! frames may follow one another, skippable frames are skipped, no input at all is no
//! data, and anything else after a frame is an error.

use alluvium_types::CompressionType;
use bytes::{Buf as _, BufMut as _, Bytes, BytesMut};
use zstd_safe::{CCtx, CParameter, DCtx, DParameter, InBuffer, OutBuffer, get_error_name};

use super::Failure;
use crate::BuildError;

/// Kafka's output buffer for zstd.
// Parity: clients/src/main/java/org/apache/kafka/common/compress/ZstdCompression.java@4.4.0 ZstdCompression.decompressionOutputSize
const CHUNK_SIZE: usize = 16 * 1024;

/// The largest window a frame may ask for, as a power of two: 128 MiB. It is libzstd's
/// default, which zstd-jni leaves alone, set here so that an upgrade can't raise it.
const MAX_WINDOW_LOG: u32 = 27;

// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/CompressionType.java@4.4.0 CompressionType.ZSTD
pub(super) const DEFAULT_LEVEL: i32 = 3;

/// Why zstd data could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ZstdError {
    /// The input ended inside a frame.
    #[error("Truncated source")]
    Truncated,
    /// libzstd's reason, such as an unknown frame, a corrupt block, a wrong checksum or a
    /// window that is too large.
    #[error("{reason}")]
    Library {
        /// The name libzstd gives the error.
        reason: &'static str,
    },
}

/// Decompresses into one buffer of [`CHUNK_SIZE`]. libzstd keeps the frame's window
/// besides, at most 128 MiB.
pub(super) struct Decoder {
    input: Bytes,
    context: DCtx<'static>,
    /// Between frames, where the input may end.
    is_between_frames: bool,
    buffer: Vec<u8>,
    filled: usize,
}

impl Decoder {
    pub(super) fn new(input: Bytes) -> Decoder {
        Decoder {
            input,
            context: DCtx::create(),
            is_between_frames: true,
            buffer: vec![0; CHUNK_SIZE],
            filled: 0,
        }
    }

    pub(super) fn chunk(&self) -> &[u8] {
        self.buffer.get(..self.filled).unwrap_or_default()
    }

    /// Decompresses the next chunk, which isn't empty; false at the end. `budget` is how
    /// much more the caller accepts: a frame that declares more data fails before any of
    /// it is decompressed.
    // Parity: com.github.luben:zstd-jni 1.5.7-17 ZstdInputStreamNoFinalizer.readInternal
    pub(super) fn advance(&mut self, budget: u64) -> Result<bool, Failure<ZstdError>> {
        self.filled = 0;
        let library = |code| ZstdError::Library {
            reason: get_error_name(code),
        };
        loop {
            if self.is_between_frames {
                if self.input.is_empty() {
                    return Ok(false);
                }
                self.context
                    .set_parameter(DParameter::WindowLogMax(MAX_WINDOW_LOG))
                    .map_err(library)?;
                // A malformed header is left for the decompressor to report.
                let declared = zstd_safe::get_frame_content_size(&self.input);
                if declared.is_ok_and(|size| size.is_some_and(|size| size > budget)) {
                    return Err(Failure::OverBudget);
                }
            }
            let mut out = OutBuffer::around(self.buffer.as_mut_slice());
            let mut input = InBuffer::around(&self.input);
            let hint = self
                .context
                .decompress_stream(&mut out, &mut input)
                .map_err(library)?;
            let read = input.pos();
            self.filled = out.pos();
            self.input.advance(read);
            self.is_between_frames = hint == 0;
            if self.filled > 0 {
                return Ok(true);
            }
            if read == 0 && !self.is_between_frames {
                return Err(ZstdError::Truncated.into());
            }
        }
    }
}

/// Appends `data` as one frame, which doesn't declare its content size, as zstd-jni
/// writes it.
// Parity: clients/src/main/java/org/apache/kafka/common/compress/ZstdCompression.java@4.4.0 ZstdCompression.wrapForOutput
pub(super) fn compress(level: i32, data: &[u8], out: &mut BytesMut) -> Result<(), BuildError> {
    let failed = |code| BuildError::CompressionFailed {
        codec: CompressionType::Zstd,
        reason: get_error_name(code),
    };
    let mut context = CCtx::create();
    context
        .set_parameter(CParameter::CompressionLevel(level))
        .map_err(failed)?;
    let mut buffer = vec![0; CHUNK_SIZE];
    let mut input = InBuffer::around(data);
    // Not ended in the same call as the data is given: libzstd would then know the size
    // and write it.
    while input.pos() < data.len() {
        let mut chunk = OutBuffer::around(buffer.as_mut_slice());
        context
            .compress_stream(&mut chunk, &mut input)
            .map_err(failed)?;
        out.put_slice(chunk.as_slice());
    }
    loop {
        let mut chunk = OutBuffer::around(buffer.as_mut_slice());
        let left = context.end_stream(&mut chunk).map_err(failed)?;
        out.put_slice(chunk.as_slice());
        if left == 0 {
            return Ok(());
        }
    }
}
