//! Removes every handler of a GObject signal (items.id=227, items.id=1010).
//!
//! `g_signal_handlers_disconnect_matched` with only `G_SIGNAL_MATCH_ID` matches
//! nothing before GLib 2.78 (Debian 12 has 2.74), so each handler is found by
//! signal id and disconnected by its own handler id.
//!
//! Depends on glib and log only, so these tests can be built on their own for an
//! older system.

use glib::gobject_ffi;
use std::ffi::CStr;

/// The most handlers removed from one signal before giving up.
const REMOVAL_CAP: u32 = 16;

#[derive(Debug, PartialEq, Eq)]
struct Removal {
    removed: u32,
    /// A handler is still connected.
    remaining: bool,
}

/// # Safety
/// `object` is a live GObject and the caller is on the thread that may change
/// its signal handlers.
unsafe fn remove_all_handlers(object: *mut gobject_ffi::GObject, signal: &CStr) -> Removal {
    // SAFETY: the caller's contract; a live object's first field leads to its
    // class, whose GType the signal is looked up on.
    let signal_id = unsafe {
        let gtype = (*(*object).g_type_instance.g_class).g_type;
        gobject_ffi::g_signal_lookup(signal.as_ptr(), gtype)
    };
    if signal_id == 0 {
        log::warn!("signal_removal: the object has no {signal:?} signal");
        return Removal {
            removed: 0,
            remaining: false,
        };
    }
    let find = || {
        // SAFETY: the caller's contract; with G_SIGNAL_MATCH_ID the other
        // criteria are ignored, so the null pointers are not read.
        unsafe {
            gobject_ffi::g_signal_handler_find(
                object,
                gobject_ffi::G_SIGNAL_MATCH_ID,
                signal_id,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        }
    };
    let mut removed = 0;
    while removed < REMOVAL_CAP {
        let handler = find();
        if handler == 0 {
            break;
        }
        // SAFETY: the caller's contract; the id was just returned for this object.
        unsafe { gobject_ffi::g_signal_handler_disconnect(object, handler) };
        removed += 1;
    }
    Removal {
        removed,
        remaining: find() != 0,
    }
}

/// Removes every handler of each `(signal, expected count)` pair. Returns
/// `false`, after calling `on_remaining`, if any signal still has one. A count
/// that differs but leaves nothing behind is only logged.
///
/// # Safety
/// As for [`remove_all_handlers`].
pub(super) unsafe fn clear_signals(
    object: *mut gobject_ffi::GObject,
    signals: &[(&CStr, u32)],
    on_remaining: impl FnOnce(),
) -> bool {
    let mut clear = true;
    for &(signal, expected) in signals {
        // SAFETY: the caller's contract.
        let result = unsafe { remove_all_handlers(object, signal) };
        let removed = result.removed;
        if result.remaining {
            clear = false;
            log::error!(
                "signal_removal: a {signal:?} handler is still connected after removing \
                 {removed} (items.id=227)"
            );
        } else if removed == expected {
            log::info!("signal_removal: removed {removed} {signal:?} handler(s) as expected");
        } else {
            log::error!(
                "signal_removal: EXPECTED COUNT MISMATCH for {signal:?} -- removed {removed}, \
                 expected {expected}; none remain. A version change or a new consumer of this \
                 signal changed what is connected (items.id=227)."
            );
        }
    }
    if !clear {
        on_remaining();
    }
    clear
}

#[cfg(test)]
mod tests {
    //! `release_` names so the release job's debian:12 test leg runs these
    //! against GLib 2.74.

    use super::*;
    use glib::object::ObjectExt;
    use glib::translate::ToGlibPtr;
    use std::ffi::c_ulong;

    const SIGNAL: &CStr = c"notify";

    fn pointer(object: &glib::Object) -> *mut gobject_ffi::GObject {
        object.to_glib_none().0
    }

    fn connected(object: &glib::Object, id: c_ulong) -> bool {
        // SAFETY: a live object on this thread.
        unsafe { gobject_ffi::g_signal_handler_is_connected(pointer(object), id) != 0 }
    }

    fn connect(object: &glib::Object) -> c_ulong {
        let id = object.connect_local("notify", false, |_| None);
        // SAFETY: the raw id is only passed back to this object.
        unsafe { id.as_raw() }
    }

    #[test]
    fn release_every_handler_is_removed_a_blocked_one_too() {
        let object = glib::Object::new::<glib::Object>();
        let ids = [connect(&object), connect(&object)];
        // SAFETY: a live object on this thread and one of its handler ids.
        unsafe { gobject_ffi::g_signal_handler_block(pointer(&object), ids[0]) };
        let mut skipped = false;
        // SAFETY: a live object on this thread.
        let clear = unsafe { clear_signals(pointer(&object), &[(SIGNAL, 2)], || skipped = true) };
        assert!(clear);
        assert!(!skipped);
        assert!(ids.iter().all(|id| !connected(&object, *id)));
    }

    #[test]
    fn release_a_differing_count_that_leaves_nothing_is_not_a_skip() {
        let object = glib::Object::new::<glib::Object>();
        let id = connect(&object);
        let mut skipped = false;
        // SAFETY: a live object on this thread.
        let clear = unsafe { clear_signals(pointer(&object), &[(SIGNAL, 2)], || skipped = true) };
        assert!(clear);
        assert!(!skipped);
        assert!(!connected(&object, id));
    }

    /// Dropped with its handler's closure; connects a replacement, so the
    /// signal can never be emptied.
    struct Reconnect(glib::object::WeakRef<glib::Object>);

    impl Reconnect {
        fn connect(object: &glib::Object) {
            let again = Reconnect(object.downgrade());
            object.connect_local("notify", false, move |_| {
                let _ = &again;
                None
            });
        }
    }

    impl Drop for Reconnect {
        fn drop(&mut self) {
            // None while the object is being destroyed.
            if let Some(object) = self.0.upgrade() {
                Reconnect::connect(&object);
            }
        }
    }

    #[test]
    fn release_a_handler_that_cannot_be_removed_takes_the_skip_path() {
        let object = glib::Object::new::<glib::Object>();
        Reconnect::connect(&object);
        let mut skipped = false;
        // SAFETY: a live object on this thread.
        let clear = unsafe { clear_signals(pointer(&object), &[(SIGNAL, 1)], || skipped = true) };
        assert!(!clear);
        assert!(skipped);
    }
}
