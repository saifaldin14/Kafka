//! Keeps `docs/formats/record-batch-v2.md` true: its tables, hex dump, example record
//! and summary line are read from the page and checked against the decoder.

use std::fmt::Display;

use alluvium_records::{
    BatchFrame, BatchFrames, DecompressionLimits, LOG_OVERHEAD, RECORD_BATCH_OVERHEAD, Record,
    RecordBatch, RecordError,
};
use alluvium_types::TimestampType;
use bytes::Bytes;

const PAGE: &str = include_str!("../../../docs/formats/record-batch-v2.md");

/// Kafka's defaults, which bound nothing here.
const LIMITS: DecompressionLimits = DecompressionLimits {
    max_record_bytes: u32::MAX,
    max_batch_bytes: None,
};

/// Large enough that no framing test trips the size bound by accident.
const MAX_RECORD_SIZE: u32 = 1 << 20;

/// Every row of the derived-values table, in order; each has a reading in `derived_value`.
const DERIVED: [&str; 12] = [
    "batch size",
    "last offset",
    "next offset",
    "last sequence",
    "low attribute byte",
    "compression",
    "timestamp type",
    "transactional",
    "control batch",
    "delete horizon",
    "base time",
    "record timestamp",
];

/// The body rows of the first table whose header starts with `header`, as trimmed cells
/// without backticks.
fn table(header: &str) -> Vec<Vec<String>> {
    PAGE.lines()
        .skip_while(|line| !line.starts_with(header))
        .skip(2)
        .take_while(|line| line.starts_with('|'))
        .map(|line| {
            line.trim_matches('|')
                .split('|')
                .map(|cell| cell.trim().trim_matches('`').to_owned())
                .collect()
        })
        .collect()
}

fn hex(text: &str) -> Option<Vec<u8>> {
    text.split_whitespace()
        .map(|pair| u8::from_str_radix(pair, 16).ok())
        .collect()
}

/// `(offset, width)` of a field in the layout table.
fn layout_field(field: &str) -> Option<(usize, usize)> {
    let row = table("| Offset | Width |")
        .into_iter()
        .find(|row| row.get(2).map(String::as_str) == Some(field))?;
    Some((row.first()?.parse().ok()?, row.get(1)?.parse().ok()?))
}

/// `(offset, field, bytes)` for each row of the annotated example.
fn example_rows() -> Option<Vec<(usize, String, Vec<u8>)>> {
    table("| Offset | Bytes |")
        .into_iter()
        .map(|row| {
            Some((
                row.first()?.parse().ok()?,
                row.get(2)?.clone(),
                hex(row.get(1)?)?,
            ))
        })
        .collect()
}

fn example_bytes() -> Option<Bytes> {
    let bytes: Vec<u8> = example_rows()?
        .into_iter()
        .flat_map(|(_, _, bytes)| bytes)
        .collect();
    Some(Bytes::from(bytes))
}

/// The example with `value` written over the bytes at `at`.
fn patched(at: usize, value: &[u8]) -> Option<Bytes> {
    let mut bytes = example_bytes()?.to_vec();
    bytes
        .get_mut(at..at.checked_add(value.len())?)?
        .copy_from_slice(value);
    Some(Bytes::from(bytes))
}

/// The example with its attributes replaced.
fn with_attributes(attributes: u16) -> Option<RecordBatch> {
    RecordBatch::view_header(patched(21, &attributes.to_be_bytes())?).ok()
}

/// A nullable field as the page writes it: the value, or -1 when absent.
fn nullable<T: Display>(value: Option<T>) -> String {
    value.map_or_else(|| "-1".to_owned(), |value| value.to_string())
}

