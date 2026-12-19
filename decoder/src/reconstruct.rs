use crate::Error;
use chrono::{DateTime, TimeDelta, Utc};
use defmt_decoder::Location;
use defmt_parser::Level;
use opentelemetry::global::{BoxedSpan, BoxedTracer};
use opentelemetry::trace::{
    Link, Span, SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState, Tracer,
};
use opentelemetry::{Context, KeyValue};
use std::collections::HashMap;

const MAX_ACTIVE_SPANS: usize = 128;
#[cfg(test)]
const MICROS_PER_SECOND: u64 = 1_000_000;

/// One connection's clock correspondence. Device durations are monotonic;
/// absolute placement is estimated from preamble receipt, not synchronized UTC.
#[derive(Clone, Copy, Debug)]
pub struct ClockAnchor {
    pub monotonic_us: u64,
    pub received_at: DateTime<Utc>,
}
impl ClockAnchor {
    fn at(&self, micros: u64) -> Result<DateTime<Utc>, Error> {
        let delta = i128::from(micros) - i128::from(self.monotonic_us);
        let delta = i64::try_from(delta).map_err(|_| Error::Timestamp)?;
        self.received_at
            .checked_add_signed(TimeDelta::microseconds(delta))
            .ok_or(Error::Timestamp)
    }
}

#[derive(Clone, Copy)]
struct WireContext {
    trace: TraceId,
    span: SpanId,
    parent: SpanId,
}
impl WireContext {
    fn parse(message: &str) -> Option<(Self, &str)> {
        let (ids, rest) = message.strip_prefix("ctx=")?.split_once(" parent=")?;
        let (trace, span) = ids.split_once(':')?;
        let (parent, text) = rest.split_once(' ')?;
        if trace.len() != 32 || span.len() != 16 || parent.len() != 16 {
            return None;
        }
        let value = Self {
            trace: TraceId::from_hex(trace).ok()?,
            span: SpanId::from_hex(span).ok()?,
            parent: SpanId::from_hex(parent).ok()?,
        };
        if value.trace == TraceId::INVALID || value.span == SpanId::INVALID {
            return None;
        }
        Some((value, text))
    }
    fn context(self, span: SpanId) -> Context {
        Context::new().with_remote_span_context(SpanContext::new(
            self.trace,
            span,
            TraceFlags::SAMPLED,
            true,
            TraceState::default(),
        ))
    }
}

struct ActiveSpan {
    span: BoxedSpan,
    last: DateTime<Utc>,
}

pub(crate) struct Reconstruction {
    active: HashMap<(TraceId, SpanId), ActiveSpan>,
    attributes: Vec<KeyValue>,
    clock: ClockAnchor,
    tracer: BoxedTracer,
}
impl Reconstruction {
    pub(crate) fn new(
        attributes: Vec<(String, String)>,
        clock: ClockAnchor,
        tracer: BoxedTracer,
    ) -> Self {
        let mut attributes = attributes
            .into_iter()
            .map(|(k, v)| KeyValue::new(k, v))
            .collect::<Vec<_>>();
        attributes.push(KeyValue::new("telemetry.clock.source", "device_monotonic"));
        attributes.push(KeyValue::new("telemetry.clock.utc_estimated", true));
        Self {
            active: HashMap::new(),
            attributes,
            clock,
            tracer,
        }
    }

