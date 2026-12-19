use core::cell::Cell;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};
use critical_section::Mutex;
use pin_project_lite::pin_project;

/// The W3C OpenTelemetry Trace Context.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TraceContext {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub parent_span_id: [u8; 8],
    pub trace_flags: u8,
}

// A zero-allocation global registry.
// Cell allows mutability inside the Mutex without &mut references.
#[cfg(not(feature = "std"))]
static ACTIVE_CONTEXT: Mutex<Cell<Option<TraceContext>>> = Mutex::new(Cell::new(None));
#[cfg(feature = "std")]
std::thread_local! {
    static ACTIVE_CONTEXT: Cell<Option<TraceContext>> = const { Cell::new(None) };
}
static NEXT_TRACE_ID: Mutex<Cell<u64>> = Mutex::new(Cell::new(1));
static NEXT_SPAN_ID: Mutex<Cell<u64>> = Mutex::new(Cell::new(1));
static SEED: Mutex<Cell<u64>> = Mutex::new(Cell::new(0));

/// Initialize once, before creating spans, with a fresh hardware-random boot
/// nonce. Both trace and span allocation depend on it, including children of
/// a trace restored from a previous boot. Uniqueness between boots is
/// probabilistic, not a persistent allocation guarantee.
pub fn init(seed: u64) {
    critical_section::with(|cs| {
        SEED.borrow(cs).set(seed.max(1));
        NEXT_TRACE_ID.borrow(cs).set(1);
        NEXT_SPAN_ID.borrow(cs).set(seed.max(1));
    });
}

/// The boot nonce used to identify this monotonic-clock epoch.
pub fn boot_id() -> u64 {
    critical_section::with(|cs| SEED.borrow(cs).get())
}

fn next_span_id() -> [u8; 8] {
    critical_section::with(|cs| {
        let cell = NEXT_SPAN_ID.borrow(cs);
        let value = cell.get().max(1);
        cell.set(value.wrapping_add(1).max(1));
        value.to_be_bytes()
    })
}

impl TraceContext {
    pub fn new_root() -> Self {
        let trace_id_half = critical_section::with(|cs| {
            let cell = NEXT_TRACE_ID.borrow(cs);
            let val = cell.get();
            cell.set(val.wrapping_add(1));
            val
        });

        let seed = critical_section::with(|cs| SEED.borrow(cs).get());

        let mut trace_id = [0u8; 16];
        trace_id[..8].copy_from_slice(&seed.to_be_bytes());
        trace_id[8..].copy_from_slice(&trace_id_half.to_be_bytes());

        Self {
            trace_id,
            span_id: next_span_id(),
            parent_span_id: [0; 8],
            trace_flags: 1,
        }
    }

    pub fn child(&self) -> Self {
        Self {
            trace_id: self.trace_id,
            span_id: next_span_id(),
            parent_span_id: self.span_id,
            trace_flags: self.trace_flags,
        }
    }

    pub fn trace_id_high(&self) -> u64 {
        let mut buf = [0u8; 8];
        buf.copy_from_slice(&self.trace_id[0..8]);
        u64::from_be_bytes(buf)
    }

    pub fn trace_id_low(&self) -> u64 {
        let mut buf = [0u8; 8];
        buf.copy_from_slice(&self.trace_id[8..16]);
        u64::from_be_bytes(buf)
    }

    pub fn span_id_u64(&self) -> u64 {
        let mut buf = [0u8; 8];
        buf.copy_from_slice(&self.span_id);
        u64::from_be_bytes(buf)
    }

    pub fn parent_span_id_u64(&self) -> u64 {
        let mut buf = [0u8; 8];
        buf.copy_from_slice(&self.parent_span_id);
        u64::from_be_bytes(buf)
    }
}

#[cfg(all(feature = "cortex-m", target_arch = "arm"))]
fn is_in_isr() -> bool {
    !matches!(
        cortex_m::peripheral::SCB::vect_active(),
        cortex_m::peripheral::scb::VectActive::ThreadMode
    )
}

#[cfg(not(all(feature = "cortex-m", target_arch = "arm")))]
fn is_in_isr() -> bool {
    false
}

/// Gets the currently active TraceContext, if any.
pub fn get_active() -> Option<TraceContext> {
    if is_in_isr() {
        return None;
    }
    #[cfg(feature = "std")]
    {
        ACTIVE_CONTEXT.with(Cell::get)
    }
    #[cfg(not(feature = "std"))]
    {
        critical_section::with(|cs| ACTIVE_CONTEXT.borrow(cs).get())
    }
}
/// Sets the currently active TraceContext, returning the previous one.
pub(crate) fn set_active(ctx: Option<TraceContext>) -> Option<TraceContext> {
    #[cfg(feature = "std")]
    {
        ACTIVE_CONTEXT.with(|cell| cell.replace(ctx))
    }
    #[cfg(not(feature = "std"))]
    {
        critical_section::with(|cs| ACTIVE_CONTEXT.borrow(cs).replace(ctx))
    }
}

pin_project! {
    /// A future that maintains tracing context during `poll`.
    pub struct Instrumented<T> {
        #[pin]
        pub inner: core::mem::ManuallyDrop<T>,
        pub span_context: Option<TraceContext>,
    }

    impl<T> PinnedDrop for Instrumented<T> {
        fn drop(this: Pin<&mut Self>) {
            let this = this.project();
            // Enter the context before dropping the inner future
            let _enter = EnterGuard::replace(*this.span_context);
            // SAFETY: ManuallyDrop::drop is safe since PinnedDrop is called exactly once.
            unsafe {
                core::mem::ManuallyDrop::drop(this.inner.get_unchecked_mut());
            }
        }
    }
}

impl<T: Future> Future for Instrumented<T> {
    type Output = T::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();

        // Preserve nested guards suspended across await, while restoring the
        // caller on Pending, Ready, and unwinding. Never hold a critical section
        // while polling user code.
        let previous = set_active(*this.span_context);
        struct Restore<'a> {
            saved: &'a mut Option<TraceContext>,
            previous: Option<TraceContext>,
        }
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                *self.saved = set_active(self.previous);
            }
        }
        let _restore = Restore {
            saved: this.span_context,
            previous,
        };
        // SAFETY: pin projection retains the inner future's address.
        let inner = unsafe { this.inner.map_unchecked_mut(|v| &mut **v) };
        inner.poll(cx)
    }
}

/// Extension trait allowing futures to be instrumented with a `TraceContext`.
pub trait Instrument: Sized {
    /// Instruments this type with the provided `TraceContext`.
    fn instrument(self, span_context: TraceContext) -> Instrumented<Self> {
        self.with_context(Some(span_context))
    }

    /// Isolate a task with `None`, or propagate an explicit parent. Context
    /// changes inside the future survive its yields but never escape a poll.
    fn with_context(self, span_context: Option<TraceContext>) -> Instrumented<Self> {
        Instrumented {
            inner: core::mem::ManuallyDrop::new(self),
            span_context,
        }
    }
}

impl<T: Future> Instrument for T {}

/// A RAII guard that restores the previous `TraceContext` when dropped.
pub struct EnterGuard {
    previous: Option<TraceContext>,
}

impl EnterGuard {
    /// Enters a new trace context, saving the previous one.
    pub fn new(new_context: TraceContext) -> Self {
        Self::replace(Some(new_context))
    }

    fn replace(context: Option<TraceContext>) -> Self {
        Self {
            previous: set_active(context),
        }
    }
}

impl Drop for EnterGuard {
    fn drop(&mut self) {
        set_active(self.previous);
    }
}
