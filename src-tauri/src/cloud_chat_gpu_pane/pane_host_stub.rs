//! Stands in for `pane_host` where Cloud Chat has no pane host, which is every
//! platform but Linux (items.id=706, decisions.id=874).
//!
//! SCAFFOLDING: it must not ship in R1. build.rs refuses a release-profile build
//! for these platforms (`build_gate::require_pane_host`). The real hosts replace
//! it (items.id=941 and the per-platform build items).
//!
//! CEF is never started here, so `bootstrap::cef_available()` is false and
//! `bootstrap::ensure_cef_available()` gives the pane commands their error before
//! they reach any of these. They do nothing.

use std::sync::Arc;

use crate::cloud_chat_gpu_pane::nav_hosts::HostSet;
use crate::cloud_chat_gpu_pane::site_data::Tracker;
use crate::cloud_chat_gpu_pane::PaneKey;
use crate::commands::cloud_chat_pane::PaneRectFraction;

pub use crate::cloud_chat_gpu_pane::pane_command::PaneCommand;

pub fn dispatch(_command: PaneCommand) {}

pub fn open(_key: PaneKey, _url: String, _login_hosts: Arc<HostSet>) -> Result<(), String> {
    Ok(())
}

pub fn popups() -> Vec<(PaneKey, PaneRectFraction)> {
    Vec::new()
}

pub fn unloaded() -> Vec<PaneKey> {
    Vec::new()
}

pub fn report_webview_scale(_device_pixel_ratio: f64) {}

pub fn queue_draw() {}

pub fn clear_site_data_all(_tracker: &Arc<Tracker>) -> Option<Vec<String>> {
    None
}

pub fn close_all_panes() {}

pub fn wait_for_browsers_closed(_bound: std::time::Duration) -> usize {
    0
}
