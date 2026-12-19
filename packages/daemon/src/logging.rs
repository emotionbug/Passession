use anyhow::Result;
use serde_json::{Map, Value, json};
use std::{
    cell::Cell,
    fmt::{self, Write as _},
    io::{self, IsTerminal, Write as _},
    sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering},
    },
};
use tracing::{
    Event, Metadata, Subscriber,
    field::{Field, Visit},
    level_filters::LevelFilter,
    span::{Attributes, Id, Record},
};
use tracing_log::{AsLog, LogTracer};

static HOSTNAME: LazyLock<std::io::Result<String>> =
    LazyLock::new(|| hostname::get().map(|name| name.to_string_lossy().into_owned()));
struct Fields(Map<String, Value>);
impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().into(), json!(value));
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.0.insert(field.name().into(), json!(value));
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.insert(field.name().into(), json!(value));
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.0.insert(field.name().into(), json!(value));
    }
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.0.insert(field.name().into(), json!(value));
    }
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let text = format!("{value:?}");
        let value = if matches!(field.name(), "headers" | "req") {
            serde_json::from_str(&text).unwrap_or(Value::String(text))
        } else {
            Value::String(text)
        };
        self.0.insert(field.name().into(), value);
    }
}
fn remove_credentials(value: &mut Value) {
    if let Some(object) = value.as_object_mut() {
        for key in [
            "authorization",
            "Authorization",
            "sec-websocket-protocol",
            "Sec-WebSocket-Protocol",
        ] {
            object.remove(key);
        }
    }
}
struct Logger {
    level: LevelFilter,
    pretty: bool,
    color: bool,
}

impl Subscriber for Logger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        !metadata.is_span() && *metadata.level() <= self.level
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(self.level)
    }

    fn event(&self, event: &Event<'_>) {
        // Format before locking stderr, then emit the entire line in one write.
        thread_local! {
            static LINE: Cell<String> = const { Cell::new(String::new()) };
        }
        LINE.with(|line| {
            let mut buffer = line.take();
            if self.format_event(&mut buffer, event).is_ok() {
                let mut stderr = io::stderr().lock();
                if let Err(error) = stderr.write_all(buffer.as_bytes()) {
                    let _ = writeln!(stderr, "Failed to write daemon log event: {error}");
                }
            }
            buffer.clear();
            line.set(buffer);
        });
    }

    // Direct Span constructors bypass enabled(), even though the output
    // formats don't need span context.
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        loop {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            if id != 0 {
                return Id::from_u64(id);
            }
        }
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

impl Logger {
    fn format_event(&self, writer: &mut String, event: &Event<'_>) -> fmt::Result {
        let metadata = event.metadata();
        let mut fields = Fields(Map::new());
        event.record(&mut fields);
        let message = fields.0.remove("message").unwrap_or(Value::Null);
        let (priority, label, color) = match *metadata.level() {
            tracing::Level::TRACE => (10, "TRACE", "\x1b[90m"),
            tracing::Level::DEBUG => (20, "DEBUG", "\x1b[34m"),
            tracing::Level::INFO => (30, "INFO", "\x1b[32m"),
            tracing::Level::WARN => (40, "WARN", "\x1b[33m"),
            tracing::Level::ERROR => (50, "ERROR", "\x1b[31m"),
        };
        let mut record = Value::Object(fields.0);
        remove_credentials(&mut record);
        if let Some(headers) = record.get_mut("headers") {
            remove_credentials(headers);
        }
        if let Some(headers) = record.get_mut("req").and_then(|req| req.get_mut("headers")) {
            remove_credentials(headers);
        }
        if self.pretty {
            write!(writer, "[{}] ", chrono::Local::now().format("%H:%M:%S%.3f"))?;
            if self.color {
                write!(writer, "{color}{label}\x1b[0m")?;
            } else {
                write!(writer, "{label}")?;
            }
            write!(
                writer,
                " ({}): {}",
                metadata.target(),
                message.as_str().unwrap_or("")
            )?;
            if record.as_object().is_some_and(|object| !object.is_empty()) {
                write!(writer, " {record}")?;
            }
            writeln!(writer)
        } else {
            record["level"] = json!(priority);
            record["time"] = json!(chrono::Utc::now().timestamp_millis());
            record["pid"] = json!(std::process::id());
            record["hostname"] = json!(HOSTNAME.as_ref().expect("Logger hostname initialized"));
            record["daemonVersion"] = json!(crate::VERSION);
            record["name"] = json!(metadata.target());
            record["msg"] = message;
            writeln!(writer, "{record}")
        }
    }
}

