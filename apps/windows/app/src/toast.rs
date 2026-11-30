//! Local toasts (windows.md §11.3) through the WinRT toast API, for an
//! unpackaged app: the process's application user model id (AUMID) is
//! [`AUMID`], and Windows shows toasts for it only when a Start-menu shortcut
//! carries the same AUMID. The installer creates that shortcut (an owner item,
//! D-WIN12); without it `show` fails and the app says so once in its log.
//!
//! Clicking a toast while the app runs comes back through `Activated` with the
//! toast's `launch` (its tag); the app maps the tag to what it opens.

use std::collections::VecDeque;
use std::sync::Mutex;
use tmuxedo_windows_core::notices::{toast_xml, Notice};
use windows::core::{Interface, HSTRING};
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{ToastActivatedEventArgs, ToastNotification, ToastNotificationManager};

/// The app's AUMID: the Tauri identifier. The installer's Start-menu shortcut
/// must carry exactly this (System.AppUserModel.ID).
pub const AUMID: &str = "dev.tmuxedo.windows";

/// Toasts kept alive so their click handlers stay registered.
static LIVE: Mutex<VecDeque<ToastNotification>> = Mutex::new(VecDeque::new());

/// Before any window: the process's AUMID (so its toasts and taskbar group as tmuxedo).
pub fn init() {
    use windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
    let w: Vec<u16> = AUMID.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: a NUL-terminated string.
    unsafe { SetCurrentProcessExplicitAppUserModelID(w.as_ptr()) };
}

/// Show `n`; `on_click(tag)` runs when it is clicked while the app runs.
pub fn show(n: &Notice, on_click: impl Fn(String) + Send + Sync + 'static) -> windows::core::Result<()> {
    let doc = XmlDocument::new()?;
    doc.LoadXml(&HSTRING::from(toast_xml(n)))?;
    let toast = ToastNotification::CreateToastNotification(&doc)?;
    // Tags are at most 16 characters on older Windows 10 builds.
    let tag: String = n.tag.chars().take(16).collect();
    toast.SetTag(&HSTRING::from(tag.as_str()))?;
    toast.SetGroup(&HSTRING::from("tmuxedo"))?;
    toast.Activated(&TypedEventHandler::new(
        move |_, args: windows::core::Ref<windows::core::IInspectable>| {
            if let Some(a) = args.as_ref() {
                if let Ok(a) = a.cast::<ToastActivatedEventArgs>() {
                    on_click(a.Arguments()?.to_string());
                }
            }
            Ok(())
        },
    ))?;
    ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(AUMID))?.Show(&toast)?;
    let mut live = LIVE.lock().unwrap();
    live.push_back(toast);
    while live.len() > 16 {
        live.pop_front();
    }
    Ok(())
}
