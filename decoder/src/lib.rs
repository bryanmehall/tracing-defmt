//! Decode defmt using the producing ELF, then reconstruct device-owned OTLP
//! spans. Console/assertion events remain ordinary `tracing` events; callers
//! must not attach a second OTLP layer to the `device_log` target.
mod reconstruct;
pub use reconstruct::ClockAnchor;

use defmt_decoder::{DecodeError, Location, StreamDecoder, Table};
use opentelemetry::global::BoxedTracer;
use std::collections::BTreeMap;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("Defmt decode error: {0}")]
    Defmt(#[from] DecodeError),
    #[error("Elf parsing error: {0}")]
    Elf(String),
    #[error("Missing or invalid mono_us timestamp")]
    Timestamp,
}

pub struct TraceDecoder {
    table: Table,
    locations: BTreeMap<u64, Location>,
}

impl TraceDecoder {
    pub fn new(elf_data: &[u8]) -> Result<Self, Error> {
        let table = Table::parse(elf_data)
            .map_err(|e| Error::Elf(format!("{e:?}")))?
            .ok_or_else(|| Error::Elf("No defmt table found".into()))?;
        let locations = table
            .get_locations(elf_data)
            .map_err(|e| Error::Elf(format!("Locs: {e:?}")))?;
        Ok(Self { table, locations })
    }

    pub fn new_stream_with_attributes(
        &self,
        attributes: Vec<(String, String)>,
        clock: ClockAnchor,
        tracer: BoxedTracer,
    ) -> TraceStream<'_> {
        TraceStream {
            parent: self,
            decoder: self.table.new_stream_decoder(),
            reconstruction: reconstruct::Reconstruction::new(attributes, clock, tracer),
        }
    }

    pub fn get_table_size(&self) -> usize {
        self.table.indices().count()
    }
}

pub struct TraceStream<'a> {
    parent: &'a TraceDecoder,
    decoder: Box<dyn StreamDecoder + 'a>,
    reconstruction: reconstruct::Reconstruction,
}

impl TraceStream<'_> {
    pub fn process(&mut self, data: &[u8]) -> Result<(), Error> {
        self.decoder.received(data);
        loop {
            match self.decoder.decode() {
                Ok(frame) => {
                    let timestamp = frame
                        .display_timestamp()
                        .ok_or(Error::Timestamp)?
                        .to_string();
                    let monotonic_us = timestamp
                        .strip_prefix("mono_us=")
                        .and_then(|value| value.parse().ok())
                        .ok_or(Error::Timestamp)?;
                    let location = self.parent.locations.get(&frame.index());
                    self.reconstruction.process(
                        &frame.display_message().to_string(),
                        monotonic_us,
                        frame.level(),
                        location,
                    )?;
                }
                Err(DecodeError::UnexpectedEof) => return Ok(()),
                Err(error) => {
                    // A broken raw stream cannot be attributed to an invented
                    // operation. Close partial spans at their last device time.
                    self.reconstruction.interrupted("decode_error");
                    self.decoder = self.parent.table.new_stream_decoder();
                    return Err(error.into());
                }
            }
        }
    }
}
