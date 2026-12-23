//! A test-only encoder for v2 batches and records, written from Kafka's layout rather
//! than with the crate's own builder, so that the parser is tested against something
//! independent of it. It writes any values, valid or not.

use alluvium_protocol::Writer;
use alluvium_records::{BatchFrame, BatchFrames, RecordBatch, RecordError};
use bytes::{BufMut as _, Bytes, BytesMut};

pub(crate) fn varint(value: i32) -> Bytes {
    let mut writer = Writer::new();
    writer.write_varint(value);
    writer.into_bytes()
}

pub(crate) fn varlong(value: i64) -> Bytes {
    let mut writer = Writer::new();
    writer.write_varlong(value);
    writer.into_bytes()
}

/// The header fields that record iteration reads.
#[derive(Debug, Clone, Default)]
pub(crate) struct WireBatch {
    pub(crate) base_offset: i64,
    pub(crate) attributes: i16,
    pub(crate) base_timestamp: i64,
    pub(crate) max_timestamp: i64,
    pub(crate) base_sequence: i32,
    pub(crate) count: i32,
}

impl WireBatch {
    /// The framed batch holding `body` after its header. The CRC is zero.
    pub(crate) fn with_body(&self, body: &[u8]) -> Result<RecordBatch, RecordError> {
        let mut wire = BytesMut::new();
        wire.put_i64(self.base_offset);
        wire.put_i32(i32::try_from(body.len() + 49).expect("a small body"));
        wire.put_i32(-1);
        wire.put_i8(2);
        wire.put_u32(0);
        wire.put_i16(self.attributes);
        wire.put_i32(self.count.wrapping_sub(1));
        wire.put_i64(self.base_timestamp);
        wire.put_i64(self.max_timestamp);
        wire.put_i64(-1);
        wire.put_i16(-1);
        wire.put_i32(self.base_sequence);
        wire.put_i32(self.count);
        wire.put_slice(body);
        BatchFrames::new(wire.freeze(), i32::MAX.unsigned_abs())
            .next()
            .expect("a complete frame")
            .and_then(BatchFrame::into_v2)
    }
}

/// A record's fields as they are written.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct WireRecord {
    pub(crate) attributes: i8,
    pub(crate) timestamp_delta: i64,
    pub(crate) offset_delta: i32,
    pub(crate) key: Option<Vec<u8>>,
    pub(crate) value: Option<Vec<u8>>,
    pub(crate) headers: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

fn put_nullable(out: &mut Vec<u8>, bytes: Option<&[u8]>) {
    match bytes {
        None => out.extend(varint(-1)),
        Some(bytes) => {
            out.extend(varint(i32::try_from(bytes.len()).expect("a small field")));
            out.extend(bytes);
        }
    }
}

impl WireRecord {
    /// Everything after the record's length.
    pub(crate) fn body(&self) -> Vec<u8> {
        let mut out = vec![self.attributes.cast_unsigned()];
        out.extend(varlong(self.timestamp_delta));
        out.extend(varint(self.offset_delta));
        put_nullable(&mut out, self.key.as_deref());
        put_nullable(&mut out, self.value.as_deref());
        out.extend(varint(
            i32::try_from(self.headers.len()).expect("few headers"),
        ));
        for (key, value) in &self.headers {
            put_nullable(&mut out, Some(key));
            put_nullable(&mut out, value.as_deref());
        }
        out
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        sized(&self.body())
    }
}

/// `body` after its length.
pub(crate) fn sized(body: &[u8]) -> Vec<u8> {
    let mut out = varint(i32::try_from(body.len()).expect("a small body")).to_vec();
    out.extend(body);
    out
}
