//! The web engine behind the window keeps every text typed into a field and offers it again in a
//! popup of its own, over whatever stands there: the login of one server under the domain of
//! another. `autocomplete="off"` on a field does not always stop it, so it is switched off for the
//! whole window. What the engine has kept so far is erased: names and addresses of servers belong
//! in the app's own files only.

use webview2_com::ClearBrowsingDataCompletedHandler;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2Controller, ICoreWebView2Profile2, ICoreWebView2Settings4, ICoreWebView2_13,
    COREWEBVIEW2_BROWSING_DATA_KINDS, COREWEBVIEW2_BROWSING_DATA_KINDS_GENERAL_AUTOFILL,
    COREWEBVIEW2_BROWSING_DATA_KINDS_PASSWORD_AUTOSAVE,
};
use windows::core::{Interface, Result};

/// The settings of the window (the local storage of the page) are not among them.
fn kept_by_the_engine() -> COREWEBVIEW2_BROWSING_DATA_KINDS {
    COREWEBVIEW2_BROWSING_DATA_KINDS_GENERAL_AUTOFILL
        | COREWEBVIEW2_BROWSING_DATA_KINDS_PASSWORD_AUTOSAVE
}

/// Not worth stopping a start for: on a failure the popup stays, and the log says so.
pub(crate) fn turn_off(window: &tauri::WebviewWindow) {
    let asked = window.with_webview(|webview| {
        // SAFETY: Tauri runs this on the thread that owns the engine.
        if let Err(e) = unsafe { turn_off_in(&webview.controller()) } {
            note_failure(&e);
        }
    });
    if asked.is_err() {
        crate::logging::log_app("WARN", "[window] the web engine could not be asked");
    }
}

fn note_failure(error: &windows::core::Error) {
    crate::logging::log_app(
        "WARN",
        &format!(
            "[window] the web engine keeps typed texts ({:#010x})",
            error.code().0
        ),
    );
}

/// # Safety
/// Only on the thread that made `controller`.
unsafe fn turn_off_in(controller: &ICoreWebView2Controller) -> Result<()> {
    let webview = controller.CoreWebView2()?;
    let settings: ICoreWebView2Settings4 = webview.Settings()?.cast()?;
    settings.SetIsGeneralAutofillEnabled(false)?;
    settings.SetIsPasswordAutosaveEnabled(false)?;
    let profile: ICoreWebView2Profile2 = webview.cast::<ICoreWebView2_13>()?.Profile()?.cast()?;
    let erased = ClearBrowsingDataCompletedHandler::create(Box::new(|result| {
        if let Err(e) = &result {
            note_failure(e);
        }
        Ok(())
    }));
    profile.ClearBrowsingData(kept_by_the_engine(), &erased)
}

#[cfg(test)]
mod tests {
    use super::*;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2Environment,
    };
    use webview2_com::{
        CreateCoreWebView2ControllerCompletedHandler,
        CreateCoreWebView2EnvironmentCompletedHandler, Error,
    };
    use windows::core::{BOOL, HSTRING, PCWSTR};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

    /// An engine of its own, without a window and with an empty folder for its data.
    unsafe fn engine(folder: &std::path::Path) -> ICoreWebView2Controller {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).unwrap();
        let folder = HSTRING::from(folder.as_os_str());
        let (tx, rx) = std::sync::mpsc::channel::<ICoreWebView2Environment>();
        CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
            Box::new(move |handler| {
                CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &folder, None, &handler)
                    .map_err(Error::WindowsError)
            }),
            Box::new(move |result, environment| {
                result?;
                tx.send(environment.expect("environment")).unwrap();
                Ok(())
            }),
        )
        .expect("the web engine starts");
        let environment = rx.recv().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
            Box::new(move |handler| {
                // HWND_MESSAGE: the engine works without a window to show.
                environment
                    .CreateCoreWebView2Controller(HWND(-3isize as *mut _), &handler)
                    .map_err(Error::WindowsError)
            }),
            Box::new(move |result, controller| {
                result?;
                tx.send(controller.expect("controller")).unwrap();
                Ok(())
            }),
        )
        .expect("the web engine opens a page");
        rx.recv().unwrap()
    }

    #[test]
    #[ignore = "starts the web engine of Windows"]
    fn the_engine_neither_offers_nor_keeps_typed_texts() {
        let folder = std::env::temp_dir().join(format!("tt_web_autofill_{}", std::process::id()));
        // SAFETY: one thread makes the engine and asks it.
        unsafe {
            let controller = engine(&folder);
            let webview = controller.CoreWebView2().unwrap();
            let settings: ICoreWebView2Settings4 = webview.Settings().unwrap().cast().unwrap();
            let enabled = || {
                let (mut texts, mut passwords) = (BOOL(1), BOOL(1));
                settings.IsGeneralAutofillEnabled(&mut texts).unwrap();
                settings.IsPasswordAutosaveEnabled(&mut passwords).unwrap();
                (texts.as_bool(), passwords.as_bool())
            };
            assert!(enabled().0, "the engine's own default");
            turn_off_in(&controller).unwrap();
            assert_eq!(enabled(), (false, false));

            let profile: ICoreWebView2Profile2 =
                (webview.cast::<ICoreWebView2_13>().unwrap().Profile())
                    .unwrap()
                    .cast()
                    .unwrap();
            ClearBrowsingDataCompletedHandler::wait_for_async_operation(
                Box::new(move |handler| {
                    profile
                        .ClearBrowsingData(kept_by_the_engine(), &handler)
                        .map_err(Error::WindowsError)
                }),
                Box::new(|result| result),
            )
            .expect("the engine erases what it kept");
            controller.Close().unwrap();
        }
        // The engine lets go of its files a moment after it is closed.
        let gone = (0..50).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            std::fs::remove_dir_all(&folder).is_ok()
        });
        assert!(gone, "the folder of the engine stays in the temp folder");
    }
}
