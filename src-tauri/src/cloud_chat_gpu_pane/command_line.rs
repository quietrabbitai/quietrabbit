//! What Quiet Rabbit adds to Chromium's command line, in the browser process and
//! in every CEF child (items.id=622, 646, 857, 872).
//!
//! Compiled twice: as a module of the app, and into the CEF subprocess helper
//! (src/cef_helper.rs, items.id=1010), which includes this file by path so that
//! it does not link the app library and with it WebKitGTK. Keep it free of
//! `crate::` and `super::` paths, and of every dependency but `cef` and std.

/// Chromium switches that stop the browser's own background network traffic
/// (items.id=622). On CEF 156 these switches no longer stop the component
/// updater: see COMPONENT_UPDATER_URL_SOURCE (items.id=872), which is what does.
/// A net-log of an idle CEF 151 with none of these showed
/// calls to clients2.google.com and update.googleapis.com (component
/// updater, the latter also fetching from edgedl.me.gvt1.com), plus
/// accounts.google.com, safebrowsing.googleapis.com and the
/// www.google.com AI Mode eligibility check, with no pane open and nobody
/// signed in. Page-driven traffic from a provider's own site is not covered
/// and is not meant to be.
///
/// The one call these switches do not stop is the browser's own
/// `POST accounts.google.com/ListAccounts` at startup (see GAIA_URL_OVERRIDE).
const BACKGROUND_NETWORK_SWITCHES: &[&str] = &[
    "disable-background-networking",
    "disable-component-update",
    "disable-domain-reliability",
    "no-pings",
    "disable-sync",
    "metrics-recording-only",
    "disable-default-apps",
];

/// Where the browser's own Google-account calls go (`--gaia-url`, items.id=622).
/// Chromium's `GaiaUrls` takes this as the GAIA base URL for its own fetchers.
/// With the default, an idle CEF 151 sent `POST accounts.google.com/ListAccounts`
/// once at every startup, and nothing else tried removed it: `disable-sync`, a
/// profile with `signin.allowed=false`, a seeded `gaia_cookie` report time,
/// `--incognito`, `AvoidAutoTriggerListAccountsOnStale`, several feature names.
/// Pointed at a loopback port nothing listens on, the call is refused locally
/// (a few retries with backoff, never leaving the machine) and no Google host
/// is contacted. A provider page's own sign-in (Gemini's accounts.google.com
/// pages) is page traffic, does not use this URL and still works (checked).
const GAIA_URL_OVERRIDE: &str = "http://127.0.0.1:1";

/// Where the browser's component updater sends its update checks and downloads
/// (`--component-updater=url-source=...`, items.id=872). On CEF 156 the
/// background switches above no longer stop the updater: at every startup, with
/// no pane open, the browser sent `POST update.googleapis.com/service/update2/json`
/// and then fetched a delta from `edgedl.me.gvt1.com`, with `disable-component-update`
/// and `disable-background-networking` present on the browser's command line
/// (net-log `clientInfo.command_line`; passing the same two switches on the real
/// argv changed nothing, so it is not switch timing). Chromium's component
/// updater takes its server URL from this key of the `component-updater` switch
/// (the key is in the libcef 151, 156 and 158 strings), and pointed at a loopback
/// port nothing listens on, the check is refused locally and no Google host is
/// resolved or contacted (checked on 156: startup traffic was one request to
/// 127.0.0.1:1). Same pattern as GAIA_URL_OVERRIDE. All existing switches stay.
/// On 158 (items.id=1049) a 120 s idle run made no URL request at all, and the
/// pane and popup run contacted no Google host.
const COMPONENT_UPDATER_URL_SOURCE: &str = "http://127.0.0.1:1";

/// `existing` (a comma-separated `--component-updater` value, possibly empty)
/// with any `url-source=` entry replaced by ours. Other entries keep their
/// order; ours is last and so wins.
fn merge_component_updater(existing: &str) -> String {
    let mut parts: Vec<String> = existing
        .split(',')
        .filter(|p| !p.is_empty() && !p.starts_with("url-source="))
        .map(str::to_owned)
        .collect();
    parts.push(format!("url-source={COMPONENT_UPDATER_URL_SOURCE}"));
    parts.join(",")
}

