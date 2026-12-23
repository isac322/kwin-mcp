//! Progress reports of the tool call running on this thread; no-ops outside a [`scope`].

use std::cell::RefCell;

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
