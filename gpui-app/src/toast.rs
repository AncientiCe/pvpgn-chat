//! Desktop notifications.
//!
//! On Windows the toast is posted from a short-lived background thread.
//! GPUI's own `show_system_notification` makes the WinRT calls on the UI
//! thread while the app is borrowed; those calls pump window messages, GPUI's
//! frame callback then cannot borrow the app, and every such frame logs
//! "RefCell already borrowed" errors and is skipped. Other platforms use GPUI.
//!
//! Windows only shows toast banners for an app it knows: an unpackaged app
//! needs a Start Menu shortcut carrying its AppUserModelID. Without one the
//! toasts land silently in the notification centre. [`install`] keeps that
//! shortcut in place.

use gpui_kit::*;

/// The app's identity for OS notifications (the Windows AppUserModelID).
pub const APP_ID: &str = "PvPGNChat.PvPGNChat";
pub const APP_NAME: &str = "PvPGN Chat";

/// Make sure the OS will show this app's notifications. On Windows this
/// creates or updates the "PvPGN Chat" Start Menu shortcut, in the background.
pub fn install() {
    #[cfg(windows)]
    std::thread::Builder::new()
        .name("shortcut".into())
        .spawn(|| {
            if let Err(e) = windows_toast::ensure_shortcut() {
                log::warn!("Could not create the Start Menu shortcut: {e}");
            }
        })
        .ok();
}

/// Show a desktop notification.
pub fn show(title: String, body: String, cx: &mut App) {
    #[cfg(windows)]
    {
        let _ = cx;
        std::thread::Builder::new()
            .name("toast".into())
            .spawn(move || {
                if let Err(e) = windows_toast::show(&title, &body) {
                    log::warn!("Could not show notification: {e}");
                }
            })
            .ok();
    }
    #[cfg(not(windows))]
    {
        cx.show_system_notification(SystemNotification {
            tag: format!("pvpgn-chat/{title}").into(),
            title: title.into(),
            body: body.into(),
            actions: Vec::new(),
        });
    }
}

#[cfg(windows)]
mod windows_toast {
    use std::mem::ManuallyDrop;
    use std::path::PathBuf;
    use std::sync::Once;

    use windows::core::{Interface, Result, GUID, HSTRING};
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::System::Com::StructuredStorage::{
        PropVariantClear, PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, IPersistFile, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, STGM_READ,
    };
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
    use windows::Win32::UI::Shell::{IShellLinkW, SHStrDupW, ShellLink};
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};

    use super::{APP_ID, APP_NAME};

    /// An unpackaged app's toasts show its name only if its AppUserModelID
    /// is registered under the current user.
    fn register_app_id() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            let result = windows_registry::CURRENT_USER
                .create(format!(r"Software\Classes\AppUserModelId\{APP_ID}"))
                .and_then(|key| key.set_string("DisplayName", APP_NAME));
            if let Err(e) = result {
                log::warn!("Could not register the notification app id: {e}");
            }
        });
    }

    /// `System.AppUserModel.ID` (PKEY_AppUserModel_ID).
    const PKEY_APP_USER_MODEL_ID: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
        pid: 5,
    };

    fn shortcut_path() -> Option<PathBuf> {
        let appdata = std::env::var_os("APPDATA")?;
        Some(
            PathBuf::from(appdata)
                .join(r"Microsoft\Windows\Start Menu\Programs")
                .join(format!("{APP_NAME}.lnk")),
        )
    }

    /// Whether a NUL-terminated UTF-16 path from the shell equals `path`.
    fn same_path(wide: &[u16], path: &std::path::Path) -> bool {
        let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
        String::from_utf16_lossy(&wide[..end]).eq_ignore_ascii_case(&path.to_string_lossy())
    }

    /// Create the Start Menu shortcut, or update it if the exe or the folder
    /// it runs from changed.
    pub fn ensure_shortcut() -> Result<()> {
        let (Some(lnk), Ok(exe), Ok(dir)) = (
            shortcut_path(),
            std::env::current_exe(),
            std::env::current_dir(),
        ) else {
            return Ok(());
        };
        // SAFETY: COM for this short-lived thread; the shell link wants STA.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()?;
        // SAFETY: plain COM calls on interfaces owned by this function.
        unsafe {
            let lnk_w = HSTRING::from(lnk.as_os_str());
            // Read the existing shortcut with its own object: one loaded
            // read-only cannot be saved again.
            let current: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            if lnk.exists()
                && current
                    .cast::<IPersistFile>()?
                    .Load(&lnk_w, STGM_READ)
                    .is_ok()
            {
                let mut target = [0u16; 1024];
                let mut workdir = [0u16; 1024];
                if current
                    .GetPath(&mut target, std::ptr::null_mut(), 0)
                    .is_ok()
                    && current.GetWorkingDirectory(&mut workdir).is_ok()
                    && same_path(&target, &exe)
                    && same_path(&workdir, &dir)
                {
                    return Ok(());
                }
            }

            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(&HSTRING::from(exe.as_os_str()))?;
            // The app keeps accounts.json and settings.json in the folder it
            // runs from, so start the shortcut in the same one.
            link.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))?;
            link.SetDescription(&HSTRING::from("Chat client for PvPGN servers"))?;

            let store: IPropertyStore = link.cast()?;
            let mut value = PROPVARIANT {
                Anonymous: PROPVARIANT_0 {
                    Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                        vt: VT_LPWSTR,
                        wReserved1: 0,
                        wReserved2: 0,
                        wReserved3: 0,
                        Anonymous: PROPVARIANT_0_0_0 {
                            pwszVal: SHStrDupW(&HSTRING::from(APP_ID))?,
                        },
                    }),
                },
            };
            let set = store.SetValue(&PKEY_APP_USER_MODEL_ID, &value);
            PropVariantClear(&mut value)?;
            set?;
            store.Commit()?;
            link.cast::<IPersistFile>()?.Save(&lnk_w, true)?;
        }
        log::info!("Created Start Menu shortcut {}", lnk.display());
        Ok(())
    }

    pub fn show(title: &str, body: &str) -> Result<()> {
        // SAFETY: initialises COM for this short-lived thread only.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        register_app_id();

        // <toast><visual><binding template="ToastGeneric"><text/><text/>…
        // built with the DOM so chat text needs no XML escaping.
        let doc = XmlDocument::new()?;
        let toast = doc.CreateElement(&HSTRING::from("toast"))?;
        doc.AppendChild(&toast)?;
        let visual = doc.CreateElement(&HSTRING::from("visual"))?;
        toast.AppendChild(&visual)?;
        let binding = doc.CreateElement(&HSTRING::from("binding"))?;
        binding.SetAttribute(&HSTRING::from("template"), &HSTRING::from("ToastGeneric"))?;
        visual.AppendChild(&binding)?;
        for text in [title, body] {
            let el = doc.CreateElement(&HSTRING::from("text"))?;
            el.SetInnerText(&HSTRING::from(text))?;
            binding.AppendChild(&el)?;
        }

        let notification = ToastNotification::CreateToastNotification(&doc)?;
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?
            .Show(&notification)
    }
}