/// What the decoder reads for a field of the annotated example; `None` for a name the
/// decoder has no reading for.
fn field_value(batch: &RecordBatch, field: &str) -> Result<Option<String>, RecordError> {
    Ok(Some(match field {
        "base offset" => batch.base_offset()?.to_string(),
        "length" => batch.declared_length().to_string(),
        "partition leader epoch" => nullable(batch.partition_leader_epoch()?),
        "magic" => batch.magic().to_string(),
        "CRC" => format!("0x{:08X}", batch.checksum()),
        "attributes" => format!("{:#06x}", batch.attributes()),
        "last offset delta" => batch.last_offset_delta().to_string(),
        "base timestamp" => batch.base_timestamp_ms().to_string(),
        "max timestamp" => batch.max_timestamp_ms().to_string(),
        "producer ID" => nullable(batch.producer_id()?),
        "producer epoch" => nullable(batch.producer_epoch()?),
        "base sequence" => nullable(batch.base_sequence()?),
        "record count" => batch.record_count()?.to_string(),
        _ => return Ok(None),
    }))
}

/// Whether the typed read of a nullable field reports it absent; `None` for any other
/// field.
fn is_absent(batch: &RecordBatch, field: &str) -> Result<Option<bool>, RecordError> {
    Ok(Some(match field {
        "partition leader epoch" => batch.partition_leader_epoch()?.is_none(),
        "base timestamp" => batch.base_timestamp()?.is_none(),
        "max timestamp" => batch.max_timestamp()?.is_none(),
        "producer ID" => batch.producer_id()?.is_none(),
        "producer epoch" => batch.producer_epoch()?.is_none(),
        "base sequence" => batch.base_sequence()?.is_none(),
        _ => return Ok(None),
    }))
}

/// What the decoder computes for a row of the derived-values table.
fn derived_value(batch: &RecordBatch, name: &str) -> Result<Option<String>, RecordError> {
    let none = || "none".to_owned();
    Ok(Some(match name {
        "batch size" => usize::try_from(batch.declared_length())
            .ok()
            .and_then(|length| length.checked_add(LOG_OVERHEAD))
            .map_or_else(none, |size| size.to_string()),
        "last offset" => batch.last_offset()?.to_string(),
        "next offset" => batch.next_offset()?.to_string(),
        "last sequence" => nullable(batch.last_sequence()?),
        "low attribute byte" => {
            let [_, low] = batch.attributes().to_be_bytes();
            format!("{:04b} {:04b}", low >> 4, low & 0x0f)
        }
        "compression" => batch.compression_type()?.to_string(),
        "timestamp type" => batch.timestamp_type().to_string(),
        "transactional" => batch.is_transactional().to_string(),
        "control batch" => batch.is_control_batch().to_string(),
        "delete horizon" => batch
            .delete_horizon_ms()
            .map_or_else(none, |ms| ms.to_string()),
        "base time" => batch
            .base_timestamp()?
            .map_or_else(none, |time| time.to_string()),
        "record timestamp" => match batch.timestamp_type() {
            TimestampType::LogAppendTime => batch.max_timestamp_ms().to_string(),
            TimestampType::CreateTime => return Ok(None),
        },
        _ => return Ok(None),
    }))
}

/// Each attribute reading, so a test can see which ones a bit changes.
fn flags(batch: &RecordBatch) -> [String; 5] {
    [
        batch
            .compression_type()
            .map_or_else(|error| error.to_string(), |codec| codec.to_string()),
        batch.timestamp_type().to_string(),
        batch.is_transactional().to_string(),
        batch.is_control_batch().to_string(),
        format!("{:?}", batch.delete_horizon_ms()),
    ]
}

/// `(first, last)` bit of an attributes-table row: `3` or `0–2`.
fn bit_range(bits: &str) -> Option<(u32, u32)> {
    let (first, last) = bits.split_once('–').unwrap_or((bits, bits));
    Some((first.parse().ok()?, last.parse().ok()?))
}

fn frame_error(bytes: Bytes, max_record_size: u32) -> Option<RecordError> {
    BatchFrames::new(bytes, max_record_size)
        .next()?
        .and_then(BatchFrame::into_v2)
        .err()
}

fn view_error(bytes: Bytes, read: fn(&RecordBatch) -> Option<RecordError>) -> Option<RecordError> {
    RecordBatch::view_header(bytes).map_or_else(Some, |batch| read(&batch))
}

