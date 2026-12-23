//! Счётчик дескрипторов общий на процесс, поэтому этот тест — единственный
//! в своём бинарнике: параллельные соседи меняли бы базовую линию.
use xshm::{CancellationToken, ChannelConfig, Server};

#[test]
fn repeated_raii_cleanup_keeps_handle_count_stable() {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    // SAFETY: стандартные Windows ABI-сигнатуры, только для измерения теста.
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetProcessHandleCount(process: *mut c_void, count: *mut u32) -> i32;
    }
    fn handles() -> u32 {
        let mut count = 0;
        // SAFETY: псевдодескриптор процесса всегда валиден и не закрывается.
        let process = unsafe { GetCurrentProcess() };
        // SAFETY: count доступен для записи всё время вызова.
        assert_ne!(unsafe { GetProcessHandleCount(process, &raw mut count) }, 0);
        count
    }
    let name = format!("xshm_handles_{}", std::process::id());
    // Одноразовая инициализация C-ядра — вне базовой линии.
    drop(Server::bind(&name, ChannelConfig::default()).unwrap());
    let before = handles();
    for _ in 0..32 {
        let server = Server::bind(&name, ChannelConfig::default()).unwrap();
        let token = CancellationToken::new().unwrap();
        let clone = token.clone();
        drop(token);
        clone.cancel().unwrap();
        drop(clone);
        drop(server);
    }
    assert_eq!(handles(), before);
}
