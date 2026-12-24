use std::{
    cell::Cell,
    sync::LazyLock,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use gpui::FrameRequestSource;
use gpui_util::ResultExt;
use windows::Win32::{
    Foundation::HWND,
    Graphics::Dwm::{DWM_TIMING_INFO, DwmFlush, DwmGetCompositionTimingInfo},
    System::Performance::QueryPerformanceFrequency,
};

static QPC_TICKS_PER_SECOND: LazyLock<u64> = LazyLock::new(|| {
    let mut frequency = 0;
    // On systems that run Windows XP or later, the function will always succeed and
    // will thus never return zero.
    unsafe { QueryPerformanceFrequency(&mut frequency).unwrap() };
    frequency as u64
});

const VSYNC_INTERVAL_THRESHOLD: Duration = Duration::from_millis(1);
const DEFAULT_VSYNC_INTERVAL: Duration = Duration::from_micros(16_666); // ~60Hz
// SQLLY patch: require consecutive < 1ms DwmFlush returns before falling back to sleep().
const CONSECUTIVE_FAST_RETURN_LIMIT: u32 = 2;

pub(crate) struct VSyncProvider {
    interval: Duration,
    f: Box<dyn Fn() -> bool>,
    // SQLLY patch: count consecutive fast DwmFlush returns so a single wake near VBlank
    // does not trigger a spurious 16.666ms sleep.
    consecutive_fast_returns: Cell<u32>,
}

impl VSyncProvider {
    pub(crate) fn new() -> Self {
        let interval = get_dwm_interval()
            .context("Failed to get DWM interval")
            .log_err()
            .unwrap_or(DEFAULT_VSYNC_INTERVAL);
        let f = Box::new(|| unsafe { DwmFlush().is_ok() });
        Self {
            interval,
            f,
            // SQLLY patch
            consecutive_fast_returns: Cell::new(0),
        }
    }

    // SQLLY patch: reset consecutive fast-return tracking after the vsync thread wakes from idle.
    pub(crate) fn reset_fast_returns(&self) {
        self.consecutive_fast_returns.set(0);
    }

    pub(crate) fn wait_for_vsync(&self) -> FrameRequestSource {
        let vsync_start = Instant::now();
        let wait_succeeded = (self.f)();
        let elapsed = vsync_start.elapsed();
        // DwmFlush and DCompositionWaitForCompositorClock returns very early
        // instead of waiting until vblank when the monitor goes to sleep or is
        // unplugged (nothing to present due to desktop occlusion). We use 1ms as
        // a threshold for the duration of the wait functions and fallback to
        // Sleep() if it fails or returns early consecutively.
        // SQLLY patch: do not sleep on a single < 1ms return (e.g., waking just before VBlank);
        // only fall back to sleep when DwmFlush fails or returns < 1ms consecutively.
        if !wait_succeeded {
            self.consecutive_fast_returns.set(0);
            log::trace!("VSyncProvider::wait_for_vsync() failed");
            std::thread::sleep(self.interval);
            FrameRequestSource::LocalSchedule
        } else if elapsed < VSYNC_INTERVAL_THRESHOLD {
            let count = self.consecutive_fast_returns.get().saturating_add(1);
            self.consecutive_fast_returns.set(count);
            if count >= CONSECUTIVE_FAST_RETURN_LIMIT {
                log::trace!(
                    "VSyncProvider::wait_for_vsync() took less time than expected ({count}x)"
                );
                std::thread::sleep(self.interval);
                FrameRequestSource::LocalSchedule
            } else {
                FrameRequestSource::NativeCallback
            }
        } else {
            self.consecutive_fast_returns.set(0);
            FrameRequestSource::NativeCallback
        }
    }
}

fn get_dwm_interval() -> Result<Duration> {
    let mut timing_info = DWM_TIMING_INFO {
        cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut timing_info) }?;
    let interval = retrieve_duration(timing_info.qpcRefreshPeriod, *QPC_TICKS_PER_SECOND);
    // Check for interval values that are impossibly low. A 29 microsecond
    // interval was seen (from a qpcRefreshPeriod of 60).
    if interval < VSYNC_INTERVAL_THRESHOLD {
        Ok(retrieve_duration(
            timing_info.rateRefresh.uiDenominator as u64,
            timing_info.rateRefresh.uiNumerator as u64,
        ))
    } else {
        Ok(interval)
    }
}

#[inline]
fn retrieve_duration(counts: u64, ticks_per_second: u64) -> Duration {
    let ticks_per_microsecond = ticks_per_second / 1_000_000;
    Duration::from_micros(counts / ticks_per_microsecond)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successful_compositor_wait_reports_native_callback() {
        let provider = VSyncProvider {
            interval: Duration::ZERO,
            f: Box::new(|| {
                std::thread::sleep(VSYNC_INTERVAL_THRESHOLD * 2);
                true
            }),
            // SQLLY patch
            consecutive_fast_returns: Cell::new(0),
        };

        assert_eq!(
            provider.wait_for_vsync(),
            FrameRequestSource::NativeCallback
        );
    }

    #[test]
    fn failed_compositor_wait_reports_local_schedule_even_after_threshold() {
        let provider = VSyncProvider {
            interval: Duration::ZERO,
            f: Box::new(|| {
                std::thread::sleep(VSYNC_INTERVAL_THRESHOLD * 2);
                false
            }),
            // SQLLY patch
            consecutive_fast_returns: Cell::new(0),
        };

        assert_eq!(provider.wait_for_vsync(), FrameRequestSource::LocalSchedule);
    }

    // SQLLY patch: verify single fast DwmFlush does not spuriously sleep, while consecutive ones do.
    #[test]
    fn single_fast_return_does_not_fallback_but_consecutive_does() {
        let provider = VSyncProvider {
            interval: Duration::ZERO,
            f: Box::new(|| true),
            consecutive_fast_returns: Cell::new(0),
        };

        assert_eq!(
            provider.wait_for_vsync(),
            FrameRequestSource::NativeCallback
        );
        assert_eq!(provider.wait_for_vsync(), FrameRequestSource::LocalSchedule);
        provider.reset_fast_returns();
        assert_eq!(
            provider.wait_for_vsync(),
            FrameRequestSource::NativeCallback
        );
    }
}
