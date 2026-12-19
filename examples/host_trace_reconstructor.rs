//! Decode a raw defmt stream using its producing ELF and a recorded clock
//! anchor, not rendered console lines. Arguments: ELF, anchor monotonic-us,
//! anchor UTC Unix-us. The anchor comes from the transport handshake.
use opentelemetry::{global::BoxedTracer, trace::TracerProvider as _};
use opentelemetry_sdk::trace::TracerProvider;
use std::io::{self, Read};
use tracing_defmt_decoder::{ClockAnchor, TraceDecoder};

const READ_CHUNK_BYTES: usize = 4096;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let elf = args.next().ok_or("expected ELF path")?;
    let monotonic_us = args
        .next()
        .ok_or("expected anchor monotonic microseconds")?
        .parse()?;
    let unix_us = args
        .next()
        .ok_or("expected anchor UTC Unix microseconds")?
        .parse()?;
    if args.next().is_some() {
        return Err("unexpected argument".into());
    }
    let clock = ClockAnchor {
        monotonic_us,
        received_at: std::time::UNIX_EPOCH
            .checked_add(std::time::Duration::from_micros(unix_us))
            .ok_or("anchor out of range")?
            .into(),
    };
    tracing_subscriber::fmt().with_writer(io::stderr).init();
    let provider = TracerProvider::builder()
        .with_simple_exporter(opentelemetry_stdout::SpanExporter::default())
        .build();
    let decoder = TraceDecoder::new(&std::fs::read(elf)?)?;
    let mut stream = decoder.new_stream_with_attributes(
        Vec::new(),
        clock,
        BoxedTracer::new(Box::new(provider.tracer("device"))),
    );
    let mut bytes = [0u8; READ_CHUNK_BYTES];
    let mut input = io::stdin().lock();
    loop {
        let n = input.read(&mut bytes)?;
        if n == 0 {
            break;
        }
        stream.process(&bytes[..n])?;
    }
    drop(stream);
    for result in provider.force_flush() {
        result?;
    }
    Ok(())
}