/// Size caps for the browser's caches, which live on a tmpfs (profile_dir.rs).
/// Measured with four providers open: 22 MB of cache uncapped, about 50 MB for
/// the whole profile.
pub(crate) const DISK_CACHE_SIZE_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const MEDIA_CACHE_SIZE_BYTES: u64 = 16 * 1024 * 1024;

/// Features turned off through `--disable-features`. Names were verified against
/// the libcef 151 binary's strings, and re-verified on libcef 156 (items.id=872,
/// 2026-11-07) by a different method, because 156 no longer holds them as
/// standalone strings. Chromium's feature macro now derives the name from the
/// variable, so 156 stores `kAimEnabled` and the `base::Feature` points one byte
/// into it, at `AimEnabled`. Method for any later bump: find the `k`-prefixed
/// literal in `.rodata` (a NUL-terminated `kName`), then confirm a RELATIVE
/// relocation whose addend is that literal's address plus one (the Feature's
/// name pointer). A plain `strings | grep -x Name` finds nothing and proves
/// nothing. On 156 this holds for every name below except SoftNavigationDetection.
///
/// - SoftNavigationDetection: ABSENT FROM 156 (no occurrence of the name in the
///   binary, in any form), so listing it does nothing there; ReadAnything's
///   soft-navigation observer is still compiled in. Kept, not removed, until the
///   crash is tested on 156 (items.id=872). Original reason (CEF 151): crash
///   workaround proven in items.id=192/195/196/
///   198/199/200/201. ReadAnythingSoftNavigationObserver::OnSoftNavigation()
///   calls tabs::TabInterface::GetFromContents(), null in CEF's tabless model,
///   SIGSEGV on any SPA soft navigation, and every provider QR intends to
///   embed is an SPA.
/// - AutofillServerCommunication: Autofill's server queries. Any page with a
///   form (a provider's prompt box) makes the browser GET
///   content-autofill.googleapis.com/v1/pages/..., sending Google a hash of
///   the page's form structure. Page-driven, so the background switches above
///   do not cover it.
/// - NetworkTimeServiceQuerying: the network time tracker's GET to
///   clients2.google.com/time/1/current, sent at every startup.
/// - AimEnabled, AimServerRequestOnStartupEnabled,
///   AimServerRequestOnIdentityChangeEnabled: the AI Mode eligibility service
///   (AimEligibilityService) fetches www.google.com/async/folae at every
///   startup, whatever is on screen.
/// - PreconnectToSearch (items.id=857): SearchEnginePreconnector::PreconnectDSE
///   preconnects (DNS, TCP and TLS, no HTTP request) to the default search
///   engine's origin, https://www.google.com. Page-driven: it fires on every
///   page load, popup open and popup close in a pane, so the background
///   switches above do not cover it. Name verified in the strings of the
///   libcef 151 binary (the feature and the PreconnectDSE symbol), and on 156 as
///   described above.
/// - BrowsingTopics (handoff 4 task 17): the Privacy Sandbox Topics API, which
///   lets ad scripts on a page read interest topics Chromium derives from the
///   sites visited. Off here as well as by its preference (chromium_privacy.rs),
///   so it stays off even if the preference is not applied. Verified on 156 by
///   the method above: one `kBrowsingTopics` literal, one relative relocation
///   to the name. On 158.0.7 the strings still hold `kBrowsingTopics` (twice);
///   the relocation step was not repeated (handoff 6), so the paragraph below
///   does not cover this name.
///
/// Re-verified on libcef 158.0.7 (Chromium 158.0.8127.108, items.id=1049) by the
/// same method: every name reads as it did on 156, SoftNavigationDetection
/// still absent. Three trusted-click soft navigations on a local single-page
/// app, each reported by the `soft-navigation` performance observer, did not
/// crash. The `media-cache-size` switch that `apply` adds is in neither the
/// 156 nor the 158 binary.
const DISABLED_FEATURES: &[&str] = &[
    "SoftNavigationDetection",
    "AutofillServerCommunication",
    "NetworkTimeServiceQuerying",
    "AimEnabled",
    "AimServerRequestOnStartupEnabled",
    "AimServerRequestOnIdentityChangeEnabled",
    "PreconnectToSearch",
    "BrowsingTopics",
];

