use anyhow::Result;
use chrono::Local;
use std::fmt as stdfmt;
use tracing::{Event, Subscriber};
use tracing_subscriber::fmt::format::{FormatEvent, FormatFields, Writer};
use tracing_subscriber::fmt::{FmtContext, FormattedFields, layer as fmt_layer};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{EnvFilter, field::Visit, layer::SubscriberExt, util::SubscriberInitExt};

/// Common fields for completed transfers. Keep connection settings, input data
/// and SQL out of the summary.
pub(crate) struct ExecutionSummary<'a> {
    pub target: &'a str,
    pub rows_succeeded: u64,
    pub rows_failed: u64,
    pub duration_secs: f64,
}

impl ExecutionSummary<'_> {
    pub fn status(&self) -> &'static str {
        if self.rows_failed == 0 {
            "success"
        } else {
            "partial"
        }
    }

    pub fn duration_ms(&self) -> u64 {
        (self.duration_secs * 1000.0).round() as u64
    }

    pub fn rows_per_sec(&self) -> Option<f64> {
        (self.duration_secs > 0.0).then(|| self.rows_succeeded as f64 / self.duration_secs)
    }
}

struct LogFormatter {
    tag: Option<String>,
}

struct EventFieldVisitor {
    message: Option<String>,
    fields: Vec<String>,
}

impl EventFieldVisitor {
    fn new() -> Self {
        Self {
            message: None,
            fields: Vec::new(),
        }
    }
}

impl Visit for EventFieldVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        } else if !should_skip_field(field.name()) {
            self.fields.push(format!(r#"{}="{}""#, field.name(), value));
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            if self.message.is_none() {
                self.message = Some(format!("{value:?}"));
            }
        } else if !should_skip_field(field.name()) {
            self.fields.push(format!("{}={value:?}", field.name()));
        }
    }
}

const SKIP_FIELDS: &[&str] = &[
    "log.file",
    "log.line",
    "log.module_path",
    "code.filepath",
    "code.lineno",
];

fn should_skip_field(name: &str) -> bool {
    SKIP_FIELDS.contains(&name)
}

impl<S, N> FormatEvent<S, N> for LogFormatter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'writer> FormatFields<'writer> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> stdfmt::Result {
        write!(
            writer,
            "{} {:>5}",
            Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
            event.metadata().level(),
        )?;

        if let Some(tag) = &self.tag {
            write!(writer, " [{}]", tag)?;
        }

        write!(writer, " {}", event.metadata().target())?;

        let mut visitor = EventFieldVisitor::new();
        event.record(&mut visitor);

        if let Some(message) = visitor.message {
            write!(writer, ": {}", message)?;
        } else {
            write!(writer, ":")?;
        }

        if !visitor.fields.is_empty() {
            write!(writer, " {}", visitor.fields.join(" "))?;
        }

        for span in ctx
            .event_scope()
            .into_iter()
            .flat_map(|scope| scope.from_root())
        {
            let ext = span.extensions();
            if let Some(fields) = ext.get::<FormattedFields<N>>() {
                if !fields.is_empty() {
                    write!(writer, " {}", fields)?;
                }
            }
        }

        writeln!(writer)
    }
}

