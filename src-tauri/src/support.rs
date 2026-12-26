//! Where a person is told to ask for help (items.id=1083). A ticket page can
//! take the address's place later (items.id=61).

use crate::provider_credentials::opener::UrlOpener;

/// The one place the address is written. The frontend gets it through the
/// generated bindings.
pub const SUPPORT_ADDRESS: &str = "hello@quietrabbit.ai";

/// The text of a could-not-start message.
pub fn startup_message(message: &str, consequence: &str) -> String {
    format!("{message}\n\n{consequence} For help, write to {SUPPORT_ADDRESS}.")
}

/// What closing that message does. Only the person's "Get help" opens their
/// mail program, addressed and otherwise empty: nothing about this computer or
/// the failure goes into it.
pub fn answer_startup_message(help_chosen: bool, opener: &dyn UrlOpener) {
    if help_chosen {
        if let Err(e) = opener.open(&format!("mailto:{SUPPORT_ADDRESS}")) {
            log::warn!("support: couldn't open the mail program: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recording(Mutex<Vec<String>>);

    impl UrlOpener for Recording {
        fn open(&self, url: &str) -> Result<(), String> {
            self.0.lock().unwrap().push(url.to_owned());
            Ok(())
        }
    }

    #[test]
    fn the_startup_message_names_the_address() {
        assert_eq!(
            startup_message("It broke.", "Don't delete anything."),
            "It broke.\n\nDon't delete anything. For help, write to hello@quietrabbit.ai."
        );
    }

    #[test]
    fn mail_opens_only_when_asked_for_and_carries_only_the_address() {
        let opener = Recording::default();
        answer_startup_message(false, &opener);
        assert!(opener.0.lock().unwrap().is_empty());
        answer_startup_message(true, &opener);
        assert_eq!(*opener.0.lock().unwrap(), ["mailto:hello@quietrabbit.ai"]);
    }

    /// No raw error or path is put into the message, and the button that
    /// closing the box stands for is the one that opens nothing.
    #[test]
    fn main_shows_no_raw_text_and_keeps_help_first() {
        let main = include_str!("main.rs");
        for call in main.split("abort_startup(").skip(2) {
            let shown = &call[..call.find(");").unwrap()];
            assert!(!shown.contains("{e}") && !shown.contains("{dir"), "{shown}");
        }
        let spaceless: String = main.split_whitespace().collect();
        assert!(spaceless.contains("OkCancelCustom(\"Gethelp\".into(),\"Close\".into()"));
    }
}