/// The bytes of the page's example record.
fn example_record() -> Option<Vec<u8>> {
    table("| Position | Record bytes |")
        .iter()
        .map(|row| hex(row.get(1)?))
        .collect::<Option<Vec<_>>>()
        .map(|parts| parts.concat())
}

/// An lz4 frame holding `data` in one stored block, by the page's framing.
fn stored_lz4(data: &[u8]) -> Option<Vec<u8>> {
    let mut frame = vec![0x04, 0x22, 0x4d, 0x18, 0x60, 0x40, 0x82];
    frame.extend((u32::try_from(data.len()).ok()? | 0x8000_0000).to_le_bytes());
    frame.extend(data);
    frame.extend([0; 4]);
    Some(frame)
}

/// [`batch_of_record`] with its codec set to lz4, whatever `data` is.
fn lz4_batch(data: &[u8]) -> Option<RecordBatch> {
    let mut bytes = batch_of_record(data)?.as_bytes().to_vec();
    *bytes.get_mut(22)? = 3;
    RecordBatch::view_header(Bytes::from(bytes)).ok()
}

/// An uncompressed, `CreateTime` batch with the example header's base values and one
/// record, `record`.
fn batch_of_record(record: &[u8]) -> Option<RecordBatch> {
    let mut bytes = example_bytes()?.to_vec();
    bytes.get_mut(21..23)?.fill(0);
    bytes.get_mut(57..61)?.copy_from_slice(&1_i32.to_be_bytes());
    bytes.extend(record);
    RecordBatch::view_header(Bytes::from(bytes)).ok()
}

/// The first item of a batch holding the example record with `value` written at `at`,
/// cut or padded to `length` bytes.
fn record_item(at: usize, value: &[u8], length: usize) -> Option<Result<Record, RecordError>> {
    let mut record = example_record()?;
    record
        .get_mut(at..at.checked_add(value.len())?)?
        .copy_from_slice(value);
    record.resize(length, 0);
    batch_of_record(&record)?.records(&LIMITS).ok()?.next()
}

/// [`record_item`]'s error at the example's own length.
fn record_error(at: usize, value: &[u8]) -> Option<RecordError> {
    record_item(at, value, 33)?.err()
}

/// Each condition in the page's error table, in its order, with what decoding a matching
/// corruption returns: `None` if it decodes cleanly.
fn decoding_errors() -> Option<Vec<(&'static str, Option<RecordError>)>> {
    Some([header_errors()?, record_errors()?].concat())
}

/// The rows about framing and the header.
fn header_errors() -> Option<Vec<(&'static str, Option<RecordError>)>> {
    let example = example_bytes()?;
    // A complete 61-byte batch: length 49, so the framer yields it and `into_v2` decides.
    let mut legacy = patched(8, &49_i32.to_be_bytes())?.to_vec();
    *legacy.get_mut(16)? = 1;
    Some(Vec::from([
        (
            "Length below 14, the smallest legacy record",
            frame_error(patched(8, &13_i32.to_be_bytes())?, MAX_RECORD_SIZE),
        ),
        (
            "Length above the configured maximum",
            frame_error(example.clone(), 135),
        ),
        (
            "Magic outside 0–2",
            frame_error(patched(16, &[3])?, MAX_RECORD_SIZE),
        ),
        (
            "Complete batch with magic 0 or 1",
            frame_error(Bytes::from(legacy), MAX_RECORD_SIZE),
        ),
        (
            "Complete v2 batch shorter than 61 bytes",
            frame_error(
                patched(8, &48_i32.to_be_bytes())?.slice(..60),
                MAX_RECORD_SIZE,
            ),
        ),
        (
            "Fewer than 61 bytes given to the header view",
            RecordBatch::view_header(example.slice(..60)).err(),
        ),
        (
            "Stored CRC differs from the CRC of bytes 21 to the end",
            view_error(example.clone(), |b| b.ensure_valid().err()),
        ),
        (
            "Codec id 5–7",
            view_error(patched(21, &[0, 5])?, |b| b.compression_type().err()),
        ),
        (
            "Negative base offset",
            view_error(patched(0, &(-1_i64).to_be_bytes())?, |b| {
                b.base_offset().err()
            }),
        ),
        (
            "Last or next offset outside 0 to 2^63 − 1",
            view_error(patched(0, &i64::MAX.to_be_bytes())?, |b| {
                b.last_offset().err()
            }),
        ),
        (
            "Negative record count",
            view_error(patched(57, &(-1_i32).to_be_bytes())?, |b| {
                b.record_count().err()
            }),
        ),
        (
            "Leader epoch, producer ID, producer epoch or sequence below -1, or a negative last sequence",
            view_error(patched(43, &(-2_i64).to_be_bytes())?, |b| {
                b.producer_id().err()
            }),
        ),
        (
            "Timestamp below -1",
            view_error(patched(27, &(-2_i64).to_be_bytes())?, |b| {
                b.base_timestamp().err()
            }),
        ),
    ]))
}