/// Worker output is captured and rotated by its native supervisor. The source
/// worker also disables the independent logger file sink; do not write it twice.
pub fn initialize(log: &Value) -> Result<()> {
    let level = log["console"]["level"]
        .as_str()
        .or_else(|| log["level"].as_str())
        .unwrap_or("info");
    let level = match level {
        "trace" => LevelFilter::TRACE,
        "debug" => LevelFilter::DEBUG,
        "info" => LevelFilter::INFO,
        "warn" => LevelFilter::WARN,
        "error" => LevelFilter::ERROR,
        "fatal" => LevelFilter::OFF,
        _ => anyhow::bail!("Invalid daemon log level: {level}"),
    };
    let format = log["console"]["format"]
        .as_str()
        .or_else(|| log["format"].as_str())
        .unwrap_or("json");
    if !matches!(format, "json" | "pretty") {
        anyhow::bail!("Invalid daemon log format: {format}");
    }
    HOSTNAME
        .as_ref()
        .map_err(|error| anyhow::anyhow!("Cannot resolve log hostname: {error}"))?;
    tracing::subscriber::set_global_default(Logger {
        level,
        pretty: format == "pretty",
        color: io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
    })
    .map_err(|error| anyhow::anyhow!("Cannot initialize daemon logging: {error}"))?;
    LogTracer::init_with_filter(LevelFilter::current().as_log())
        .map_err(|error| anyhow::anyhow!("Cannot initialize daemon logging: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing::{Callsite, Level, metadata::Kind};

    #[test]
    fn direct_spans_have_distinct_ids_even_when_filtered() {
        let metadata = tracing::callsite! {
            name: "operation", kind: Kind::SPAN, level: Level::DEBUG, fields:
        }
        .metadata();
        let fields = metadata.fields().value_set_all(&[]);
        let logger = Logger {
            level: LevelFilter::OFF,
            pretty: false,
            color: false,
        };
        tracing::subscriber::with_default(logger, || {
            let first = tracing::Span::new_root(metadata, &fields);
            let second = tracing::Span::new(metadata, &fields);
            assert_ne!(first.id().unwrap(), second.id().unwrap());
        });
    }

    #[test]
    fn structured_request_secrets_stay_out_of_both_formats() {
        let metadata = tracing::callsite! {
            name: "request", kind: Kind::EVENT, target: "daemon::api",
            level: Level::WARN, fields: message, req, authorization
        }
        .metadata();
        let request = tracing::field::display(
            r#"{"headers":{"Sec-WebSocket-Protocol":"secret","accept":"text/plain"}}"#,
        );
        let values: [Option<&dyn tracing::field::Value>; 3] =
            [Some(&"denied"), Some(&request), Some(&"secret")];
        let fields = metadata.fields().value_set_all(&values);
        let event = Event::new(metadata, &fields);
        let mut logger = Logger {
            level: LevelFilter::ERROR,
            pretty: false,
            color: true,
        };
        assert!(!logger.enabled(metadata));
        logger.level = LevelFilter::WARN;
        assert!(logger.enabled(metadata));

        let mut line = String::new();
        logger.format_event(&mut line, &event).unwrap();
        assert!(!line.contains("secret"));
        let record: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(record["level"], 40);
        assert_eq!(record["name"], "daemon::api");
        assert_eq!(record["msg"], "denied");
        assert_eq!(record["req"]["headers"], json!({"accept": "text/plain"}));

        logger.pretty = true;
        line.clear();
        logger.format_event(&mut line, &event).unwrap();
        assert!(line.contains("\x1b[33mWARN\x1b[0m (daemon::api): denied"));
        assert!(!line.contains("secret"));
    }
}