pub fn init_tracing(log_file: Option<&str>, tag: Option<&str>, verbose: bool) -> Result<()> {
    let level = if verbose { "debug" } else { "info" };

    let env_filter = if std::env::var("RUST_LOG").is_ok() {
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level))
    } else {
        EnvFilter::new(level)
    };

    if let Some(log_path) = log_file {
        let file_appender = tracing_appender::rolling::never(
            std::path::Path::new(log_path)
                .parent()
                .unwrap_or(std::path::Path::new(".")),
            std::path::Path::new(log_path)
                .file_name()
                .unwrap_or(std::ffi::OsStr::new("export.log")),
        );

        tracing_subscriber::registry()
            .with(env_filter)
            .with(
                fmt_layer()
                    .event_format(LogFormatter {
                        tag: tag.map(ToOwned::to_owned),
                    })
                    .with_writer(file_appender)
                    .with_ansi(false),
            )
            .init();
    } else {
        tracing_subscriber::registry()
            .with(env_filter)
            .with(fmt_layer().event_format(LogFormatter {
                tag: tag.map(ToOwned::to_owned),
            }))
            .init();
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::ImportStats;
    use crate::export::ExportStats;
    use crate::import::print_import_summary;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    // Capture one event without installing a global subscriber or writing a log file.
    fn capture_summary(emit: impl FnOnce()) -> String {
        #[derive(Clone, Default)]
        struct Buffer(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for Buffer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let output = Buffer::default();
        let writer = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .event_format(LogFormatter { tag: None })
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, emit);
        String::from_utf8(output.0.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn export_summary_reports_skipped_rows_as_partial_and_keeps_export_metrics() {
        let stats = ExportStats {
            rows_exported: 3,
            rows_skipped: 1,
            duration_secs: 1.5,
            file_size_bytes: 60,
            db_read_time_secs: 1.0,
            io_write_time_secs: 0.5,
            avg_row_size_bytes: 20.0,
            output_file: "sample data.csv".into(),
        };
        let line = capture_summary(|| stats.print_summary());
        assert!(line.contains("el::export: export_summary"), "{line}");
        assert!(line.contains(r#"status="partial""#), "{line}");
        assert!(line.contains(r#"target="sample data.csv""#), "{line}");
        assert!(
            line.contains("rows_succeeded=3 rows_failed=1 duration_ms=1500"),
            "{line}"
        );
        assert!(line.contains("output=sample data.csv"), "{line}");
        assert!(line.contains("rows_exported=3 rows_skipped=1"), "{line}");
        assert!(line.contains("file_size_bytes=60"), "{line}");
        assert!(line.contains("speed_rows_per_sec=2"), "{line}");
    }

    #[test]
    fn direct_import_summary_keeps_the_qualified_target_without_a_batch_count() {
        let stats = ImportStats {
            rows_inserted: 3,
            rows_failed: 0,
            duration: Duration::from_millis(1500),
        };
        let line = capture_summary(|| print_import_summary("demo.items", &stats, 0, None));
        assert!(line.contains("el::import: import_summary"), "{line}");
        assert!(
            line.contains(r#"status="success" target="demo.items""#),
            "{line}"
        );
        assert!(
            line.contains("rows_succeeded=3 rows_failed=0 duration_ms=1500"),
            "{line}"
        );
        assert!(line.contains("table=demo.items rows_inserted=3"), "{line}");
        assert!(!line.contains("batch_count"), "{line}");
    }

    #[test]
    fn stream_import_summary_counts_input_and_session_errors_once() {
        let stats = ImportStats {
            rows_inserted: 3,
            rows_failed: 1,
            duration: Duration::from_millis(1500),
        };
        let line = capture_summary(|| print_import_summary("items", &stats, 2, Some(2)));
        assert!(
            line.contains(r#"status="partial" target="items""#),
            "{line}"
        );
        assert!(
            line.contains("rows_succeeded=3 rows_failed=3 duration_ms=1500"),
            "{line}"
        );
        assert!(
            line.contains("rows_inserted=3 batch_count=2 speed_rows_per_sec=2"),
            "{line}"
        );
    }

    #[test]
    fn empty_and_all_skipped_transfers_do_not_divide_by_zero() {
        for (failed, status) in [(0, "success"), (2, "partial")] {
            let summary = ExecutionSummary {
                target: "demo",
                rows_succeeded: 0,
                rows_failed: failed,
                duration_secs: 0.0,
            };
            assert_eq!(summary.status(), status);
            assert_eq!(summary.rows_per_sec(), None);
        }
    }
}
