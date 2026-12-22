//! Per-user Gemini secret storage via Windows Credential Manager.
use windows::Win32::Security::Credentials::{
    CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW, CredWriteW,
};
use windows::core::HSTRING;

const TARGET: &str = "Primus.Gemini.APIKey";

pub fn read() -> windows::core::Result<Option<String>> {
    let mut ptr = std::ptr::null_mut();
    let target = HSTRING::from(TARGET);
    // SAFETY: Credential Manager allocates ptr which is released with CredFree.
    let result = unsafe { CredReadW(&target, CRED_TYPE_GENERIC, None, &mut ptr) };
    if result.is_err() {
        return Ok(None);
    }
    let credential = unsafe { &*ptr };
    let bytes =
        unsafe { std::slice::from_raw_parts(credential.CredentialBlob, credential.CredentialBlobSize as usize) };
    let value = String::from_utf8(bytes.to_vec()).ok();
    unsafe { CredFree(ptr.cast()) };
    Ok(value)
}

pub fn write(key: &str) -> Result<(), String> {
    if key.is_empty() || key.len() > 5000 {
        return Err("API key length is invalid.".into());
    }
    let target = HSTRING::from(TARGET);
    let user = HSTRING::from("Primus");
    let mut credential = CREDENTIALW::default();
    credential.Type = CRED_TYPE_GENERIC;
    credential.TargetName = windows::core::PWSTR(target.as_ptr() as *mut _);
    credential.UserName = windows::core::PWSTR(user.as_ptr() as *mut _);
    credential.CredentialBlob = key.as_ptr() as *mut u8;
    credential.CredentialBlobSize = key.len() as u32;
    credential.Persist = CRED_PERSIST_LOCAL_MACHINE;
    // SAFETY: pointers reference live UTF-16 and key buffers for the call.
    unsafe { CredWriteW(&credential, 0) }.map_err(|e| e.to_string())
}

pub fn delete() {
    let target = HSTRING::from(TARGET);
    let _ = unsafe { windows::Win32::Security::Credentials::CredDeleteW(&target, CRED_TYPE_GENERIC, None) };
}