/// `existing` (a comma-separated `--disable-features` value, possibly empty)
/// with each of `wanted` added once. Existing entries keep their order.
fn merge_disabled_features(existing: &str, wanted: &[&str]) -> String {
    let mut features: Vec<&str> = existing.split(',').filter(|f| !f.is_empty()).collect();
    for name in wanted {
        if !features.contains(name) {
            features.push(name);
        }
    }
    features.join(",")
}

/// Environment variable that turns on the GPU diagnostic logging switches in
/// a debug build (items.id=646). Ignored by release builds.
#[cfg(any(debug_assertions, test))]
const GPU_DIAG_ENV: &str = "QR_CEF_GPU_DIAG";

/// The opt-in is the exact value "1"; anything else, or unset, is off.
#[cfg(any(debug_assertions, test))]
fn gpu_diag_requested(value: Option<&std::ffi::OsStr>) -> bool {
    value == Some(std::ffi::OsStr::new("1"))
}

/// items.id=1025: environment variable that blocks third-party cookies in a
/// debug build, for the sign-in test that must pass before any decision to
/// block them (procedure: THIRD-PARTY-COOKIE-TEST.md, Handoff 7). Ignored by
/// release builds, which leave third-party cookies as Chromium's default.
#[cfg(any(debug_assertions, test))]
const BLOCK_THIRD_PARTY_COOKIES_ENV: &str = "QR_CEF_BLOCK_THIRD_PARTY_COOKIES";

/// Chromium's own switch for testing a browser with third-party cookies
/// restricted (`network::switches::kTestThirdPartyCookiePhaseout`).
#[cfg(any(debug_assertions, test))]
const BLOCK_THIRD_PARTY_COOKIES_SWITCH: &str = "test-third-party-cookie-phaseout";

