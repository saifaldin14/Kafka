//! The one-line batch summary for logs and dump tools: Kafka's field names and order,
//! raw values, and never a record byte.

use alluvium_records::{RecordBatch, RecordError, increment_sequence};
use bytes::{BufMut as _, Bytes, BytesMut};

const PAYLOAD: &[u8] = b"SECRET-PAYLOAD";

fn idempotent_gzip_batch() -> Result<RecordBatch, RecordError> {
    let mut wire = BytesMut::new();
    wire.put_i64(100);
    wire.put_i32(49 + 14);
    wire.put_i32(3);
    wire.put_i8(2);
    wire.put_u32(0xdead_beef);
    // gzip, LogAppendTime and transactional.
    wire.put_i16(0x0019);
    wire.put_i32(4);
    wire.put_i64(1_700_000_000_000);
    wire.put_i64(1_700_000_000_004);
    wire.put_i64(7);
    wire.put_i16(1);
    wire.put_i32(10);
    wire.put_i32(5);
    wire.put_slice(PAYLOAD);
    RecordBatch::view_header(wire.freeze())
}

#[test]
fn display_pins_kafkas_names_and_order() -> Result<(), RecordError> {
    assert_eq!(
        idempotent_gzip_batch()?.to_string(),
        "RecordBatch(magic=2, offsets=[100, 104], count=5, producerId=7, producerEpoch=1, \
         sequence=[10, 14], partitionLeaderEpoch=3, isTransactional=true, \
         isControlBatch=false, compression=gzip, timestampType=LogAppendTime, \
         crc=3735928559)"
    );
    Ok(())
}

#[test]
fn neither_display_nor_debug_prints_record_bytes() -> Result<(), RecordError> {
    let batch = idempotent_gzip_batch()?;
    let marker = String::from_utf8_lossy(PAYLOAD);
    for text in [
        batch.to_string(),
        format!("{batch:?}"),
        format!("{batch:#?}"),
    ] {
        assert!(!text.contains(&*marker), "{text}");
    }
    assert_eq!(format!("{batch:?}"), format!("{batch} size=75"));
    Ok(())
}

#[test]
fn a_malformed_header_still_prints_its_raw_values() -> Result<(), RecordError> {
    let batch = RecordBatch::view_header(Bytes::from_static(&[0xfe; 61]))?;
    // Every typed accessor this summary could use rejects these values.
    assert!(batch.base_offset().is_err() && batch.compression_type().is_err());
    let raw32 = i32::from_be_bytes([0xfe; 4]);
    let raw64 = i64::from_be_bytes([0xfe; 8]);
    let last_offset = raw64.wrapping_add(i64::from(raw32));
    let last_sequence = increment_sequence(raw32, raw32);
    assert_eq!(
        batch.to_string(),
        format!(
            "RecordBatch(magic=-2, offsets=[{raw64}, {last_offset}], count={raw32}, \
             producerId={raw64}, producerEpoch=-258, sequence=[{raw32}, {last_sequence}], \
             partitionLeaderEpoch={raw32}, isTransactional=true, isControlBatch=true, \
             compression=unknown(6), timestampType=LogAppendTime, crc=4278124286)"
        )
    );
    Ok(())
}

#[test]
fn no_sequence_prints_as_kafka_prints_it() -> Result<(), RecordError> {
    let batch = RecordBatch::view_header(Bytes::from_static(&[0xff; 61]))?;
    assert!(batch.to_string().contains(", sequence=[-1, -1], "));
    Ok(())
}
