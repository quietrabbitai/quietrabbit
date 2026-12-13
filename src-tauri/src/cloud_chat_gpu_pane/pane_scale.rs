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

/// A position or distance in QR's webview CSS pixels, as the frontend
/// forwards it from a pane's or popup's hit layer, in view coordinates (pane
/// buffer pixels). Page zoom does not change view coordinates.
pub(crate) fn css_to_view(x: f64, y: f64, k: f64) -> (f64, f64) {
    (x * k, y * k)
}

/// A popup's width or height in view pixels, from a size in CSS pixels (the
/// unit of `window.open`'s features).
pub(crate) fn popup_extent(css: u32, k: f64) -> u32 {
    (f64::from(css) * k).round() as u32
}

/// Chromium's page zoom factor is `1.2 ^ level`.
const ZOOM_FACTOR_PER_LEVEL: f64 = 1.2;
/// Chromium 158.0.8127.108's page zoom limits, `kMinimumBrowserZoomFactor` and
/// `kMaximumBrowserZoomFactor` (third_party/blink/common/page/page_zoom.cc).
/// The renderer clamps the level to them (`WebViewImpl::ClampZoomLevel`);
/// `SetZoomLevel` in the browser process does not. Re-check on a CEF bump.
const MIN_PAGE_ZOOM_FACTOR: f64 = 0.25;
const MAX_PAGE_ZOOM_FACTOR: f64 = 5.0;

fn level_of(factor: f64) -> f64 {
    factor.ln() / ZOOM_FACTOR_PER_LEVEL.ln()
}

/// The zoom level CEF is given: the user's own level plus the level that
/// carries `k`, held inside Chromium's limits.
pub(crate) fn effective_zoom_level(user_level: f64, k: f64) -> f64 {
    (user_level + level_of(k)).clamp(
        level_of(MIN_PAGE_ZOOM_FACTOR),
        level_of(MAX_PAGE_ZOOM_FACTOR),
    )
}

/// One user zoom step. The result stays inside both the caller's range and
/// what Chromium can show at this `k`, so no key press is spent on a level
/// that looks the same as the one before. A level left outside that range by a
/// change of `k` is pulled in first.
pub(crate) fn step_user_level(
    current: f64,
    delta: f64,
    k: f64,
    (user_min, user_max): (f64, f64),
) -> f64 {
    let lowest = user_min.max(level_of(MIN_PAGE_ZOOM_FACTOR) - level_of(k));
    let highest = user_max.min(level_of(MAX_PAGE_ZOOM_FACTOR) - level_of(k));
    (current.clamp(lowest, highest) + delta).clamp(lowest, highest)
}

/// Which panes need their page zoom applied. Applying is needed when a pane
/// (or its popup) has loaded a page, because Chromium keeps zoom per host and
/// drops a level set before a page has committed, and for every pane when `k`
/// changes.
#[derive(Default)]
pub(crate) struct ZoomSync {
    applied_k: Option<f64>,
}

impl ZoomSync {
    /// The keys to apply now: all of `open` if `k` changed since the last
    /// call, otherwise the open ones among `loaded`, each once.
    pub(crate) fn due<K: Clone + PartialEq>(&mut self, k: f64, loaded: &[K], open: &[K]) -> Vec<K> {
        if self.applied_k != Some(k) {
            self.applied_k = Some(k);
            return open.to_vec();
        }
        open.iter()
            .filter(|key| loaded.contains(key))
            .cloned()
            .collect()
    }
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
    fn a_css_position_maps_to_view_pixels_by_k() {
        assert_eq!(css_to_view(100.0, 40.0, 1.0), (100.0, 40.0));
        assert_eq!(css_to_view(100.0, 40.0, 2.0), (200.0, 80.0));
        // XWayland at 110%: GTK's factor is 1, the webview's is 1.1.
        let (x, y) = css_to_view(703.0, 178.0, 1.1);
        close(x, 773.3);
        close(y, 195.8);
        // A scroll delta keeps its sign.
        assert_eq!(css_to_view(0.0, -120.0, 2.0), (0.0, -240.0));
    }

    #[test]
    fn a_popup_extent_is_scaled_and_rounded() {
        assert_eq!(popup_extent(480, 1.0), 480);
        assert_eq!(popup_extent(480, 2.0), 960);
        assert_eq!(popup_extent(641, 1.1), 705);
        assert_eq!(popup_extent(u32::MAX, 2.0), u32::MAX);
    }

    /// pane_host's user zoom range.
    const USER: (f64, f64) = (-6.0, 6.0);

    fn factor(level: f64) -> f64 {
        ZOOM_FACTOR_PER_LEVEL.powf(level)
    }

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "{a} != {b}");
    }

    #[test]
    fn the_effective_factor_is_k_times_the_user_factor() {
        for k in [1.0, 1.1, 2.0, 3.0] {
            close(factor(effective_zoom_level(0.0, k)), k);
        }
        close(factor(effective_zoom_level(2.5, 2.0)), 2.0 * factor(2.5));
    }

    #[test]
    fn at_k_1_the_effective_level_is_the_user_level() {
        close(effective_zoom_level(0.0, 1.0), 0.0);
        close(effective_zoom_level(-3.5, 1.0), -3.5);
    }

    #[test]
    fn the_effective_level_stops_at_chromiums_limits() {
        close(factor(effective_zoom_level(6.0, 2.0)), 5.0);
        close(factor(effective_zoom_level(6.0, 3.0)), 5.0);
        close(factor(effective_zoom_level(-20.0, 1.0)), 0.25);
    }

    #[test]
    fn a_step_never_goes_past_what_k_can_show() {
        let mut level = 0.0;
        for _ in 0..30 {
            level = step_user_level(level, 0.5, 2.0, USER);
        }
        close(factor(level), 2.5);
        // One press back from the top is visible straight away.
        let back = step_user_level(level, -0.5, 2.0, USER);
        close(level - back, 0.5);
    }

    #[test]
    fn at_k_1_the_users_own_range_applies() {
        close(step_user_level(5.8, 0.5, 1.0, USER), 6.0);
        close(step_user_level(-5.8, -0.5, 1.0, USER), -6.0);
    }

    #[test]
    fn a_level_left_out_of_range_by_a_new_k_is_pulled_in_before_the_step() {
        // 6.0 was reachable at k=1; at k=2 the top is 2.5x.
        let level = step_user_level(6.0, -0.5, 2.0, USER);
        close(level, level_of(2.5) - 0.5);
    }

    #[test]
    fn the_first_sync_covers_every_open_pane() {
        let mut sync = ZoomSync::default();
        assert_eq!(sync.due(2.0, &[], &["a", "b"]), ["a", "b"]);
    }

    #[test]
    fn an_unchanged_k_covers_only_loaded_panes() {
        let mut sync = ZoomSync::default();
        sync.due(2.0, &[], &["a", "b"]);
        assert!(sync.due(2.0, &[], &["a", "b"]).is_empty());
        assert_eq!(sync.due(2.0, &["b", "b", "gone"], &["a", "b"]), ["b"]);
    }

    #[test]
    fn a_new_k_covers_every_open_pane_again() {
        let mut sync = ZoomSync::default();
        sync.due(2.0, &[], &["a", "b"]);
        assert_eq!(sync.due(1.0, &["a"], &["a", "b"]), ["a", "b"]);
        assert_eq!(sync.due(2.0, &[], &["a", "b"]), ["a", "b"]);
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
