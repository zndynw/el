use crate::config::{CompressionType, ExportConfig, ExportFormat};
use crate::db::{Database, QuerySink};
use crate::logging::ExecutionSummary;
use crate::value::{DbValue, ValueFormatter};
use anyhow::{Context, Result};
use csv::WriterBuilder;
use flate2::Compression;
use flate2::write::GzEncoder;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::time::Instant;
use tracing::{error, info, trace};

pub struct Exporter {
    config: ExportConfig,
}

impl Exporter {
    pub fn new(config: ExportConfig) -> Self {
        Self { config }
    }

    pub fn export(&mut self, db: &mut dyn Database) -> Result<ExportStats> {
        let start_time = Instant::now();

        trace!(
            output_file = %self.config.output_file,
            format = ?self.config.format,
            compression = ?self.config.compression,
            "export_config_details"
        );

        // Try direct export first (PostgreSQL optimization)
        if let Ok((_bytes_written, row_count)) = self.try_direct_export(db) {
            let duration = start_time.elapsed();
            let file_size = std::fs::metadata(&self.config.output_file)?.len();
            let avg_row_size = if row_count > 0 {
                file_size as f64 / row_count as f64
            } else {
                0.0
            };

            trace!(
                method = "direct_export",
                rows = row_count,
                duration_ms = duration.as_millis() as u64,
                "export_method_completed"
            );

            return Ok(ExportStats {
                rows_exported: row_count,
                rows_skipped: 0,
                duration_secs: duration.as_secs_f64(),
                file_size_bytes: file_size,
                db_read_time_secs: duration.as_secs_f64(),
                io_write_time_secs: 0.0,
                avg_row_size_bytes: avg_row_size,
                output_file: self.config.output_file.clone(),
            });
        }

        trace!(method = "stream_export", "export_method_selected");

        // Fallback to traditional stream_query
        let db_start = Instant::now();
        let (rows, skipped, io_write_time) = {
            let mut sink = ExportSink::new(&self.config)?;
            if let Err(e) = db.stream_query(&self.config.query, &mut sink) {
                error!(error = %e, "stream_query_failed");
                return Err(e);
            }
            sink.finish()?;
            (
                sink.rows_exported,
                sink.rows_skipped,
                sink.io_write_time_secs,
            )
        };
        let db_read_time = db_start.elapsed().as_secs_f64();

        let duration = start_time.elapsed();
        let file_size = std::fs::metadata(&self.config.output_file)?.len();
        let avg_row_size = if rows > 0 {
            file_size as f64 / rows as f64
        } else {
            0.0
        };

        Ok(ExportStats {
            rows_exported: rows,
            rows_skipped: skipped,
            duration_secs: duration.as_secs_f64(),
            file_size_bytes: file_size,
            db_read_time_secs: db_read_time,
            io_write_time_secs: io_write_time,
            avg_row_size_bytes: avg_row_size,
            output_file: self.config.output_file.clone(),
        })
    }

    fn try_direct_export(&self, db: &mut dyn Database) -> Result<(u64, u64)> {
        let file = File::create(&self.config.output_file)?;
        let mut writer: Box<dyn Write> = match self.config.compression {
            CompressionType::Gzip => Box::new(BufWriter::with_capacity(
                self.config.buffer_size,
                GzEncoder::new(file, Compression::default()),
            )),
            CompressionType::None => {
                Box::new(BufWriter::with_capacity(self.config.buffer_size, file))
            }
        };

        db.direct_export(&self.config.query, writer.as_mut(), &self.config)
    }

    fn get_delimiter(config: &ExportConfig) -> u8 {
        match config.format {
            ExportFormat::Csv => {
                if config.delimiter.len() == 1 {
                    config.delimiter.as_bytes()[0]
                } else {
                    b','
                }
            }
            ExportFormat::Tsv => b'\t',
            ExportFormat::Custom => {
                if config.delimiter.len() == 1 {
                    config.delimiter.as_bytes()[0]
                } else {
                    b','
                }
            }
        }
    }
}

struct ExportSink {
    config: ExportConfig,
    formatter: ValueFormatter,
    writer: RecordWriter,
    rows_exported: u64,
    rows_skipped: u64,
    io_write_time_secs: f64,
    query_started_at: Instant,
    last_progress_time: Instant,
}

enum RecordWriter {
    Csv(csv::Writer<Box<dyn Write>>),
    Custom {
        writer: Box<dyn Write>,
        delimiter: String,
    },
}

impl ExportSink {
    fn new(config: &ExportConfig) -> Result<Self> {
        let file = File::create(&config.output_file).context("Failed to create output file")?;

        let writer: Box<dyn Write> = match config.compression {
            CompressionType::Gzip => Box::new(BufWriter::with_capacity(
                config.buffer_size,
                GzEncoder::new(file, Compression::default()),
            )),
            CompressionType::None => Box::new(BufWriter::with_capacity(config.buffer_size, file)),
        };

        let writer = match config.format {
            ExportFormat::Custom => RecordWriter::Custom {
                writer,
                delimiter: config.delimiter.clone(),
            },
            ExportFormat::Csv | ExportFormat::Tsv => RecordWriter::Csv(
                WriterBuilder::new()
                    .delimiter(Exporter::get_delimiter(config))
                    .from_writer(writer),
            ),
        };

        Ok(Self {
            config: config.clone(),
            formatter: ValueFormatter::default(),
            writer,
            rows_exported: 0,
            rows_skipped: 0,
            io_write_time_secs: 0.0,
            query_started_at: Instant::now(),
            last_progress_time: Instant::now(),
        })
    }

