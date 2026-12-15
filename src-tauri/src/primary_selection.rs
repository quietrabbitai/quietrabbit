//! items.id=1035 (M-15): a selection in the chat transcript is not left on the
//! Linux PRIMARY selection.
//!
//! On Linux, selecting text is enough to offer it to every other app: a
//! middle-click anywhere else pastes it. No `copy` event fires, so the copy
//! review of the transcript (items.id=416) never sees it. The frontend reports
//! each transcript selection (frontend/src/chat/transcriptSelection.ts) and
//! `commands::system::release_primary_selection` gives PRIMARY up.
//!
//! Only the transcript, never the whole app: releasing PRIMARY makes WebKitGTK
//! drop the selection in a text box, so a box whose text was released on
//! selection could not be copied from or typed over. It can collapse a
//! selection in page text too; the frontend puts that one back, so Ctrl+C on
//! it still reaches the copy review.
//!
//! Only a selection this app owns is released. On Wayland GDK has an owner
//! window only while the compositor still counts this app's selection as the
//! current one. On X11 it can also return a stand-in for another app's window,
//! of type `Foreign`.

/// Who holds the PRIMARY selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    Nobody,
    AnotherApp,
    ThisApp,
}

/// The PRIMARY selection, as far as releasing it needs.
pub trait PrimarySelection {
    fn owner(&self) -> Owner;
    fn clear(&self);
}

/// Gives the selection up if this app holds it. Returns whether it did.
pub fn release(selection: &impl PrimarySelection) -> bool {
    let ours = selection.owner() == Owner::ThisApp;
    if ours {
        selection.clear();
    }
    ours
}

/// GTK's PRIMARY selection. Use on the GTK main thread only.
#[cfg(target_os = "linux")]
pub struct GtkPrimary;

#[cfg(target_os = "linux")]
impl PrimarySelection for GtkPrimary {
    fn owner(&self) -> Owner {
        match gtk::gdk::selection_owner_get(&gtk::gdk::SELECTION_PRIMARY) {
            None => Owner::Nobody,
            Some(w) if w.window_type() == gtk::gdk::WindowType::Foreign => Owner::AnotherApp,
            Some(_) => Owner::ThisApp,
        }
    }

    fn clear(&self) {
        gtk::Clipboard::get(&gtk::gdk::SELECTION_PRIMARY).clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Fake {
        owner: Cell<Owner>,
        clears: Cell<usize>,
    }

    impl Fake {
        fn held_by(owner: Owner) -> Self {
            Self {
                owner: Cell::new(owner),
                clears: Cell::new(0),
            }
        }
    }

    impl PrimarySelection for Fake {
        fn owner(&self) -> Owner {
            self.owner.get()
        }

        fn clear(&self) {
            self.clears.set(self.clears.get() + 1);
            self.owner.set(Owner::Nobody);
        }
    }

    #[test]
    fn this_apps_selection_is_released_once() {
        let primary = Fake::held_by(Owner::ThisApp);
        assert!(release(&primary));
        // The frontend reports again at mouseup: nothing is left to release.
        assert!(!release(&primary));
        assert_eq!(primary.clears.get(), 1);
    }

    #[test]
    fn another_apps_selection_is_never_cleared() {
        for owner in [Owner::AnotherApp, Owner::Nobody] {
            let primary = Fake::held_by(owner);
            assert!(!release(&primary), "{owner:?}");
            assert_eq!(primary.clears.get(), 0, "{owner:?}");
            assert_eq!(primary.owner(), owner);
        }
    }

    /// Against the real GTK selection. Needs a display, so CI does not run it:
    /// `cargo test --lib real_gtk -- --ignored` in a desktop session. It takes
    /// the desktop's PRIMARY selection.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs a display and takes the PRIMARY selection"]
    fn real_gtk_selection_of_this_app_is_released() {
        gtk::init().expect("a display");
        let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_PRIMARY);
        clipboard.set_text("qr-primary-test");
        while gtk::events_pending() {
            gtk::main_iteration();
        }
        assert_eq!(GtkPrimary.owner(), Owner::ThisApp);
        assert!(release(&GtkPrimary));
        while gtk::events_pending() {
            gtk::main_iteration();
        }
        assert_eq!(GtkPrimary.owner(), Owner::Nobody);
    }
}
