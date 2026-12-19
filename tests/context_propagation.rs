//! Interoperability uses the real facade context and the standard OTel W3C
//! propagator, rather than a second mocked context implementation.
use opentelemetry::propagation::{Extractor, Injector, TextMapPropagator};
use opentelemetry::trace::{SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use std::collections::HashMap;
use tracing_defmt::context::TraceContext;

struct Headers(HashMap<String, String>);
impl Injector for Headers {
    fn set(&mut self, key: &str, value: String) {
        self.0.insert(key.into(), value);
    }
}
impl Extractor for Headers {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }
    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(String::as_str).collect()
    }
}
fn sdk_context(context: TraceContext) -> opentelemetry::Context {
    opentelemetry::Context::new().with_remote_span_context(SpanContext::new(
        TraceId::from_bytes(context.trace_id),
        SpanId::from_bytes(context.span_id),
        TraceFlags::new(context.trace_flags),
        true,
        TraceState::default(),
    ))
}

#[test]
fn real_device_context_is_readable_by_the_w3c_propagator() {
    let device = TraceContext::new_root();
    let mut headers = Headers(HashMap::new());
    headers.set(
        "traceparent",
        format!(
            "00-{:016x}{:016x}-{:016x}-{:02x}",
            device.trace_id_high(),
            device.trace_id_low(),
            device.span_id_u64(),
            device.trace_flags
        ),
    );
    let host = TraceContextPropagator::new().extract(&headers);
    assert_eq!(
        host.span().span_context().trace_id().to_bytes(),
        device.trace_id
    );
    assert_eq!(
        host.span().span_context().span_id().to_bytes(),
        device.span_id
    );
    assert!(host.span().span_context().is_remote());
}

#[test]
fn propagated_context_parents_real_device_children() {
    let host = TraceContext::new_root();
    let mut headers = Headers(HashMap::new());
    let propagator = TraceContextPropagator::new();
    propagator.inject_context(&sdk_context(host), &mut headers);
    let extracted = propagator.extract(&headers);
    let parent = extracted.span().span_context().clone();
    let restored = TraceContext {
        trace_id: parent.trace_id().to_bytes(),
        span_id: parent.span_id().to_bytes(),
        parent_span_id: [0; 8],
        trace_flags: parent.trace_flags().to_u8(),
    };
    let child = restored.child();
    assert_eq!(child.trace_id, host.trace_id);
    assert_eq!(child.parent_span_id, host.span_id);
    assert_ne!(child.span_id, host.span_id);
}

#[test]
fn device_children_preserve_trace_and_record_the_actual_parent() {
    let a = TraceContext::new_root();
    let b = a.child();
    let c = b.child();
    assert_eq!(c.trace_id, a.trace_id);
    assert_eq!(b.parent_span_id, a.span_id);
    assert_eq!(c.parent_span_id, b.span_id);
    assert_ne!(a.span_id, b.span_id);
    assert_ne!(b.span_id, c.span_id);
}
