//! Паника, чья нагрузка паникует при освобождении.

/// Полезная нагрузка паники, чей Drop сам паникует, указанное число раз.
pub struct Bomb(pub u8);
impl Drop for Bomb {
    fn drop(&mut self) {
        if let Some(next) = self.0.checked_sub(1) {
            std::panic::panic_any(Self(next));
        }
    }
}
/// Вызвать `f`, которая паниковать не должна. Нагрузка чужой паники не
/// освобождается: её Drop обрушил бы сам тестовый процесс.
pub fn without_panic<R>(f: impl FnOnce() -> R) -> R {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|payload| {
        std::mem::forget(payload);
        panic!("паника worker вышла к владельцу")
    })
}
