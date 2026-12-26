//! Права доступа к секциям канала и дескриптор из записи SDDL.

#[link(name = "kernel32")]
// SAFETY: стандартные Windows ABI-сигнатуры, только для этого теста.
unsafe extern "system" {
    fn OpenFileMappingW(access: u32, inherit: i32, name: *const u16) -> *mut std::ffi::c_void;
    fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
}
#[link(name = "advapi32")]
// SAFETY: стандартные Windows ABI-сигнатуры, только для этого теста.
unsafe extern "system" {
    fn GetKernelObjectSecurity(
        object: *mut std::ffi::c_void,
        parts: u32,
        descriptor: *mut std::ffi::c_void,
        length: u32,
        needed: *mut u32,
    ) -> i32;
    fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
        descriptor: *const std::ffi::c_void,
        revision: u32,
        parts: u32,
        text: *mut *mut u16,
        length: *mut u32,
    ) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        text: *const u16,
        revision: u32,
        descriptor: *mut *mut std::ffi::c_void,
        length: *mut u32,
    ) -> i32;
}

/// SELF-RELATIVE дескриптор безопасности.
pub fn descriptor(sddl: &str) -> std::sync::Arc<[u8]> {
    let text: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
    let (mut descriptor, mut length) = (std::ptr::null_mut(), 0);
    // SAFETY: запись завершена нулём, выходные адреса доступны.
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            text.as_ptr(),
            1,
            &raw mut descriptor,
            &raw mut length,
        )
    };
    assert_ne!(converted, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: система вернула length байт; память живёт до конца процесса.
    let bytes = unsafe { std::slice::from_raw_parts(descriptor.cast::<u8>(), length as usize) };
    bytes.into()
}

/// DACL и метка целостности секции в записи SDDL.
pub fn section_security(name: &str) -> String {
    const READ_CONTROL: u32 = 0x0002_0000;
    const DACL_AND_LABEL: u32 = 0x4 | 0x10;
    let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // SAFETY: имя завершено нулём и живёт до возврата.
    let section = unsafe { OpenFileMappingW(READ_CONTROL, 0, name.as_ptr()) };
    assert!(!section.is_null());
    let mut descriptor = [0_u64; 128];
    let (mut needed, mut text, mut length) = (0, std::ptr::null_mut(), 0);
    // SAFETY: section открыта с READ_CONTROL, буфер выровнен и размер верен.
    let read = unsafe {
        GetKernelObjectSecurity(
            section,
            DACL_AND_LABEL,
            descriptor.as_mut_ptr().cast(),
            size_of_val(&descriptor) as u32,
            &raw mut needed,
        )
    };
    // SAFETY: section больше не нужна.
    unsafe { CloseHandle(section) };
    assert_ne!(read, 0);
    // SAFETY: дескриптор заполнен системой, выходные адреса доступны.
    let converted = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor.as_ptr().cast(),
            1,
            DACL_AND_LABEL,
            &raw mut text,
            &raw mut length,
        )
    };
    assert_ne!(converted, 0);
    // SAFETY: система вернула length символов; память живёт до конца процесса.
    let text = unsafe { std::slice::from_raw_parts(text, length as usize) };
    String::from_utf16_lossy(text)
}
