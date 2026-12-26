//! То, чего честная сторона не делает: чужие объекты под именем канала и заявка
//! на вход в обход клиента.
use crate::segment::Segment;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

#[link(name = "kernel32")]
// SAFETY: стандартные Windows ABI-сигнатуры, только для этого теста.
unsafe extern "system" {
    fn CreateFileMappingW(
        file: *mut std::ffi::c_void,
        attributes: *const std::ffi::c_void,
        protection: u32,
        high: u32,
        low: u32,
        name: *const u16,
    ) -> *mut std::ffi::c_void;
    fn OpenFileMappingW(access: u32, inherit: i32, name: *const u16) -> *mut std::ffi::c_void;
    fn MapViewOfFile(
        section: *mut std::ffi::c_void,
        access: u32,
        high: u32,
        low: u32,
        len: usize,
    ) -> *mut std::ffi::c_void;
    fn UnmapViewOfFile(view: *const std::ffi::c_void) -> i32;
    fn GetCurrentProcess() -> *mut std::ffi::c_void;
    fn GetProcessTimes(
        process: *mut std::ffi::c_void,
        creation: *mut u64,
        exit: *mut u64,
        kernel: *mut u64,
        user: *mut u64,
    ) -> i32;
}

/// Начало сегмента, какой публикует сервер xipc 2.x. Имя занято, пока жив HANDLE.
pub fn version_2_server(name: &str) -> OwnedHandle {
    const READ_WRITE: u32 = 6;
    const PAGE_READWRITE: u32 = 4;
    // Больше страницы: меньшую секцию 3.0 считает собственной табличкой для 2.x.
    const SIZE: u32 = 8192;
    let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let no_file = std::ptr::without_provenance_mut(usize::MAX);
    // SAFETY: без файла секция живёт в файле подкачки; имя завершено нулём.
    let section = unsafe {
        CreateFileMappingW(
            no_file,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            SIZE,
            name.as_ptr(),
        )
    };
    assert!(!section.is_null(), "{}", std::io::Error::last_os_error());
    // SAFETY: только что созданный HANDLE, другого владельца нет.
    let section = unsafe { OwnedHandle::from_raw_handle(section) };
    // SAFETY: section открыта с полным доступом.
    let view = unsafe { MapViewOfFile(section.as_raw_handle(), READ_WRITE, 0, 0, 0) };
    assert!(!view.is_null(), "{}", std::io::Error::last_os_error());
    let word = |index: usize| {
        // SAFETY: оба слова лежат в начале отображённой секции.
        let word = unsafe { view.cast::<AtomicU32>().add(index) };
        // SAFETY: слово выровнено на 4 и доступно до UnmapViewOfFile.
        unsafe { &*word }
    };
    word(1).store(0x0002_0000, Ordering::Release);
    word(0).store(0x5853_484D, Ordering::Release);
    // SAFETY: адрес получен от MapViewOfFile, ссылок на него больше нет.
    unsafe { UnmapViewOfFile(view) };
    section
}

/// Удержать корень сервера, как его держит процесс, читающий в этот миг.
pub fn hold_root(name: &str) -> OwnedHandle {
    const READ: u32 = 4;
    let name: Vec<u16> = format!("{name}.r3").encode_utf16().chain([0]).collect();
    // SAFETY: имя завершено нулём и живёт до возврата.
    let root = unsafe { OpenFileMappingW(READ, 0, name.as_ptr()) };
    assert!(!root.is_null(), "{}", std::io::Error::last_os_error());
    // SAFETY: только что открытый HANDLE, другого владельца нет.
    unsafe { OwnedHandle::from_raw_handle(root) }
}

// Смещение и фазы — из x3_layout.h.
impl Segment {
    /// Состояние двери: фаза в младших 3 битах, в отказе за ней причина.
    pub const STATE: usize = 8;
    pub const OFFERED: u32 = 1;
    pub const CLAIMED: u32 = 2;
    pub const HELLO: u32 = 3;
    pub const REFUSED: u32 = 6;
    pub fn phase(&self) -> u32 {
        self.load(Self::STATE) & 7
    }
    /// Причина отказа.
    pub fn refusal(&self) -> u32 {
        assert_eq!(self.phase(), Self::REFUSED);
        self.load(Self::STATE) >> 3
    }
    /// Занять дверь от имени этого процесса и ничего не написать о себе: заявка
    /// остаётся незаконченной (CLAIMED) или закончена с пустой регистрацией (HELLO).
    pub fn claim(&self, phase: u32) {
        // SAFETY: псевдодескриптор своего процесса, закрывать его не нужно.
        let process = unsafe { GetCurrentProcess() };
        let mut times = [0_u64; 4];
        let [creation, exit, kernel, user] = &mut times;
        // SAFETY: четыре FILETIME доступны для записи.
        let known = unsafe { GetProcessTimes(process, creation, exit, kernel, user) };
        assert_ne!(known, 0, "{}", std::io::Error::last_os_error());
        // x3_time_hash: по нему сервер сверяет, что процесс — тот самый.
        let hash = times[0].wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 35;
        let claimed = u64::from(std::process::id()) << 32 | hash << 3 | u64::from(phase);
        // SAFETY: смещение заголовка лежит внутри отображённой секции.
        let state = unsafe { self.0.byte_add(Self::STATE) };
        // SAFETY: слово выровнено на 8 и доступно, пока жив self; доступ атомарный.
        let state = unsafe { &*state.cast::<AtomicU64>() };
        let offered = u64::from(Self::OFFERED);
        state
            .compare_exchange(offered, claimed, Ordering::AcqRel, Ordering::Acquire)
            .expect("дверь уже занята");
    }
}
