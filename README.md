# tracing-defmt

A `no_std` tracing facade for `defmt`, with a canonical ELF-based host decoder.
Firmware owns span names, identities, boundaries and monotonic event time.
The decoder preserves them in the standard OpenTelemetry SDK rather than
creating replacement span IDs or using receipt-time operation durations.

## Firmware

Initialize once before creating spans with a fresh hardware-random boot nonce:

```rust,ignore
tracing_defmt::context::init(boot_nonce);
defmt::timestamp!("mono_us={=u64}", diagnostic_monotonic_microseconds());
```

Both trace IDs and span allocation depend on this nonce. Children of a restored
trace retain its trace ID but do not restart span numbering at one on each boot.
Cross-boot uniqueness depends on fresh randomness; this is not a persistent
allocator or a cryptographic identity. Zero span IDs are never allocated.
`context::boot_id()` identifies the monotonic-clock epoch.

Set `DEFMT_LOG=info` when compiling INFO instrumentation, including tests of its
wire output. Ordinary severity filtering still applies; filtered or lost span
boundaries cannot be recovered as complete operations.

### Async execution

A bare `.enter()` guard is not task-local. Every independently polled executor
task must isolate its ambient context. Place `isolate` **before** the executor
attribute so it wraps the async body, not the generated spawn-token function:

```rust,ignore
#[tracing_defmt::isolate]
#[embassy_executor::task]
async fn worker() {
    loop {
        let _operation = tracing_defmt::info_span!("device.report").enter();
        send_report().await;
    }
}
```

Isolation does not create a lifetime-long task span. Each poll restores the
caller's context, while nested guards suspended across await remain private to
the task. Cancellation drops the inner future in its saved context. Explicit
parents cross task/message boundaries via `TraceContext` and
`context::Instrument::{instrument, with_context}`; `with_context(None)` creates
an isolated future without an inherited parent. `#[instrument]` creates a named
operation and closes it on normal return, early return, `?`, or cancellation.

The `std` feature uses thread-local ambient context for native multithreaded
hosts. Without `std`, the ambient registry supports one executor thread; it is
not a multicore task-local runtime. Enable `cortex-m` on ARM to keep exception
logs from inheriting interrupted thread context.

### Manual operations

```rust,ignore
let span = tracing_defmt::info_span!("state.restore");
let _entered = span.enter();
tracing_defmt::info!("restoring snapshot");
```

`Span::start()` instead returns a `StartedSpan` owner without changing ambient
context. Dropping that owner emits its end. This supports explicitly bounded
boot observations completed by another task, without holding a global guard
for the image's entire lifetime. Reset does not run destructors: close
pre-reset operations explicitly before flushing telemetry and requesting reset.

Manual and attribute instrumentation use the same hexadecimal context format.
Structured log fields are appended to message text; a flag such as
`durable=true` does not create persistence or a commit barrier.

## Host decoder

`tracing-defmt-decoder` is the single reconstruction implementation. The
`host_trace_reconstructor` example reads raw defmt bytes, the matching ELF and
a transport clock anchor; it does not implement a second console-text parser.

```rust,ignore
let decoder = tracing_defmt_decoder::TraceDecoder::new(&elf)?;
let mut stream = decoder.new_stream_with_attributes(
    device_attributes,
    tracing_defmt_decoder::ClockAnchor { monotonic_us, received_at },
    opentelemetry::global::tracer("rpi-pico"),
);
stream.process(&bytes)?;
```

The producer timestamps every frame as `mono_us=<integer>`. The transport
samples its monotonic clock just before sending its handshake; the receiver
records UTC on receipt, before ELF loading or queued decoding. Relative device
durations are preserved even when delivery is buffered. Absolute placement is
**estimated**, not NTP synchronization: spans carry
`telemetry.clock.utc_estimated=true` and `telemetry.clock.source=device_monotonic`.
Keep the anchor when replaying records. A new boot requires a new clock epoch.

Span IDs, parent IDs, trace IDs and operation names go directly to the SDK.
Ordinary `device_log` tracing events remain available to consoles and assertion
subscribers, including the original severity and source location. **Do not
attach a second OTLP tracing layer to that target**: device export is already
owned by the decoder's supplied tracer.

Missing starts produce explicit zero-duration `telemetry.orphan_event`
diagnostics linked to the missing span, not guessed operation names/durations.
Missing exits close at the last observed device event with
`telemetry.span.end_missing=true`, never at socket disconnect time. A stream
retains at most 128 active spans; eviction and malformed-stream interruption
are marked incomplete. This bounds decoder state, not transport durability.

## Tests

```sh
DEFMT_LOG=info cargo test --workspace --all-features
```

`tests/task_isolation.rs` exercises real futures, nested guards, cancellation,
executor isolation and span allocation in separate boot processes. Decoder
unit tests exercise its production reconstruction path and in-memory SDK
exporter: interleaving, delayed decoding, exact identities/timestamps, missing
boundaries and finite capacity. The consuming firmware repository additionally
runs actual encoder → captured bytes → producing ELF → decoder → SDK tests,
plus simulator and physical-board gates. Neither a common trace ID nor a
successful export establishes power-loss-safe logging or OTA confirmation.
