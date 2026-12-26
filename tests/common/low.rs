//! Процесс с меткой целостности Low.
//!
//! Метка на exe для этого не годится: она понижает процесс, только если так велит
//! политика токена, а у процесса с правами администратора её нет.
use std::ffi::c_void;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

pub const LOW: u32 = 0x1000;
const INTEGRITY_LEVEL: i32 = 25;

#[repr(C)]
struct Label {
    sid: *const c_void,
    attributes: u32,
}
/// SID S-1-16-x: шесть байт центра и одна часть, сам уровень.
#[repr(C)]
struct LevelSid {
    revision: u8,
    parts: u8,
    authority: [u8; 6],
    level: u32,
}

#[link(name = "kernel32")]
// SAFETY: стандартные Windows ABI-сигнатуры, только для этого теста.
unsafe extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
}
#[link(name = "advapi32")]
// SAFETY: стандартные Windows ABI-сигнатуры, только для этого теста.
unsafe extern "system" {
    fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
    fn SetTokenInformation(token: *mut c_void, class: i32, data: *const c_void, len: u32) -> i32;
    fn GetTokenInformation(
        token: *mut c_void,
        class: i32,
        data: *mut c_void,
        len: u32,
        needed: *mut u32,
    ) -> i32;
}

/// Понизить этот процесс до Low, обратно нельзя. Возвращает уровень, который
/// после этого назвала система.
pub fn become_low() -> u32 {
    const QUERY_AND_ADJUST_DEFAULT: u32 = 0x8 | 0x80;
    const SE_GROUP_INTEGRITY: u32 = 0x20;
    let mut token = std::ptr::null_mut();
    // SAFETY: псевдодескриптор своего процесса, закрывать его не нужно.
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: выходной адрес доступен.
    let opened = unsafe { OpenProcessToken(process, QUERY_AND_ADJUST_DEFAULT, &raw mut token) };
    assert_ne!(opened, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: только что открытый HANDLE, другого владельца нет.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let sid = LevelSid {
        revision: 1,
        parts: 1,
        authority: [0, 0, 0, 0, 0, 16],
        level: LOW,
    };
    let label = Label {
        sid: (&raw const sid).cast(),
        attributes: SE_GROUP_INTEGRITY,
    };
    // SAFETY: label и sid живут до возврата, размер — их сумма.
    let lowered = unsafe {
        SetTokenInformation(
            token.as_raw_handle(),
            INTEGRITY_LEVEL,
            (&raw const label).cast(),
            (size_of::<Label>() + size_of::<LevelSid>()) as u32,
        )
    };
    assert_ne!(lowered, 0, "{}", std::io::Error::last_os_error());
    let mut answer = [0_u64; 16];
    let mut needed = 0;
    // SAFETY: буфер выровнен и доступен на указанный размер.
    let read = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            INTEGRITY_LEVEL,
            answer.as_mut_ptr().cast(),
            size_of_val(&answer) as u32,
            &raw mut needed,
        )
    };
    assert_ne!(read, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: система записала Label, а SID положила в этот же буфер.
    let sid = unsafe { (*answer.as_ptr().cast::<Label>()).sid.cast::<LevelSid>() };
    // SAFETY: SID уровня целостности всегда из одной части, выравнивание 4.
    unsafe { (*sid).level }
}