    pub(crate) fn process(
        &mut self,
        message: &str,
        micros: u64,
        level: Option<Level>,
        location: Option<&Location>,
    ) -> Result<(), Error> {
        let at = self.clock.at(micros)?;
        let Some((wire, text)) = WireContext::parse(message) else {
            console(message, level, location);
            return Ok(());
        };
        let key = (wire.trace, wire.span);
        if let Some(name) = text.strip_prefix("span_enter: ") {
            if let Some(old) = self.active.remove(&key) {
                close_incomplete(old, "duplicate_start");
            }
            if self.active.len() >= MAX_ACTIVE_SPANS {
                if let Some(oldest) = self
                    .active
                    .iter()
                    .min_by_key(|(_, s)| s.last)
                    .map(|(k, _)| *k)
                {
                    close_incomplete(self.active.remove(&oldest).unwrap(), "capacity");
                }
            }
            let (name, args) = name
                .split_once('(')
                .map_or((name, ""), |(n, a)| (n, a.trim_end_matches(')')));
            let mut attributes = self.attributes.clone();
            attributes.extend(source_attributes(location));
            attributes.push(KeyValue::new("code.function", name.to_owned()));
            if !args.is_empty() {
                attributes.push(KeyValue::new("args", args.to_owned()));
            }
            let builder = self
                .tracer
                .span_builder(name.to_owned())
                .with_trace_id(wire.trace)
                .with_span_id(wire.span)
                .with_start_time(std::time::SystemTime::from(at))
                .with_attributes(attributes);
            let parent = if wire.parent == SpanId::INVALID {
                Context::new()
            } else {
                wire.context(wire.parent)
            };
            let span = self.tracer.build_with_context(builder, &parent);
            self.active.insert(key, ActiveSpan { span, last: at });
        } else if text.starts_with("span_exit: ") {
            if let Some(mut active) = self.active.remove(&key) {
                if at < active.last {
                    close_incomplete(active, "clock_regression");
                } else {
                    active.span.end_with_timestamp(at.into());
                }
            }
        } else {
            console(text, level, location);
            let mut attributes = source_attributes(location);
            attributes.push(KeyValue::new("level", level_name(level)));
            attributes.push(KeyValue::new("device.monotonic_us", micros.to_string()));
            if let Some(active) = self.active.get_mut(&key) {
                if at < active.last {
                    return Err(Error::Timestamp);
                }
                active.last = at;
                active
                    .span
                    .add_event_with_timestamp(text.to_owned(), at.into(), attributes);
            } else {
                // No fabricated operation duration or reused wire ID. A
                // zero-duration diagnostic links the orphan to its lost span.
                let mut orphan_attributes = self.attributes.clone();
                orphan_attributes.push(KeyValue::new("telemetry.span.start_missing", true));
                let link = Link::new(
                    wire.context(wire.span).span().span_context().clone(),
                    Vec::new(),
                    0,
                );
                let builder = self
                    .tracer
                    .span_builder("telemetry.orphan_event")
                    .with_trace_id(wire.trace)
                    .with_start_time(std::time::SystemTime::from(at))
                    .with_attributes(orphan_attributes)
                    .with_links(vec![link]);
                let mut orphan = self
                    .tracer
                    .build_with_context(builder, &wire.context(wire.span));
                orphan.add_event_with_timestamp(text.to_owned(), at.into(), attributes);
                orphan.end_with_timestamp(at.into());
            }
        }
        Ok(())
    }