/// The rows about records.
fn record_errors() -> Option<Vec<(&'static str, Option<RecordError>)>> {
    let cut = lz4_batch(&stored_lz4(example_record()?.get(..20)?)?)?;
    Some(Vec::from([
        (
            "Batch ends inside or before a record's length",
            record_item(0, &[], 0)?.err(),
        ),
        (
            "Bytes left after the last declared record",
            record_item(0, &[], 34)?.err(),
        ),
        (
            "Record length varint longer than 5 bytes",
            record_error(0, &[0xff; 5]),
        ),
        ("Negative record length", record_error(0, &[0x01])),
        (
            "Record length above the bytes left in the batch",
            record_error(0, &[0x42]),
        ),
        (
            "Record fields take more or fewer bytes than its length",
            record_error(0, &[0x3e]),
        ),
        (
            "Record field runs past the batch, or its varint is too long",
            record_error(5, &[0x7e]),
        ),
        ("Negative header count", record_error(14, &[0x01])),
        (
            "Header count above the bytes left in the batch",
            record_error(14, &[0x7e]),
        ),
        ("Negative header key length", record_error(15, &[0x01])),
        (
            "Compressed: the data doesn't decompress",
            lz4_batch(&example_record()?)?
                .records(&LIMITS)
                .ok()?
                .next()?
                .err(),
        ),
        (
            "Compressed: record length above the configured maximum",
            lz4_batch(&stored_lz4(&example_record()?)?)?
                .records(&DecompressionLimits {
                    max_record_bytes: 31,
                    ..LIMITS
                })
                .ok()?
                .next()?
                .err(),
        ),
        (
            "Compressed: the data ends inside a record",
            cut.records(&LIMITS).ok()?.next()?.err(),
        ),
        (
            "Compressed: the data ends inside a field being passed over",
            cut.partial_records(&LIMITS).ok()?.next()?.err(),
        ),
    ]))
}