/// Called from `App::on_before_command_line_processing`.
pub(crate) fn apply(command_line: &mut cef::CommandLine) {
    use cef::ImplCommandLine;

    // Merge into any existing disable-features value rather than
    // overwrite, since Chromium's CommandLine takes the last value for
    // a switch. See DISABLED_FEATURES for what is switched off and why.
    let df_switch = cef::CefString::from("disable-features");
    let existing = if command_line.has_switch(Some(&df_switch)) != 0 {
        let v: cef::CefString = (&command_line.switch_value(Some(&df_switch))).into();
        v.to_string()
    } else {
        String::new()
    };
    let merged = merge_disabled_features(&existing, DISABLED_FEATURES);
    command_line.append_switch_with_value(Some(&df_switch), Some(&merged.as_str().into()));

    // items.id=622: no background network traffic from the browser
    // itself. See BACKGROUND_NETWORK_SWITCHES.
    for name in BACKGROUND_NETWORK_SWITCHES {
        command_line.append_switch(Some(&cef::CefString::from(*name)));
    }

    // items.id=622: the browser's own Google-account call goes nowhere.
    // See GAIA_URL_OVERRIDE.
    command_line.append_switch_with_value(
        Some(&cef::CefString::from("gaia-url")),
        Some(&GAIA_URL_OVERRIDE.into()),
    );

    // items.id=872: the component updater's server goes nowhere. Merge
    // into any existing value (a comma-separated list), ours wins.
    // See COMPONENT_UPDATER_URL_SOURCE.
    let cu_switch = cef::CefString::from("component-updater");
    let cu_existing = if command_line.has_switch(Some(&cu_switch)) != 0 {
        let v: cef::CefString = (&command_line.switch_value(Some(&cu_switch))).into();
        v.to_string()
    } else {
        String::new()
    };
    command_line.append_switch_with_value(
        Some(&cu_switch),
        Some(&merge_component_updater(&cu_existing).as_str().into()),
    );

    // items.id=622: the profile is on a tmpfs, so the caches are
    // capped. See DISK_CACHE_SIZE_BYTES.
    for (name, bytes) in [
        ("disk-cache-size", DISK_CACHE_SIZE_BYTES),
        ("media-cache-size", MEDIA_CACHE_SIZE_BYTES),
    ] {
        command_line.append_switch_with_value(
            Some(&cef::CefString::from(name)),
            Some(&bytes.to_string().as_str().into()),
        );
    }

    // items.id=327 diagnostic only. Confirms whether CEF's OSR
    // compositor is using hardware WebGL or has fallen back to
    // SwiftShader software rendering, since Cloudflare Turnstile is
    // known to treat the software-fallback case as a bot signal.
    // DEV-ONLY PATH (items.id=646): compiled out of release builds,
    // and in debug builds only active with QR_CEF_GPU_DIAG=1 (the
    // switches are verbose and write to stderr). Removal tracked
    // with items.id=327/649.
    // items.id=1025: third-party cookies blocked for the sign-in test only.
    // DEV-ONLY PATH: compiled out of release builds; in debug builds only
    // with QR_CEF_BLOCK_THIRD_PARTY_COOKIES=1.
    #[cfg(debug_assertions)]
    if gpu_diag_requested(std::env::var_os(BLOCK_THIRD_PARTY_COOKIES_ENV).as_deref()) {
        log::warn!(
            "cloud_chat_gpu_pane::command_line: third-party cookies blocked for a sign-in test"
        );
        command_line.append_switch(Some(&cef::CefString::from(
            BLOCK_THIRD_PARTY_COOKIES_SWITCH,
        )));
    }

    #[cfg(debug_assertions)]
    if gpu_diag_requested(std::env::var_os(GPU_DIAG_ENV).as_deref()) {
        command_line.append_switch_with_value(
            Some(&cef::CefString::from("enable-logging")),
            Some(&"stderr".into()),
        );
        command_line.append_switch_with_value(Some(&cef::CefString::from("v")), Some(&"1".into()));
        command_line.append_switch_with_value(
            Some(&cef::CefString::from("vmodule")),
            Some(&"*gpu*=2,*angle*=2,*gl_context*=2,*gl_surface*=2,*gl_display*=2".into()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn gpu_diag_is_off_unless_exactly_one() {
        assert!(!gpu_diag_requested(None));
        assert!(!gpu_diag_requested(Some(OsStr::new(""))));
        assert!(!gpu_diag_requested(Some(OsStr::new("0"))));
        assert!(!gpu_diag_requested(Some(OsStr::new("true"))));
        assert!(gpu_diag_requested(Some(OsStr::new("1"))));
    }

    /// items.id=1025: release builds leave third-party cookies alone until the
    /// sign-in test on ChatGPT, Claude and Gemini passes with them blocked;
    /// debug builds can block them for that test.
    #[test]
    fn third_party_cookies_are_blocked_only_for_the_debug_sign_in_test() {
        let src = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/cloud_chat_gpu_pane/command_line.rs"
        ))
        .unwrap();
        let apply = &src[src.find("pub(crate) fn apply(").unwrap()
            ..src.find("#[cfg(test)]\nmod tests").unwrap()];
        let at = apply
            .find("BLOCK_THIRD_PARTY_COOKIES_SWITCH")
            .expect("a debug build can block third-party cookies for the sign-in test");
        let guard = apply[..at]
            .rfind("if gpu_diag_requested(std::env::var_os(BLOCK_THIRD_PARTY_COOKIES_ENV)")
            .unwrap();
        assert!(
            apply[..guard]
                .trim_end()
                .ends_with("#[cfg(debug_assertions)]"),
            "debug builds only"
        );
        assert_eq!(
            apply.matches("BLOCK_THIRD_PARTY_COOKIES_SWITCH").count(),
            1,
            "no other path"
        );
        // Split so that chromium_privacy's scan of this file for the
        // release switch's name does not find it here.
        for other in [
            concat!("block-", "third-party-cookies"),
            "ThirdPartyCookie",
            "cookie_controls_mode",
        ] {
            assert!(
                !DISABLED_FEATURES.iter().any(|f| f.contains(other)),
                "{other}"
            );
        }
        assert_eq!(
            BLOCK_THIRD_PARTY_COOKIES_ENV,
            "QR_CEF_BLOCK_THIRD_PARTY_COOKIES"
        );
        assert_eq!(
            BLOCK_THIRD_PARTY_COOKIES_SWITCH,
            "test-third-party-cookie-phaseout"
        );
    }

    #[test]
    fn disabled_features_merge_keeps_existing_and_adds_each_once() {
        assert_eq!(merge_disabled_features("", &["A", "B"]), "A,B");
        assert_eq!(merge_disabled_features("X,A", &["A", "B"]), "X,A,B");
        assert_eq!(merge_disabled_features("X,", &["A"]), "X,A");
        assert_eq!(merge_disabled_features("A,B", &["A", "B"]), "A,B");
        assert_eq!(merge_disabled_features("", &[]), "");
    }

    #[test]
    fn soft_navigation_workaround_stays_in_the_feature_list() {
        assert!(DISABLED_FEATURES.contains(&"SoftNavigationDetection"));
        assert!(merge_disabled_features("", DISABLED_FEATURES).contains("SoftNavigationDetection"));
    }

    #[test]
    fn search_preconnect_stays_in_the_feature_list() {
        assert!(DISABLED_FEATURES.contains(&"PreconnectToSearch"));
        assert!(merge_disabled_features("", DISABLED_FEATURES).contains("PreconnectToSearch"));
    }

    #[test]
    fn background_network_switches_are_exactly_the_item_622_set() {
        let mut got: Vec<&str> = BACKGROUND_NETWORK_SWITCHES.to_vec();
        got.sort_unstable();
        let mut want = vec![
            "disable-background-networking",
            "disable-component-update",
            "disable-domain-reliability",
            "disable-default-apps",
            "disable-sync",
            "metrics-recording-only",
            "no-pings",
        ];
        want.sort_unstable();
        assert_eq!(got, want);
        assert!(BACKGROUND_NETWORK_SWITCHES
            .iter()
            .all(|s| !s.starts_with('-') && !s.contains('=')));
    }

    #[test]
    fn the_gaia_url_override_is_a_loopback_address_with_a_port_nothing_listens_on() {
        let rest = GAIA_URL_OVERRIDE
            .strip_prefix("http://")
            .expect("plain http, so no TLS handshake or name lookup is attempted");
        let (host, port) = rest.split_once(':').expect("an explicit port");
        assert_eq!(
            host, "127.0.0.1",
            "an IP literal: no DNS query for the name"
        );
        // port 1 (tcpmux) is reserved and unused; any real service port would be a risk
        assert_eq!(port, "1");
        assert!(!GAIA_URL_OVERRIDE.contains("google"));
    }

    #[test]
    fn component_updater_url_source_is_loopback_and_replaces_any_other() {
        assert_eq!(merge_component_updater(""), "url-source=http://127.0.0.1:1");
        assert_eq!(
            merge_component_updater("fast-update"),
            "fast-update,url-source=http://127.0.0.1:1"
        );
        // a user-passed url-source must not survive: it would point the updater
        // at a real host
        assert_eq!(
            merge_component_updater("url-source=https://example.invalid/x,fast-update,"),
            "fast-update,url-source=http://127.0.0.1:1"
        );
        let rest = COMPONENT_UPDATER_URL_SOURCE
            .strip_prefix("http://")
            .expect("plain http, so no TLS handshake or name lookup is attempted");
        assert_eq!(
            rest, "127.0.0.1:1",
            "an IP literal and a port nothing listens on"
        );
        assert!(!COMPONENT_UPDATER_URL_SOURCE.contains("google"));
    }
}