    pub(crate) fn interrupted(&mut self, reason: &'static str) {
        for (_, span) in self.active.drain() {
            close_incomplete(span, reason);
        }
    }
}
impl Drop for Reconstruction {
    fn drop(&mut self) {
        self.interrupted("stream_closed");
    }
}
fn close_incomplete(mut active: ActiveSpan, reason: &'static str) {
    active
        .span
        .set_attribute(KeyValue::new("telemetry.span.end_missing", true));
    active
        .span
        .set_attribute(KeyValue::new("telemetry.span.close_reason", reason));
    active.span.end_with_timestamp(active.last.into());
}
fn source_attributes(location: Option<&Location>) -> Vec<KeyValue> {
    location.map_or_else(Vec::new, |location| {
        vec![
            KeyValue::new("code.filepath", location.file.display().to_string()),
            KeyValue::new("code.lineno", location.line as i64),
            KeyValue::new("code.namespace", location.module.clone()),
        ]
    })
}
fn level_name(level: Option<Level>) -> &'static str {
    match level {
        Some(Level::Trace) => "TRACE",
        Some(Level::Debug) => "DEBUG",
        Some(Level::Warn) => "WARN",
        Some(Level::Error) => "ERROR",
        _ => "INFO",
    }
}
fn console(message: &str, level: Option<Level>, location: Option<&Location>) {
    let file = location
        .map(|l| l.file.display().to_string())
        .unwrap_or_default();
    let line = location.map_or(0, |l| l.line);
    let module = location.map_or("rp_pico", |l| l.module.as_str());
    macro_rules! emit { ($level:expr) => {
        tracing::event!(target: "device_log", $level, code_filepath = file.as_str(), code_lineno = line,
            code_namespace = module, "{}", message)
    }; }
    match level {
        Some(Level::Trace) => emit!(tracing::Level::TRACE),
        Some(Level::Debug) => emit!(tracing::Level::DEBUG),
        Some(Level::Warn) => emit!(tracing::Level::WARN),
        Some(Level::Error) => emit!(tracing::Level::ERROR),
        _ => emit!(tracing::Level::INFO),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::testing::trace::InMemorySpanExporter;
    use opentelemetry_sdk::trace::TracerProvider;

    fn fixture() -> (Reconstruction, InMemorySpanExporter, TracerProvider) {
        let exporter = InMemorySpanExporter::default();
        let provider = TracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let clock = ClockAnchor {
            monotonic_us: 20 * MICROS_PER_SECOND,
            received_at: DateTime::from_timestamp(1_700_000_020, 0).unwrap(),
        };
        (
            Reconstruction::new(
                vec![],
                clock,
                BoxedTracer::new(Box::new(provider.tracer("test"))),
            ),
            exporter,
            provider,
        )
    }
    fn record(span: u64, parent: u64, body: &str) -> String {
        format!("ctx=42424242424242424242424242424242:{span:016x} parent={parent:016x} {body}")
    }
    #[test]
    fn buffered_and_interleaved_records_preserve_names_ids_parents_and_device_times() {
        let (mut decoder, exporter, _provider) = fixture();
        decoder
            .process(
                &record(1, 0, "span_enter: device.boot"),
                0,
                Some(Level::Info),
                None,
            )
            .unwrap();
        decoder
            .process(
                &record(2, 1, "span_enter: network.connect"),
                100,
                Some(Level::Info),
                None,
            )
            .unwrap();
        decoder
            .process(
                &record(3, 1, "span_enter: state.restore"),
                200,
                Some(Level::Info),
                None,
            )
            .unwrap();
        decoder
            .process(
                &record(2, 1, "network ready"),
                12_000_000,
                Some(Level::Info),
                None,
            )
            .unwrap();
        decoder
            .process(
                &record(2, 1, "span_exit: network.connect"),
                12_000_100,
                Some(Level::Info),
                None,
            )
            .unwrap();
        decoder
            .process(
                &record(3, 1, "span_exit: state.restore"),
                12_000_200,
                Some(Level::Info),
                None,
            )
            .unwrap();
        decoder
            .process(
                &record(1, 0, "span_exit: device.boot"),
                14_000_000,
                Some(Level::Info),
                None,
            )
            .unwrap();
        let spans = exporter.get_finished_spans().unwrap();
        let network = spans.iter().find(|s| s.name == "network.connect").unwrap();
        assert_eq!(network.span_context.span_id(), SpanId::from(2));
        assert_eq!(network.parent_span_id, SpanId::from(1));
        assert_eq!(
            network
                .end_time
                .duration_since(network.start_time)
                .unwrap()
                .as_micros(),
            12_000_000
        );
        assert_eq!(
            network.events.events[0]
                .timestamp
                .duration_since(network.start_time)
                .unwrap()
                .as_micros(),
            11_999_900
        );
        assert!(spans.iter().all(|s| s.span_context.trace_id()
            == TraceId::from_hex("42424242424242424242424242424242").unwrap()));
        assert_eq!(spans.len(), 3);
    }
    #[test]
    fn missing_exit_ends_at_last_device_event_not_disconnect_time() {
        let (mut decoder, exporter, _provider) = fixture();
        decoder
            .process(
                &record(1, 0, "span_enter: ota.stage_image"),
                10,
                Some(Level::Info),
                None,
            )
            .unwrap();
        decoder
            .process(&record(1, 0, "interrupted"), 20, Some(Level::Warn), None)
            .unwrap();
        drop(decoder);
        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(
            spans[0]
                .end_time
                .duration_since(spans[0].start_time)
                .unwrap()
                .as_micros(),
            10
        );
        assert!(spans[0]
            .attributes
            .contains(&KeyValue::new("telemetry.span.end_missing", true)));
        assert!(spans[0].events.events[0]
            .attributes
            .contains(&KeyValue::new("level", "WARN")));
    }
    #[test]
    fn orphan_events_never_invent_a_long_running_operation_or_reuse_wire_id() {
        let (mut decoder, exporter, _provider) = fixture();
        decoder
            .process(&record(8, 0, "missing start"), 100, None, None)
            .unwrap();
        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans[0].name, "telemetry.orphan_event");
        assert_eq!(spans[0].start_time, spans[0].end_time);
        assert_ne!(spans[0].span_context.span_id(), SpanId::from(8));
        assert_eq!(
            spans[0].links.links[0].span_context.span_id(),
            SpanId::from(8)
        );
    }
    #[test]
    fn active_span_memory_is_bounded_and_evictions_are_explicit() {
        let (mut decoder, exporter, _provider) = fixture();
        for id in 1..=MAX_ACTIVE_SPANS as u64 + 1 {
            decoder
                .process(&record(id, 0, "span_enter: operation"), id, None, None)
                .unwrap();
        }
        assert_eq!(decoder.active.len(), MAX_ACTIVE_SPANS);
        assert!(exporter.get_finished_spans().unwrap()[0]
            .attributes
            .contains(&KeyValue::new("telemetry.span.close_reason", "capacity")));
    }
}
