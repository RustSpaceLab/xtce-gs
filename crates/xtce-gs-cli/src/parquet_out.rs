//! Streaming Apache Parquet export for `xtce-gs replay --parquet <FILE>`.
//!
//! Writes decoded telemetry samples in the same long-form shape as
//! [`xtce_gs_engine::record::BATCH_HEADER`] (`time`, `received`, `apid`, `sequence`,
//! `parameter`, `raw`, `eng`), plus a nullable `eng_f64` column for direct numeric analytics in
//! DuckDB, Polars, or PyArrow.
//!
//! Rows are buffered up to [`PARQUET_BATCH_SIZE`] before flushing a Snappy-compressed
//! [`RecordBatch`], keeping memory bounded on multi-gigabyte recordings. All formatting reuses
//! pre-allocated scratch buffers so pushing rows performs zero per-row heap allocations.

use std::fmt::Write as _;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use arrow_array::builder::{Float64Builder, StringBuilder, UInt16Builder};
use arrow_array::{ArrayRef, RecordBatch};
use arrow_schema::{DataType, Field, Schema};
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::properties::WriterProperties;
use xtce_gs_core::Batch;
use xtce_model::XtceDb;

use crate::CliError;

/// Maximum number of decoded parameter rows buffered before flushing a [`RecordBatch`].
pub const PARQUET_BATCH_SIZE: usize = 4_096;

/// Estimated bytes reserved per variable-width string cell per batch.
const AVG_VAR_BYTES_PER_ROW: usize = 24;

/// Summary reported after closing a [`ParquetExporter`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ParquetSummary {
    /// Total decoded parameter sample rows written.
    pub rows: u64,
    /// Number of Parquet row groups committed to the footer.
    pub row_groups: usize,
}

/// Builds the fixed Arrow schema for streamed telemetry sample rows.
fn build_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        Field::new("time", DataType::Utf8, false),
        Field::new("received", DataType::Utf8, false),
        Field::new("apid", DataType::UInt16, false),
        Field::new("sequence", DataType::UInt16, false),
        Field::new("parameter", DataType::Utf8, false),
        Field::new("raw", DataType::Utf8, false),
        Field::new("eng", DataType::Utf8, false),
        Field::new("eng_f64", DataType::Float64, true),
    ]))
}

/// Streaming Apache Parquet writer for decoded [`Batch`] telemetry rows.
pub struct ParquetExporter<W: Write + Send> {
    schema: Arc<Schema>,
    writer: ArrowWriter<W>,
    time: StringBuilder,
    received: StringBuilder,
    apid: UInt16Builder,
    sequence: UInt16Builder,
    parameter: StringBuilder,
    raw: StringBuilder,
    eng: StringBuilder,
    eng_f64: Float64Builder,
    time_scratch: String,
    received_scratch: String,
    value_scratch: String,
    buffered_rows: usize,
    total_rows: u64,
}

impl ParquetExporter<File> {
    /// Creates a new Parquet file at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Io`] if the file cannot be created, or [`CliError::Parquet`] if the
    /// writer cannot be initialized.
    pub fn create(path: &Path) -> Result<Self, CliError> {
        let file = File::create(path)?;
        Self::new(file)
    }
}

