#![no_std]

//! A tracing-compatible facade for defmt.
//!
//! This crate provides macros that mimic the `tracing` crate's API but expand to `defmt` macros.
//! This allows using `defmt`'s efficient logging with code written for `tracing` (mostly).

#[cfg(feature = "std")]
extern crate std;

pub use defmt;
pub use tracing_defmt_macros::{debug, error, info, instrument, isolate, trace, warn};

pub mod context;

/// Wrapper types to support `tracing::field::debug` and `tracing::field::display`.
pub mod field {
    /// A wrapper that implements `defmt::Format` using `core::fmt::Debug`.
    pub struct DebugValue<T>(pub T);

    impl<T: core::fmt::Debug> defmt::Format for DebugValue<T> {
        fn format(&self, fmt: defmt::Formatter) {
            // Use Debug2Format to use the Debug implementation
            defmt::write!(fmt, "{}", defmt::Debug2Format(&self.0))
        }
    }

    /// Wraps a value to be formatted via `Debug`.
    pub fn debug<T>(t: T) -> DebugValue<T> {
        DebugValue(t)
    }

    /// A wrapper that implements `defmt::Format` using `core::fmt::Display`.
    pub struct DisplayValue<T>(pub T);

    impl<T: core::fmt::Display> defmt::Format for DisplayValue<T> {
        fn format(&self, fmt: defmt::Formatter) {
            // Use Display2Format to use the Display implementation
            defmt::write!(fmt, "{}", defmt::Display2Format(&self.0))
        }
    }

    /// Wraps a value to be formatted via `Display`.
    pub fn display<T>(t: T) -> DisplayValue<T> {
        DisplayValue(t)
    }
}

/// Describes the level of verbosity of a span or event.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Designates very serious errors.
    Error = 1,
    /// Designates hazardous situations.
    Warn = 2,
    /// Designates useful information.
    Info = 3,
    /// Designates lower priority information.
    Debug = 4,
    /// Designates very low priority, often extremely verbose, information.
    Trace = 5,
}

impl Level {
    pub const TRACE: Self = Self::Trace;
    pub const DEBUG: Self = Self::Debug;
    pub const INFO: Self = Self::Info;
    pub const WARN: Self = Self::Warn;
    pub const ERROR: Self = Self::Error;
}

// Initial placeholder for `event!` which tracing uses extensively.
#[macro_export]
macro_rules! event {
    (target: $target:expr, $lvl:expr, $($args:tt)*) => {
        // We currently ignore target
        $crate::event!($lvl, $($args)*)
    };
    ($lvl:expr, $($args:tt)*) => {
        match $lvl {
            $crate::Level::Error => $crate::error!($($args)*),
            $crate::Level::Warn => $crate::warn!($($args)*),
            $crate::Level::Info => $crate::info!($($args)*),
            $crate::Level::Debug => $crate::debug!($($args)*),
            $crate::Level::Trace => $crate::trace!($($args)*),
        }
    };
}

/// A Span to satisfy the tracing API and track contexts.
#[derive(Clone, Debug)]
pub struct Span {
    pub context: Option<crate::context::TraceContext>,
    pub name: &'static str,
}

impl Span {
    pub fn none() -> Self {
        Span {
            context: None,
            name: "none",
        }
    }

    pub fn current() -> Self {
        Span {
            context: crate::context::get_active(),
            name: "current",
        }
    }

    pub fn new(name: &'static str) -> Self {
        let parent = crate::context::get_active();
        let context = match parent {
            Some(p) => p.child(),
            None => crate::context::TraceContext::new_root(),
        };
        Span {
            context: Some(context),
            name,
        }
    }

    /// Begin an operation without changing the ambient context. Dropping the
    /// returned owner ends it, including cancellation and early returns.
    pub fn start(&self) -> StartedSpan {
        if let Some(ctx) = self.context {
            defmt::info!(
                "ctx={:016x}{:016x}:{:016x} parent={:016x} span_enter: {=str}",
                ctx.trace_id_high(),
                ctx.trace_id_low(),
                ctx.span_id_u64(),
                ctx.parent_span_id_u64(),
                self.name
            );
        }
        StartedSpan {
            context: self.context,
            name: self.name,
        }
    }

    /// Across await, use an isolated task or an instrumented future: a bare
    /// guard is not task-local.
    pub fn enter(&self) -> Entered {
        let started = self.start();
        Entered {
            _guard: self.context.map(crate::context::EnterGuard::new),
            _started: started,
        }
    }

    pub fn record(&self, _field: &str, _value: &dyn core::fmt::Debug) -> &Self {
        self
    }

    pub fn is_disabled(&self) -> bool {
        false
    }

    pub fn is_none(&self) -> bool {
        self.context.is_none()
    }

    pub fn in_scope<F, T>(&self, f: F) -> T
    where
        F: FnOnce() -> T,
    {
        let _entered = self.enter();
        f()
    }
}

pub struct Entered {
    _guard: Option<crate::context::EnterGuard>,
    _started: StartedSpan,
}

/// Owns a started span without holding an ambient context guard.
pub struct StartedSpan {
    pub context: Option<crate::context::TraceContext>,
    name: &'static str,
}

impl Drop for StartedSpan {
    fn drop(&mut self) {
        if let Some(ctx) = self.context {
            defmt::info!(
                "ctx={:016x}{:016x}:{:016x} parent={:016x} span_exit: {=str}",
                ctx.trace_id_high(),
                ctx.trace_id_low(),
                ctx.span_id_u64(),
                ctx.parent_span_id_u64(),
                self.name
            );
        }
    }
}

#[macro_export]
macro_rules! span {
    (target: $target:expr, $lvl:expr, $name:expr $(, $($args:tt)*)?) => {
        $crate::Span::new($name)
    };
    ($lvl:expr, $name:expr $(, $($args:tt)*)?) => {
        $crate::Span::new($name)
    };
}

#[macro_export]
macro_rules! trace_span {
    ($($args:tt)*) => {
        $crate::span!($crate::Level::Trace, $($args)*)
    };
}

#[macro_export]
macro_rules! debug_span {
    ($($args:tt)*) => {
        $crate::span!($crate::Level::Debug, $($args)*)
    };
}

#[macro_export]
macro_rules! info_span {
    ($($args:tt)*) => {
        $crate::span!($crate::Level::Info, $($args)*)
    };
}

#[macro_export]
macro_rules! warn_span {
    ($($args:tt)*) => {
        $crate::span!($crate::Level::Warn, $($args)*)
    };
}

#[macro_export]
macro_rules! error_span {
    ($($args:tt)*) => {
        $crate::span!($crate::Level::Error, $($args)*)
    };
}
