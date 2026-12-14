//! Chromium privacy settings for the Cloud Chat pane (handoff 4 task 17):
//! where Chromium's own log goes and how much it writes (audit M-14), and the
//! profile preferences set at startup (Privacy Sandbox topics off, a WebRTC
//! policy that keeps the local network address from pages). Third-party
//! cookies are deliberately left alone: some providers' sign-in needs them
//! (efficiency and privacy review, "test sign-in flows before shipping").
//!
//! Plain data, no CEF types, so it is tested on its own; `bootstrap` turns it
//! into CEF settings and preference calls.

use std::path::{Path, PathBuf};

/// Chromium's own log file, inside the profile root, which is on a tmpfs
/// (profile_dir.rs) and gone with the run. Chromium's default is `debug.log`
/// beside the executable (or an extracted AppImage), outside Quiet Rabbit's
/// control (audit M-14).
pub(crate) const CHROMIUM_LOG_FILE: &str = "chromium.log";

pub(crate) fn chromium_log_path(root_cache_path: &Path) -> PathBuf {
    root_cache_path.join(CHROMIUM_LOG_FILE)
}

/// How much Chromium logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChromiumLogLevel {
    /// Nothing to the file; only fatal errors to stderr (LOGSEVERITY_DISABLE).
    Off,
    /// CEF's default. Debug builds keep it, so the existing GPU diagnostic
    /// switches (command_line.rs, QR_CEF_GPU_DIAG) still work; the file is
    /// still the one in the profile.
    Default,
}

pub(crate) fn chromium_log_level(release: bool) -> ChromiumLogLevel {
    if release {
        ChromiumLogLevel::Off
    } else {
        ChromiumLogLevel::Default
    }
}

/// A profile preference value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrefValue {
    Bool(bool),
    Text(&'static str),
}

/// Chromium's WebRTC IP handling policy that uses only the default route's
/// public interface, so a page cannot learn the machine's local network
/// address through WebRTC. The stricter "disable_non_proxied_udp" also stops
/// direct UDP, which would break a provider's voice mode; this is the
/// strongest setting that keeps WebRTC working. The value and the preference
/// name below are both in the libcef 156 binary's strings; the command-line
/// switch older guides use (force-webrtc-ip-handling-policy) is not, so a
/// preference is the only way here.
pub(crate) const WEBRTC_IP_HANDLING_POLICY: &str = "default_public_interface_only";

/// Profile preferences set on CEF's one global request context once it is
/// up (`BrowserProcessHandler::on_context_initialized`).
pub(crate) const PROFILE_PREFERENCES: &[(&str, PrefValue)] = &[
    // Privacy Sandbox ad topics, the user-level switch. The Topics API itself
    // is also switched off as a feature (command_line.rs, BrowsingTopics).
    ("privacy_sandbox.m1.topics_enabled", PrefValue::Bool(false)),
    (
        "webrtc.ip_handling_policy",
        PrefValue::Text(WEBRTC_IP_HANDLING_POLICY),
    ),
];

#[cfg(test)]
mod tests {
    fn source(file: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/cloud_chat_gpu_pane")
            .join(file);
        std::fs::read_to_string(path).unwrap()
    }

    /// The text from `start` up to the next `end`.
    fn block<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
        let from = text
            .find(start)
            .unwrap_or_else(|| panic!("{start} not found"));
        let rest = &text[from..];
        &rest[..rest.find(end).unwrap_or(rest.len())]
    }

    /// Audit M-14: Chromium's own log goes nowhere outside the profile.
    #[test]
    fn cef_is_told_where_and_how_much_to_log() {
        let bootstrap = source("bootstrap.rs");
        let settings = block(&bootstrap, "let settings = Settings {", "};");
        assert!(
            settings.contains("log_severity"),
            "log_severity is left at its default"
        );
        assert!(
            settings.contains("log_file"),
            "log_file is left at its default"
        );
    }

    /// Audit M-14: page console output is not written anywhere.
    #[test]
    fn every_pane_and_popup_client_swallows_console_messages() {
        let render = source("render.rs");
        for client in [
            "pub(crate) struct ClientBuilder {",
            "pub(crate) struct PopupClientBuilder {",
        ] {
            let body = block(&render, client, "\n}\n");
            assert!(
                body.contains("fn display_handler("),
                "{client} has no display handler, so console messages reach the log"
            );
        }
        assert!(
            render.contains("fn on_console_message("),
            "no handler swallows console messages"
        );
    }

    /// Privacy Sandbox topics off, and WebRTC keeps the local address to itself.
    #[test]
    fn topics_are_off_and_webrtc_hides_the_local_address() {
        let command_line = source("command_line.rs");
        let features = block(&command_line, "const DISABLED_FEATURES: &[&str] = &[", "];");
        assert!(
            features.contains("\"BrowsingTopics\""),
            "the Topics API is on"
        );
        let all = format!(
            "{}{}",
            source("bootstrap.rs"),
            source("chromium_privacy.rs")
        );
        assert!(
            all.contains("\"privacy_sandbox.m1.topics_enabled\""),
            "the topics preference is left on"
        );
        assert!(
            all.contains("\"webrtc.ip_handling_policy\""),
            "no WebRTC IP handling policy is set"
        );
    }

    use super::*;

    #[test]
    fn release_builds_turn_chromiums_log_off_and_debug_builds_keep_the_default() {
        assert_eq!(chromium_log_level(true), ChromiumLogLevel::Off);
        assert_eq!(chromium_log_level(false), ChromiumLogLevel::Default);
    }

    #[test]
    fn the_log_file_is_inside_the_profile() {
        let root = Path::new("/run/user/1000/qr-profile");
        let path = chromium_log_path(root);
        assert!(path.starts_with(root));
        assert_eq!(path.file_name().unwrap(), CHROMIUM_LOG_FILE);
    }

    #[test]
    fn the_preferences_turn_topics_off_and_set_the_webrtc_policy() {
        let get = |name: &str| {
            PROFILE_PREFERENCES
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| *v)
        };
        assert_eq!(
            get("privacy_sandbox.m1.topics_enabled"),
            Some(PrefValue::Bool(false))
        );
        assert_eq!(
            get("webrtc.ip_handling_policy"),
            Some(PrefValue::Text("default_public_interface_only"))
        );
    }

    /// The task says not to block third-party cookies: a provider's sign-in
    /// may need them.
    #[test]
    fn third_party_cookies_are_not_blocked() {
        for (name, _) in PROFILE_PREFERENCES {
            assert!(!name.contains("cookie"), "{name}");
        }
        let command_line = source("command_line.rs");
        assert!(!command_line.contains("block-third-party-cookies"));
        assert!(!command_line.contains("ThirdPartyStoragePartitioning\""));
    }
}
