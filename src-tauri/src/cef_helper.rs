//! The CEF subprocess helper (items.id=1010): CEF starts its zygotes, and so
//! every renderer, GPU and utility process, from this binary
//! (`Settings.browser_subprocess_path`, cloud_chat_gpu_pane::bootstrap).
//!
//! WHY: CEF's zygote must have one thread. The app binary loads WebKitGTK, and
//! Debian 12's starts a thread from a load-time constructor, which made both
//! zygotes trap. This binary links CEF only. It must never use quietrabbit_lib
//! or anything that brings in GTK or WebKit; scripts/cef/check_package.py
//! checks the packaged file.

// Included by path, not through the app library: see that file.
#[cfg(target_os = "linux")]
#[path = "cloud_chat_gpu_pane/command_line.rs"]
mod command_line;
// items.id=1076: says what kind of box has the focus. CEF and std only.
#[cfg(target_os = "linux")]
#[path = "cloud_chat_gpu_pane/page_field.rs"]
mod page_field;

#[cfg(target_os = "linux")]
mod helper {
    use cef::{args::Args, *};

    wrap_app! {
        struct HelperAppBuilder {
            field: super::page_field::PageField,
        }

        impl App {
            fn render_process_handler(&self) -> Option<cef::RenderProcessHandler> {
                Some(super::page_field::handler(&self.field))
            }

            fn on_before_command_line_processing(
                &self,
                _process_type: Option<&cef::CefStringUtf16>,
                command_line: Option<&mut cef::CommandLine>,
            ) {
                if let Some(command_line) = command_line {
                    super::command_line::apply(command_line);
                }
            }
        }
    }

    /// The child's exit code. `None` when this was not started as a CEF child.
    pub fn run() -> Option<i32> {
        // Must be the first CEF call (cloud_chat_gpu_pane::bootstrap).
        let _ = cef::api_hash(cef::sys::CEF_API_VERSION_LAST, 0);
        let args = Args::new();
        let mut app = HelperAppBuilder::new(Default::default());
        let code = cef::execute_process(
            Some(args.as_main_args()),
            Some(&mut app),
            std::ptr::null_mut(),
        );
        // -1: no --type switch, so CEF took this for a browser process.
        (code >= 0).then_some(code)
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    if let Some(code) = helper::run() {
        std::process::exit(code);
    }
    eprintln!("qr-cef-helper: Quiet Rabbit starts this itself; it does nothing on its own");
    std::process::exit(2);
}
