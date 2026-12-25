//! Progress reports of the tool call running on this thread; no-ops outside a [`scope`]. Also
//! whether its client still waits for it.

use std::cell::RefCell;

use tokio_util::sync::CancellationToken;

pub type ReportFn = Box<dyn FnMut(f64, Option<f64>, Option<&str>) + Send>;

struct Scope {
    report: ReportFn,
    /// Raw progress of the previous report; a non-increasing value opens a phase.
    last_raw: f64,
    /// Emitted value the current phase's raw values are offset by.
    phase_base: f64,
    last_emitted: f64,
}

thread_local! {
    static SCOPE: RefCell<Option<Scope>> = const { RefCell::new(None) };
    static CANCEL: RefCell<Option<CancellationToken>> = const { RefCell::new(None) };
}

struct Reset;

impl Drop for Reset {
    fn drop(&mut self) {
        SCOPE.with_borrow_mut(|scope| *scope = None);
    }
}

/// Run `body` with its progress sent to `report`.
pub fn scope<T>(report: ReportFn, body: impl FnOnce() -> T) -> T {
    SCOPE.with_borrow_mut(|scope| {
        *scope = Some(Scope {
            report,
            last_raw: f64::NEG_INFINITY,
            phase_base: 0.0,
            last_emitted: f64::NEG_INFINITY,
        });
    });
    let _reset = Reset;
    body()
}

/// Run `body`, whose client can give it up through `token`.
pub fn cancellable<T>(token: CancellationToken, body: impl FnOnce() -> T) -> T {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            CANCEL.set(None);
        }
    }
    CANCEL.set(Some(token));
    let _clear = Clear;
    body()
}

/// Completes once the client gave up the call that runs on this thread.
pub async fn cancelled() {
    match CANCEL.with_borrow(Clone::clone) {
        Some(token) => token.cancelled_owned().await,
        None => std::future::pending().await,
    }
}

/// Whether the client gave up the call that runs on this thread.
pub fn is_cancelled() -> bool {
    CANCEL.with_borrow(|token| token.as_ref().is_some_and(CancellationToken::is_cancelled))
}

/// Emit progress. A `progress` that does not exceed the previous one starts a new phase,
/// offset by the last emitted value, because MCP requires progress to increase.
pub fn report(progress: f64, total: Option<f64>, message: Option<&str>) {
    SCOPE.with_borrow_mut(|scope| {
        let Some(scope) = scope else { return };
        if progress <= scope.last_raw {
            scope.phase_base = scope.last_emitted.max(0.0);
        }
        scope.last_raw = progress;
        let value = scope.phase_base + progress;
        if value <= scope.last_emitted {
            return;
        }
        scope.last_emitted = value;
        (scope.report)(value, total.map(|total| scope.phase_base + total), message);
    });
}