/// The variant name `Debug` prints first.
fn variant(error: &RecordError) -> String {
    format!("{error:?}")
        .split(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .unwrap_or_default()
        .to_owned()
}

#[test]
fn layout_table_is_contiguous_typed_and_matches_the_example() {
    let layout = table("| Offset | Width |");
    let example = example_rows().expect("the example table parses");
    assert_eq!(layout.len(), example.len());
    let mut position = 0;
    for (row, (offset, field, bytes)) in layout.iter().zip(&example) {
        let start: usize = row[0].parse().expect("an offset");
        let width: usize = row[1].parse().expect("a width");
        assert_eq!(start, position, "{} follows the previous field", row[2]);
        assert_eq!((*offset, field.as_str()), (start, row[2].as_str()));
        assert_eq!(bytes.len(), width, "{field} width");
        let type_width = match row[3].as_str() {
            "int8" => 1,
            "int16" => 2,
            "int32" | "uint32" => 4,
            "int64" => 8,
            other => panic!("{field} has unknown type {other}"),
        };
        assert_eq!(type_width, width, "{field} type");
        // The page says every field is signed except the CRC.
        assert_eq!(
            row[3].starts_with('u'),
            field == "CRC",
            "{field} signedness"
        );
        if field == "length" {
            assert_eq!(
                start + width,
                LOG_OVERHEAD,
                "the prefix ends with the length"
            );
        }
        position += width;
    }
    assert_eq!(position, RECORD_BATCH_OVERHEAD);
}

#[test]
fn hex_dump_holds_the_annotated_bytes() {
    let mut dumped = Vec::new();
    for line in PAGE.lines().filter(|line| line.starts_with("000000")) {
        let (address, bytes) = line.split_once(": ").expect("an xxd-style line");
        assert_eq!(
            usize::from_str_radix(address, 16),
            Ok(dumped.len()),
            "{line}"
        );
        dumped.extend(hex(bytes).expect("hex bytes"));
    }
    assert_eq!(Some(Bytes::from(dumped)), example_bytes());
}

#[test]
fn example_decodes_to_its_annotations() -> Result<(), RecordError> {
    let batch = RecordBatch::view_header(example_bytes().expect("example bytes"))?;
    for row in table("| Offset | Bytes |") {
        assert_eq!(
            field_value(&batch, &row[2])?.as_deref(),
            Some(row[3].as_str()),
            "{}",
            row[2]
        );
    }
    Ok(())
}

#[test]
fn derived_values_match_the_decoder() -> Result<(), RecordError> {
    let batch = RecordBatch::view_header(example_bytes().expect("example bytes"))?;
    let rows = table("| Derived value |");
    let names: Vec<&str> = rows.iter().map(|row| row[0].as_str()).collect();
    assert_eq!(names, DERIVED);
    for row in &rows {
        assert_eq!(
            derived_value(&batch, &row[0])?.as_deref(),
            Some(row[2].as_str()),
            "{}",
            row[0]
        );
    }
    Ok(())
}

/// The example record's rows in the order of the two layout tables, one header after the
/// other, each at the position where the bytes before it end.
#[test]
fn example_record_follows_the_record_layout() {
    let names =
        |header: &str| -> Vec<String> { table(header).iter().map(|row| row[0].clone()).collect() };
    let mut expected = names("| Field | Encoding |");
    assert_eq!(expected.pop().as_deref(), Some("headers"));
    let header = names("| Header field |");
    expected.extend(header.iter().cloned());
    // The second header's value is null, so it has no bytes and no row.
    expected.extend(header[..3].iter().cloned());

    let rows = table("| Position | Record bytes |");
    let fields: Vec<_> = rows.iter().map(|row| row[2].clone()).collect();
    assert_eq!(fields, expected);
    let mut position = 0;
    for row in &rows {
        assert_eq!(row[0], position.to_string(), "{}", row[2]);
        position += hex(&row[1]).expect("hex bytes").len();
    }
    let line = PAGE
        .lines()
        .find(|line| line.starts_with("40 00 f4 03"))
        .expect("the page shows the record's bytes");
    assert_eq!(hex(line), example_record());
}

#[test]
fn example_record_parses_to_its_annotations() -> Result<(), RecordError> {
    let bytes = example_record().expect("the example record");
    let batch = batch_of_record(&bytes).expect("the example header");
    let record = batch.records(&LIMITS)?.next().expect("one record")?;
    let text = |bytes: &Bytes| String::from_utf8_lossy(bytes).into_owned();
    let length = |bytes: Option<&Bytes>| bytes.map_or("-1".to_owned(), |b| b.len().to_string());
    let mut read = vec![
        (record.size_in_bytes() - 1).to_string(),
        record.attributes().to_string(),
        (record.timestamp_ms() - batch.base_timestamp_ms()).to_string(),
        record.offset_delta().to_string(),
        length(record.key()),
        text(record.key().expect("a key")),
        length(record.value()),
        text(record.value().expect("a value")),
        record.headers().len().to_string(),
    ];
    for header in record.headers() {
        read.push(length(Some(header.key_bytes())));
        read.push(header.key().into_owned());
        read.push(length(header.value()));
        read.extend(header.value().map(text));
    }
    let annotated: Vec<_> = table("| Position | Record bytes |")
        .iter()
        .map(|row| row[3].clone())
        .collect();
    assert_eq!(read, annotated);

    let derived: Vec<_> = table("| Record value |")
        .iter()
        .map(|row| (row[0].clone(), row[2].clone()))
        .collect();
    let expected = [
        ("offset", record.offset()?.to_string()),
        ("timestamp", record.timestamp_ms().to_string()),
        ("sequence", nullable(record.sequence()?)),
        ("size", record.size_in_bytes().to_string()),
    ]
    .map(|(name, value)| (name.to_owned(), value));
    assert_eq!(derived, expected);
    Ok(())
}

#[test]
fn attribute_bits_drive_the_flags_the_page_names() -> Result<(), RecordError> {
    let rows = table("| Bits |");
    let mut covered = 0_u16;
    let baseline = flags(&with_attributes(0).expect("the example"));
    for row in &rows {
        let (first, last) = bit_range(&row[0]).expect("a bit range");
        let mask: u16 = (first..=last).map(|bit| 1_u16 << bit).sum();
        assert_eq!(covered & mask, 0, "bits {} overlap another row", row[0]);
        covered |= mask;
        let changed: Vec<usize> = flags(&with_attributes(mask).expect("the example"))
            .iter()
            .zip(&baseline)
            .enumerate()
            .filter(|(_, (set, clear))| set != clear)
            .map(|(index, _)| index)
            .collect();
        let named = [
            "Compression",
            "Timestamp",
            "Transactional",
            "Control",
            "Delete",
        ]
        .iter()
        .position(|meaning| row[1].starts_with(meaning));
        assert_eq!(changed, Vec::from_iter(named), "bits {}", row[0]);
    }
    assert_eq!(covered, u16::MAX, "the rows cover all 16 bits");

    let codecs = rows[0][1]
        .split_once(": ")
        .and_then(|(_, rest)| rest.split_once('.'))
        .expect("the codec list")
        .0;
    for codec in codecs.split(", ") {
        let (id, name) = codec.split_once(' ').expect("an id and a name");
        let batch = with_attributes(id.parse().expect("a codec id")).expect("the example");
        assert_eq!(batch.compression_type()?.to_string(), name, "codec {id}");
    }
    Ok(())
}

#[test]
fn absent_values_read_as_absent() -> Result<(), RecordError> {
    let fields: Vec<String> = table("| Field | Kafka constant |")
        .iter()
        .flat_map(|row| row[0].split(", ").map(str::to_owned).collect::<Vec<_>>())
        .collect();
    assert_eq!(
        fields,
        [
            "partition leader epoch",
            "base timestamp",
            "max timestamp",
            "producer ID",
            "producer epoch",
            "base sequence",
        ],
        "every nullable field is listed"
    );
    for field in &fields {
        let (offset, width) = layout_field(field).expect("a layout field");
        let batch = RecordBatch::view_header(patched(offset, &vec![0xff; width]).expect("patch"))?;
        assert_eq!(is_absent(&batch, field)?, Some(true), "{field}");
    }
    Ok(())
}

#[test]
fn summary_line_is_the_display_output() -> Result<(), RecordError> {
    let batch = RecordBatch::view_header(example_bytes().expect("example bytes"))?;
    let line = PAGE
        .lines()
        .find(|line| line.starts_with("RecordBatch("))
        .expect("the page shows the summary");
    assert_eq!(line, batch.to_string());
    Ok(())
}

#[test]
fn error_table_matches_real_decoding_failures() {
    let errors = decoding_errors().expect("the example patches");
    let rows = table("| Condition |");
    assert_eq!(rows.len(), errors.len());
    for (row, (condition, error)) in rows.iter().zip(&errors) {
        assert_eq!(row[0], *condition);
        let error = error
            .as_ref()
            .unwrap_or_else(|| panic!("{condition}: the corruption decodes cleanly"));
        assert_eq!(variant(error), row[1], "{condition}");
        assert_eq!(error.error_code().name(), row[2], "{condition}");
    }
}
