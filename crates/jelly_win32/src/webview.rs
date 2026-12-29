use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_PROCESS_FAILED_KIND, COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
    ICoreWebView2_11, ICoreWebView2AcceleratorKeyPressedEventArgs2, ICoreWebView2Controller,
};
use webview2_com::{
    AcceleratorKeyPressedEventHandler, ContextMenuRequestedEventHandler, ProcessFailedEventHandler,
};
use windows::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use windows::core::Interface as _;

use crate::error::Win32Error;

/// tao and muda load `uxtheme.dll` by name, which would find a planted one next to the exe.
#[expect(unsafe_code, reason = "a foreign call that takes only a flag")]
pub fn search_system_dlls_only() -> Result<(), Win32Error> {
    // SAFETY: the call takes no pointer and changes only where later loads look.
    unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) }.map_err(Win32Error::Call)
}

/// The page still receives every key.
///
/// Handlers instead of webview settings, since the settings apply only from the next page load
/// and a runtime update has broken the key setting before. The error page has only a setting.
#[expect(unsafe_code, reason = "the webview's COM interfaces have no safe wrapper")]
pub fn lock_down_webview(controller: &ICoreWebView2Controller) -> Result<(), Win32Error> {
    let mut token = 0;

    let key_handler = AcceleratorKeyPressedEventHandler::create(Box::new(|_, args| {
        if let Some(args) = args {
            let args: ICoreWebView2AcceleratorKeyPressedEventArgs2 = args.cast()?;
            // SAFETY: `args` is live during the handler call.
            unsafe { args.SetIsBrowserAcceleratorKeyEnabled(false) }?;
        }
        Ok(())
    }));
    // SAFETY: the controller is live and `token` is writable.
    unsafe { controller.add_AcceleratorKeyPressed(&key_handler, &raw mut token) }?;

    // SAFETY: the controller is live.
    let webview: ICoreWebView2_11 = unsafe { controller.CoreWebView2() }?.cast()?;
    let menu_handler = ContextMenuRequestedEventHandler::create(Box::new(|_, args| {
        if let Some(args) = args {
            // SAFETY: `args` is live during the handler call.
            unsafe { args.SetHandled(true) }?;
        }
        Ok(())
    }));
    // SAFETY: the webview is live and `token` is writable.
    unsafe { webview.add_ContextMenuRequested(&menu_handler, &raw mut token) }?;
    // SAFETY: the webview is live.
    let settings = unsafe { webview.Settings() }?;
    // SAFETY: the settings belong to a live webview.
    unsafe { settings.SetIsBuiltInErrorPageEnabled(false) }?;
    Ok(())
}

/// The page stays blank after the renderer exits until something reloads it.
#[expect(unsafe_code, reason = "the webview's COM interfaces have no safe wrapper")]
pub fn on_renderer_exit(
    controller: &ICoreWebView2Controller,
    mut on_exit: impl FnMut() + 'static,
) -> Result<(), Win32Error> {
    // SAFETY: the controller is live.
    let webview = unsafe { controller.CoreWebView2() }?;
    let handler = ProcessFailedEventHandler::create(Box::new(move |_, args| {
        if let Some(args) = args {
            let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
            // SAFETY: `args` is live during the handler call and `kind` is writable.
            unsafe { args.ProcessFailedKind(&raw mut kind) }?;
            if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED {
                on_exit();
            }
        }
        Ok(())
    }));
    let mut token = 0;
    // SAFETY: the webview is live and `token` is writable.
    unsafe { webview.add_ProcessFailed(&handler, &raw mut token) }?;
    Ok(())
}
