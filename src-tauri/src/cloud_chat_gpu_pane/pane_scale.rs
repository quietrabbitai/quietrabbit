//! The pane scale `k` (items.id=1006): how many pane buffer pixels make one
//! CSS pixel of QR's own interface. Measured on KDE: 2 on native Wayland for
//! every scale GTK3 rounds up to 2 (110% to 200%), 1 at 100%, and about 1.1
//! under XWayland at 110%, where GTK reports 1.
//!
//! The source is QR's own webview `devicePixelRatio`, sent with every
//! `set_pane_layout`. It is the one value that matches what the user sees
//! around the pane on both backends. A desktop text-size setting changes `k`
//! only if it changes that webview value.
//!
//! See `.claude/rules/cloud-chat-pane-scale.md`.

use std::sync::atomic::{AtomicU64, Ordering};

/// Reports outside this range are ignored: no real display needs them, and
/// every pane coordinate is multiplied by this value.
const MIN_SCALE: f64 = 0.5;
const MAX_SCALE: f64 = 8.0;

/// `f64` bits of the last accepted report. 0 (the bits of `0.0`) means none.
static REPORTED: AtomicU64 = AtomicU64::new(0);

fn accept(device_pixel_ratio: f64) -> Option<f64> {
    (MIN_SCALE..=MAX_SCALE)
        .contains(&device_pixel_ratio)
        .then_some(device_pixel_ratio)
}

/// Stores the webview's `devicePixelRatio`. An unusable value (not a number,
/// or out of range) leaves the previous one in place.
pub(crate) fn report_webview_scale(device_pixel_ratio: f64) {
    if let Some(k) = accept(device_pixel_ratio) {
        REPORTED.store(k.to_bits(), Ordering::Relaxed);
    }
}

fn resolve(reported_bits: u64, gtk_scale_factor: i32) -> f64 {
    accept(f64::from_bits(reported_bits)).unwrap_or_else(|| f64::from(gtk_scale_factor.max(1)))
}

/// `k` now. Before the webview's first report this is GTK's integer scale
/// factor; the frontend reports before any pane has a rect to be drawn or
/// clicked in.
pub(crate) fn current_scale(gtk_scale_factor: i32) -> f64 {
    resolve(REPORTED.load(Ordering::Relaxed), gtk_scale_factor)
}

/// How many recent view sizes a paint may match. Paints trail `view_rect` by a
/// few sizes during an interactive resize.
const SIZE_HISTORY: usize = 64;

/// items.id=1006: CEF gets a device scale factor of 1.0, so every paint
/// buffer must be a size `view_rect` reported. A buffer of any other size
/// means CEF is scaling the view, and page size and click mapping are then
/// wrong. One per render handler.
#[derive(Default)]
pub(crate) struct ViewSizeCheck {
    recent: std::collections::VecDeque<(i32, i32)>,
    warned: bool,
}

impl ViewSizeCheck {
    /// Records a size `view_rect` just returned.
    pub(crate) fn reported(&mut self, size: (i32, i32)) {
        if self.recent.back() == Some(&size) {
            return;
        }
        if self.recent.len() == SIZE_HISTORY {
            self.recent.pop_front();
        }
        self.recent.push_back(size);
    }

    /// `true` the first time a paint matches no recently reported view size.
    pub(crate) fn first_mismatch(&mut self, painted: (i32, i32)) -> bool {
        if self.warned || self.recent.is_empty() || self.recent.contains(&painted) {
            return false;
        }
        self.warned = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_display_values_are_accepted() {
        for k in [1.0, 1.1, 1.25, 2.0, 3.0] {
            assert_eq!(accept(k), Some(k));
        }
    }

    #[test]
    fn unusable_values_are_rejected() {
        for bad in [0.0, -2.0, 0.49, 8.01, f64::NAN, f64::INFINITY] {
            assert_eq!(accept(bad), None, "{bad} must be rejected");
        }
    }

    #[test]
    fn the_reported_value_wins_over_the_gtk_factor() {
        assert_eq!(resolve(1.1f64.to_bits(), 1), 1.1);
        assert_eq!(resolve(2.0f64.to_bits(), 1), 2.0);
    }

    #[test]
    fn with_no_report_the_gtk_factor_is_used() {
        assert_eq!(resolve(0, 2), 2.0);
        assert_eq!(resolve(0, 0), 1.0);
    }

    #[test]
    fn a_paint_at_a_reported_size_is_not_a_mismatch() {
        let mut check = ViewSizeCheck::default();
        check.reported((800, 600));
        check.reported((900, 600));
        assert!(!check.first_mismatch((800, 600)), "a trailing frame");
        assert!(!check.first_mismatch((900, 600)));
    }

    #[test]
    fn a_scaled_paint_is_reported_once() {
        let mut check = ViewSizeCheck::default();
        check.reported((800, 600));
        assert!(check.first_mismatch((1600, 1200)));
        assert!(!check.first_mismatch((1600, 1200)));
    }

    #[test]
    fn nothing_is_reported_before_any_view_size() {
        assert!(!ViewSizeCheck::default().first_mismatch((10, 10)));
    }

    #[test]
    fn the_history_is_bounded() {
        let mut check = ViewSizeCheck::default();
        for w in 0..=SIZE_HISTORY as i32 {
            check.reported((w + 1, 1));
        }
        assert_eq!(check.recent.len(), SIZE_HISTORY);
        assert!(check.first_mismatch((1, 1)), "the oldest size fell out");
    }

    #[test]
    fn a_rejected_report_keeps_the_previous_one() {
        // The only test that writes the shared store.
        report_webview_scale(1.25);
        report_webview_scale(f64::NAN);
        report_webview_scale(0.0);
        assert_eq!(current_scale(2), 1.25);
    }
}