impl<W: Write + Send> ParquetExporter<W> {
    /// Wraps any `Write + Send` sink in a streaming Snappy-compressed [`ParquetExporter`].
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Parquet`] if the underlying [`ArrowWriter`] fails to initialize.
    pub fn new(writer: W) -> Result<Self, CliError> {
        let schema = build_schema();
        let props = WriterProperties::builder()
            .set_compression(Compression::SNAPPY)
            .set_max_row_group_size(PARQUET_BATCH_SIZE * 16)
            .build();
        let arrow_writer = ArrowWriter::try_new(writer, Arc::clone(&schema), Some(props))?;

        let str_cap = PARQUET_BATCH_SIZE * AVG_VAR_BYTES_PER_ROW;
        Ok(Self {
            schema,
            writer: arrow_writer,
            time: StringBuilder::with_capacity(PARQUET_BATCH_SIZE, str_cap),
            received: StringBuilder::with_capacity(PARQUET_BATCH_SIZE, str_cap),
            apid: UInt16Builder::with_capacity(PARQUET_BATCH_SIZE),
            sequence: UInt16Builder::with_capacity(PARQUET_BATCH_SIZE),
            parameter: StringBuilder::with_capacity(PARQUET_BATCH_SIZE, str_cap),
            raw: StringBuilder::with_capacity(PARQUET_BATCH_SIZE, str_cap),
            eng: StringBuilder::with_capacity(PARQUET_BATCH_SIZE, str_cap),
            eng_f64: Float64Builder::with_capacity(PARQUET_BATCH_SIZE),
            time_scratch: String::with_capacity(32),
            received_scratch: String::with_capacity(32),
            value_scratch: String::with_capacity(64),
            buffered_rows: 0,
            total_rows: 0,
        })
    }

    /// Appends every named sample from `batch`, flushing a [`RecordBatch`] whenever the buffer
    /// reaches [`PARQUET_BATCH_SIZE`] rows.
    ///
    /// Returns the number of rows appended (skipping any `ParamId` absent from `db`).
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Arrow`] or [`CliError::Parquet`] if flushing a full batch fails.
    pub fn push_batch(&mut self, batch: &Batch, db: &XtceDb) -> Result<usize, CliError> {
        self.time_scratch.clear();
        let _ = write!(self.time_scratch, "{}", batch.time());
        self.received_scratch.clear();
        let _ = write!(self.received_scratch, "{}", batch.received);

        let mut appended = 0usize;
        for sample in &batch.samples {
            let Some(declared) = db.parameter(sample.parameter) else {
                continue;
            };
            let name = db.name(declared.qualified_name);

            self.time.append_value(self.time_scratch.as_str());
            self.received.append_value(self.received_scratch.as_str());
            self.apid.append_value(batch.apid);
            self.sequence.append_value(batch.sequence);
            self.parameter.append_value(name);

            self.value_scratch.clear();
            let _ = write!(self.value_scratch, "{}", sample.raw);
            self.raw.append_value(self.value_scratch.as_str());

            self.value_scratch.clear();
            let _ = write!(self.value_scratch, "{}", sample.eng);
            self.eng.append_value(self.value_scratch.as_str());

            self.eng_f64.append_option(sample.eng.as_f64());

            self.buffered_rows += 1;
            self.total_rows = self.total_rows.saturating_add(1);
            appended += 1;

            if self.buffered_rows >= PARQUET_BATCH_SIZE {
                self.flush_batch()?;
            }
        }
        Ok(appended)
    }

    /// Flushes any remaining buffered rows and writes the Parquet footer metadata.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Arrow`] or [`CliError::Parquet`] if finalizing the file fails.
    pub fn finish(mut self) -> Result<ParquetSummary, CliError> {
        self.flush_batch()?;
        let total_rows = self.total_rows;
        let metadata = self.writer.close()?;
        Ok(ParquetSummary {
            rows: total_rows,
            row_groups: metadata.row_groups.len(),
        })
    }

    fn flush_batch(&mut self) -> Result<(), CliError> {
        if self.buffered_rows == 0 {
            return Ok(());
        }
        let arrays: Vec<ArrayRef> = vec![
            Arc::new(self.time.finish()),
            Arc::new(self.received.finish()),
            Arc::new(self.apid.finish()),
            Arc::new(self.sequence.finish()),
            Arc::new(self.parameter.finish()),
            Arc::new(self.raw.finish()),
            Arc::new(self.eng.finish()),
            Arc::new(self.eng_f64.finish()),
        ];
        let batch = RecordBatch::try_new(Arc::clone(&self.schema), arrays)?;
        self.writer.write(&batch)?;
        self.buffered_rows = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use arrow_array::{Array, Float64Array, StringArray, UInt16Array};
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    use xtce_gs_core::{Sample, Utc, Value};

    use super::*;

    const TEST_XTCE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<xtce:SpaceSystem name="Sat" xmlns:xtce="http://www.omg.org/spec/XTCE/20180204">
  <xtce:TelemetryMetaData>
    <xtce:ParameterTypeSet>
      <xtce:IntegerParameterType name="U32" signed="false">
        <xtce:IntegerDataEncoding sizeInBits="32" encoding="unsigned"/>
      </xtce:IntegerParameterType>
      <xtce:StringParameterType name="STR">
        <xtce:StringDataEncoding><xtce:SizeInBits><xtce:Fixed><xtce:FixedValue>32</xtce:FixedValue></xtce:Fixed></xtce:SizeInBits></xtce:StringDataEncoding>
      </xtce:StringParameterType>
    </xtce:ParameterTypeSet>
    <xtce:ParameterSet>
      <xtce:Parameter name="VBUS" parameterTypeRef="U32"/>
      <xtce:Parameter name="MODE" parameterTypeRef="STR"/>
    </xtce:ParameterSet>
    <xtce:ContainerSet>
      <xtce:SequenceContainer name="PKT">
        <xtce:EntryList>
          <xtce:ParameterRefEntry parameterRef="VBUS"/>
          <xtce:ParameterRefEntry parameterRef="MODE"/>
        </xtce:EntryList>
      </xtce:SequenceContainer>
    </xtce:ContainerSet>
  </xtce:TelemetryMetaData>
</xtce:SpaceSystem>"#;

    fn temp_parquet_path(tag: &str) -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "xtce-gs-parquet-{}-{tag}-{unique}.parquet",
            std::process::id()
        ))
    }

    fn read_batches(path: &Path) -> Vec<RecordBatch> {
        let file = File::open(path).unwrap();
        let builder = ParquetRecordBatchReaderBuilder::try_new(file).unwrap();
        builder.build().unwrap().map(Result::unwrap).collect()
    }

    #[test]
    fn round_trips_decoded_telemetry_rows_through_parquet() {
        let db = XtceDb::from_xml(TEST_XTCE).unwrap();
        let container = db.find_container("PKT").unwrap();
        let vbus = db.find_parameter("VBUS").unwrap();
        let mode = db.find_parameter("MODE").unwrap();

        let path = temp_parquet_path("roundtrip");
        let mut exporter = ParquetExporter::create(&path).unwrap();

        let received = Utc::from_unix_secs(1_700_000_000);
        let spacecraft = Utc::from_unix_secs(1_699_999_990);
        let batch = Batch {
            container,
            received,
            spacecraft: Some(spacecraft),
            apid: 0x042,
            sequence: 12,
            sequence_gap: false,
            samples: vec![
                Sample {
                    parameter: vbus,
                    time: spacecraft,
                    raw: Value::Unsigned(2800),
                    eng: Value::Float(28.0),
                },
                Sample {
                    parameter: mode,
                    time: spacecraft,
                    raw: Value::Unsigned(2),
                    eng: Value::Label(Arc::from("NOMINAL")),
                },
            ],
        };

        assert_eq!(exporter.push_batch(&batch, &db).unwrap(), 2);
        let summary = exporter.finish().unwrap();
        assert_eq!(summary.rows, 2);
        assert_eq!(summary.row_groups, 1);

        let batches = read_batches(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(batches.len(), 1);
        let rb = &batches[0];
        assert_eq!(rb.num_rows(), 2);

        let time = rb
            .column_by_name("time")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let received_col = rb
            .column_by_name("received")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let apid = rb
            .column_by_name("apid")
            .unwrap()
            .as_any()
            .downcast_ref::<UInt16Array>()
            .unwrap();
        let sequence = rb
            .column_by_name("sequence")
            .unwrap()
            .as_any()
            .downcast_ref::<UInt16Array>()
            .unwrap();
        let parameter = rb
            .column_by_name("parameter")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let raw = rb
            .column_by_name("raw")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let eng = rb
            .column_by_name("eng")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let eng_f64 = rb
            .column_by_name("eng_f64")
            .unwrap()
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();

        assert_eq!(time.value(0), spacecraft.to_string());
        assert_eq!(received_col.value(0), received.to_string());
        assert_eq!(apid.value(0), 0x042);
        assert_eq!(sequence.value(0), 12);
        assert_eq!(parameter.value(0), "/Sat/VBUS");
        assert_eq!(raw.value(0), "2800");
        assert_eq!(eng.value(0), "28");
        assert!((eng_f64.value(0) - 28.0).abs() < 1e-9);

        assert_eq!(parameter.value(1), "/Sat/MODE");
        assert_eq!(raw.value(1), "2");
        assert_eq!(eng.value(1), "NOMINAL");
        assert!(eng_f64.is_null(1));
    }

    #[test]
    fn streams_multiple_record_batches_across_batch_boundary() {
        let db = XtceDb::from_xml(TEST_XTCE).unwrap();
        let container = db.find_container("PKT").unwrap();
        let vbus = db.find_parameter("VBUS").unwrap();

        let path = temp_parquet_path("multi");
        let mut exporter = ParquetExporter::create(&path).unwrap();

        let total = PARQUET_BATCH_SIZE + 17;
        let received = Utc::from_unix_secs(1_700_000_000);
        let mut batch = Batch {
            container,
            received,
            spacecraft: None,
            apid: 100,
            sequence: 0,
            sequence_gap: false,
            samples: vec![Sample {
                parameter: vbus,
                time: received,
                raw: Value::Unsigned(0),
                eng: Value::Float(0.0),
            }],
        };

        for idx in 0..total {
            batch.sequence = (idx & 0x3FFF) as u16;
            batch.samples[0].raw = Value::Unsigned(idx as u64);
            batch.samples[0].eng = Value::Float(idx as f64);
            exporter.push_batch(&batch, &db).unwrap();
        }
        let summary = exporter.finish().unwrap();
        assert_eq!(summary.rows, total as u64);

        let batches = read_batches(&path);
        let _ = std::fs::remove_file(&path);
        let seen: usize = batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(seen, total);
    }
}
