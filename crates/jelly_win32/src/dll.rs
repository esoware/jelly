use windows::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};

use crate::error::Win32Error;

/// Keeps a DLL next to the exe from being loaded by name at run time, as tao and muda load
/// `uxtheme.dll`. A linker flag does the same for the exe's imports.
#[expect(unsafe_code, reason = "a foreign call that takes only a flag")]
pub fn search_system_dlls_only() -> Result<(), Win32Error> {
    // SAFETY: the call takes no pointer and changes only where later loads look.
    unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) }?;
    Ok(())
}
