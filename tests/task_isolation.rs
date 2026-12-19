use std::future::{Future, poll_fn};
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use tracing_defmt::context::{EnterGuard, Instrument, TraceContext, get_active};

static SERIAL: Mutex<()> = Mutex::new(());
struct Noop;
impl Wake for Noop {
    fn wake(self: Arc<Self>) {}
}

#[test]
fn nested_guards_survive_yields_without_leaking_to_other_tasks() {
    let _serial = SERIAL.lock().unwrap();
    let parent = TraceContext::new_root();
    let child = parent.child();
    let other = TraceContext::new_root();
    let mut first = true;
    let mut task = pin!(
        async {
            let _nested = EnterGuard::new(child);
            poll_fn(|_| {
                assert_eq!(get_active(), Some(child));
                if std::mem::take(&mut first) {
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            })
            .await;
            assert_eq!(get_active(), Some(child));
        }
        .instrument(parent)
    );
    let waker = Waker::from(Arc::new(Noop));
    let mut cx = Context::from_waker(&waker);
    assert!(task.as_mut().poll(&mut cx).is_pending());
    assert_eq!(get_active(), None);
    let _other = EnterGuard::new(other);
    assert!(task.as_mut().poll(&mut cx).is_ready());
    assert_eq!(get_active(), Some(other));
}

#[test]
fn cancellation_drops_inner_guards_in_their_own_context() {
    let _serial = SERIAL.lock().unwrap();
    let parent = TraceContext::new_root();
    let child = parent.child();
    struct CheckDrop(TraceContext);
    impl Drop for CheckDrop {
        fn drop(&mut self) {
            assert_eq!(get_active(), Some(self.0));
        }
    }
    let mut task = Box::pin(
        async {
            let _nested = EnterGuard::new(child);
            let _check = CheckDrop(child);
            std::future::pending::<()>().await;
        }
        .instrument(parent),
    );
    let waker = Waker::from(Arc::new(Noop));
    assert!(
        task.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    assert_eq!(get_active(), None);
    drop(task);
    assert_eq!(get_active(), None);
}

#[tracing_defmt::isolate]
async fn isolated_task() {
    assert_eq!(get_active(), None);
    let _guard = EnterGuard::new(TraceContext::new_root());
    std::future::pending::<()>().await;
}

#[test]
fn isolated_task_does_not_inherit_executor_context() {
    let _serial = SERIAL.lock().unwrap();
    let caller = TraceContext::new_root();
    let _caller = EnterGuard::new(caller);
    let mut task = Box::pin(isolated_task());
    let waker = Waker::from(Arc::new(Noop));
    assert!(
        task.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    assert_eq!(get_active(), Some(caller));
    drop(task);
    assert_eq!(get_active(), Some(caller));
}

#[test]
fn unwinding_restores_the_poll_callers_context() {
    let _serial = SERIAL.lock().unwrap();
    let parent = TraceContext::new_root();
    let caller = TraceContext::new_root();
    let _caller = EnterGuard::new(caller);
    let mut task = Box::pin(
        async {
            let _nested = EnterGuard::new(parent.child());
            panic!("test panic");
        }
        .instrument(parent),
    );
    let waker = Waker::from(Arc::new(Noop));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        task.as_mut().poll(&mut Context::from_waker(&waker))
    }));
    assert!(result.is_err());
    assert_eq!(get_active(), Some(caller));
    drop(task);
    assert_eq!(get_active(), Some(caller));
}

#[cfg(feature = "std")]
#[test]
fn native_threads_do_not_share_ambient_context() {
    let _serial = SERIAL.lock().unwrap();
    let parent = TraceContext::new_root();
    let _parent = EnterGuard::new(parent);
    std::thread::spawn(|| {
        assert_eq!(get_active(), None);
        let local = TraceContext::new_root();
        let _local = EnterGuard::new(local);
        assert_eq!(get_active(), Some(local));
    })
    .join()
    .unwrap();
    assert_eq!(get_active(), Some(parent));
}

#[test]
fn allocation_restart_probe() {
    let Ok(seed) = std::env::var("TRACE_TEST_BOOT_NONCE") else {
        return;
    };
    tracing_defmt::context::init(seed.parse().unwrap());
    let restored = TraceContext {
        trace_id: [0x42; 16],
        span_id: [0x24; 8],
        parent_span_id: [0; 8],
        trace_flags: 1,
    };
    for _ in 0..4 {
        let child = restored.child();
        assert_eq!(child.trace_id, restored.trace_id);
        assert_eq!(child.parent_span_id, restored.span_id);
        assert_ne!(child.span_id, [0; 8]);
        println!("ALLOCATED={:016x}", child.span_id_u64());
    }
}

#[test]
fn restored_trace_gets_distinct_children_in_different_process_boots() {
    fn boot(seed: &str) -> Vec<String> {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "allocation_restart_probe", "--nocapture"])
            .env("TRACE_TEST_BOOT_NONCE", seed)
            .output()
            .unwrap();
        assert!(result.status.success());
        String::from_utf8(result.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("ALLOCATED=").map(str::to_owned))
            .collect()
    }
    let a = boot("111111111");
    let b = boot("999999999");
    assert_eq!(a.len(), 4);
    assert_eq!(b.len(), 4);
    assert!(a.iter().all(|id| !b.contains(id)));
}
