//! Разделяемая память канала глазами постороннего процесса: порча кольца.
use std::sync::atomic::{AtomicU32, Ordering};

/// Отображение двери — секции одной сессии. Имя двери случайное и лежит в корне
/// сервера, пока дверь предлагается: открывайте её до `accept` и `next_event`.
pub struct Segment(pub(crate) *mut std::ffi::c_void);
#[link(name = "kernel32")]
// SAFETY: стандартные Windows ABI-сигнатуры, только для этого теста.
unsafe extern "system" {
    fn OpenFileMappingW(access: u32, inherit: i32, name: *const u16) -> *mut std::ffi::c_void;
    fn MapViewOfFile(
        section: *mut std::ffi::c_void,
        access: u32,
        high: u32,
        low: u32,
        len: usize,
    ) -> *mut std::ffi::c_void;
    fn UnmapViewOfFile(view: *const std::ffi::c_void) -> i32;
    fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
}
impl Segment {
    // Смещения из x3_layout.h. Каждое сверяется с известным значением до
    // порчи: ошибка в смещении — явный провал теста, а не чужая запись.
    pub const MAGIC: usize = 0;
    pub const VERSION: usize = 4;
    /// Описатели колец: смещение, ёмкость, пределы числа и длины сообщений.
    pub const S2C: usize = 72;
    pub const C2S: usize = 88;
    /// Младшая половина позиции записи в заголовке кольца.
    pub const WRITE_POS: usize = 0;
    /// Имя двери, которую сервер предлагает следующему клиенту.
    pub fn door_name(name: &str) -> String {
        const READ: u32 = 4;
        const WORD: usize = 16;
        let root = Self::map(&format!("{name}.r3"), READ);
        assert_eq!(root.load(Self::MAGIC), 0x5853_484D, "magic корня");
        assert_eq!(root.load(Self::VERSION), 0x0003_0000, "version корня");
        let (low, high) = (root.load(WORD), root.load(WORD + 4));
        assert!((low, high) != (0, 0), "сервер ещё не предлагает места");
        assert_eq!(low & 1, 0, "у сервера нет свободного места");
        format!("{name}.d{high:08x}{low:08x}")
    }
    pub fn open(name: &str) -> Self {
        const READ_WRITE: u32 = 6;
        Self::map(&Self::door_name(name), READ_WRITE)
    }
    fn map(name: &str, access: u32) -> Self {
        let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        // SAFETY: имя завершено нулём и живёт до возврата.
        let section = unsafe { OpenFileMappingW(access, 0, name.as_ptr()) };
        assert!(!section.is_null());
        // SAFETY: section только что открыт с этими правами.
        let view = unsafe { MapViewOfFile(section, access, 0, 0, 0) };
        // SAFETY: дескриптор больше не нужен, отображение держит секцию само.
        unsafe { CloseHandle(section) };
        assert!(!view.is_null());
        Self(view)
    }
    pub fn word(&self, offset: usize) -> &AtomicU32 {
        // SAFETY: смещения заголовков лежат внутри отображённой секции.
        let word = unsafe { self.0.byte_add(offset) };
        // SAFETY: слово выровнено на 4 и доступно, пока жив self; доступ атомарный.
        unsafe { &*word.cast::<AtomicU32>() }
    }
    pub fn load(&self, offset: usize) -> u32 {
        self.word(offset).load(Ordering::Acquire)
    }
    pub fn ring(&self, descriptor: usize, field: usize) -> &AtomicU32 {
        self.word(self.load(descriptor) as usize + field)
    }
    /// Сегмент устроен так, как считает тест: до этого ring вызывать нельзя.
    pub fn verify(&self, layout: &xshm::Layout) {
        assert_eq!(self.load(Self::MAGIC), 0x5853_484D, "magic");
        assert_eq!(self.load(Self::VERSION), 0x0003_0000, "version");
        let c2s_offset = 384 + 64 + layout.s2c.capacity;
        for (name, descriptor, offset, ring) in [
            ("s2c", Self::S2C, 384, layout.s2c),
            ("c2s", Self::C2S, c2s_offset, layout.c2s),
        ] {
            let actual = [0, 4, 8, 12].map(|field| self.load(descriptor + field));
            let expected = [
                offset,
                ring.capacity,
                ring.max_messages,
                ring.max_message_size,
            ];
            assert_eq!(actual, expected, "описатель {name}");
        }
    }
}
impl Drop for Segment {
    fn drop(&mut self) {
        // SAFETY: адрес получен от MapViewOfFile, ссылок на него уже нет.
        unsafe { UnmapViewOfFile(self.0) };
    }
}