    fn finish(&mut self) -> Result<()> {
        self.writer.flush()?;
        Ok(())
    }
}

impl QuerySink for ExportSink {
    fn on_columns(&mut self, columns: &[String]) -> Result<()> {
        trace!(columns = ?columns, "export_columns_received");
        if self.config.include_header {
            self.writer.write_strings(columns)?;
        }

        Ok(())
    }

    fn on_row(&mut self, values: &[DbValue]) -> Result<()> {
        let formatted_values: Vec<String> = values
            .iter()
            .map(|value| self.formatter.format(value))
            .collect();
        let io_start = Instant::now();
        let write_result = self.writer.write_strings(&formatted_values);
        self.io_write_time_secs += io_start.elapsed().as_secs_f64();

        match write_result {
            Ok(_) => {
                self.rows_exported += 1;

                if self.last_progress_time.elapsed().as_secs_f64()
                    >= self.config.progress_interval_secs as f64
                {
                    let total_elapsed = self.query_started_at.elapsed().as_secs_f64();
                    let speed = self.rows_exported as f64 / total_elapsed;
                    info!(
                        rows_exported = self.rows_exported,
                        rows_skipped = self.rows_skipped,
                        speed_rows_per_sec = speed as u64,
                        elapsed_secs = total_elapsed as u64,
                        progress_interval_secs = self.config.progress_interval_secs,
                        "export_progress"
                    );
                    self.last_progress_time = Instant::now();
                }
                Ok(())
            }
            Err(e) => {
                if self.config.skip_errors {
                    self.rows_skipped += 1;
                    tracing::warn!(
                        row_num = self.rows_exported + self.rows_skipped,
                        rows_skipped = self.rows_skipped,
                        reason = %e,
                        "export_row_skipped"
                    );
                    Ok(())
                } else {
                    error!(
                        row_num = self.rows_exported + self.rows_skipped,
                        error = %e,
                        "export_row_write_failed"
                    );
                    Err(e.into())
                }
            }
        }
    }
}

impl RecordWriter {
    fn write_strings<S>(&mut self, values: &[S]) -> Result<()>
    where
        S: AsRef<str>,
    {
        match self {
            Self::Csv(writer) => {
                writer.write_record(values.iter().map(AsRef::as_ref))?;
                Ok(())
            }
            Self::Custom { writer, delimiter } => {
                write_custom_record(writer.as_mut(), delimiter, values)?;
                Ok(())
            }
        }
    }

    fn flush(&mut self) -> Result<()> {
        match self {
            Self::Csv(writer) => {
                writer.flush()?;
                Ok(())
            }
            Self::Custom { writer, .. } => {
                writer.flush()?;
                Ok(())
            }
        }
    }
}

fn write_custom_record<S>(writer: &mut dyn Write, delimiter: &str, values: &[S]) -> Result<()>
where
    S: AsRef<str>,
{
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            writer.write_all(delimiter.as_bytes())?;
        }
        writer.write_all(value.as_ref().as_bytes())?;
    }
    writer.write_all(b"\n")?;
    Ok(())
}

pub struct ExportStats {
    pub rows_exported: u64,
    pub rows_skipped: u64,
    pub duration_secs: f64,
    pub file_size_bytes: u64,
    pub db_read_time_secs: f64,
    pub io_write_time_secs: f64,
    pub avg_row_size_bytes: f64,
    pub output_file: String,
}

impl ExportStats {
    pub fn print_summary(&self) {
        let summary = ExecutionSummary {
            target: &self.output_file,
            rows_succeeded: self.rows_exported,
            rows_failed: self.rows_skipped,
            duration_secs: self.duration_secs,
        };
        let throughput_mb_per_sec = if self.rows_exported > 0 && self.duration_secs > 0.0 {
            Some((self.file_size_bytes as f64 / 1024.0 / 1024.0) / self.duration_secs)
        } else {
            None
        };

        info!(
            status = summary.status(),
            target = summary.target,
            rows_succeeded = summary.rows_succeeded,
            rows_failed = summary.rows_failed,
            duration_ms = summary.duration_ms(),
            output = %summary.target,
            rows_exported = summary.rows_succeeded,
            rows_skipped = summary.rows_failed,
            file_size_bytes = self.file_size_bytes,
            db_read_time_ms = (self.db_read_time_secs * 1000.0).round() as u64,
            io_write_time_ms = (self.io_write_time_secs * 1000.0).round() as u64,
            avg_row_size_bytes = self.avg_row_size_bytes,
            speed_rows_per_sec = summary.rows_per_sec(),
            throughput_mb_per_sec = throughput_mb_per_sec,
            "export_summary"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::write_custom_record;

    #[test]
    fn custom_writer_keeps_quotes_unchanged() {
        let mut output = Vec::new();

        write_custom_record(&mut output, "\x03", &["1", "2", "xx\"yy\"zz", "4"])
            .expect("custom record should be written");

        assert_eq!(
            String::from_utf8(output).unwrap(),
            "1\x032\x03xx\"yy\"zz\x034\n"
        );
    }

    #[test]
    fn custom_writer_does_not_add_csv_quoting_for_headers() {
        let mut output = Vec::new();

        write_custom_record(&mut output, "\x03", &["col1", "col2", "col3", "col4"])
            .expect("header should be written");

        assert_eq!(
            String::from_utf8(output).unwrap(),
            "col1\x03col2\x03col3\x03col4\n"
        );
    }
}
