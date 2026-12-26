//! Счётчик дескрипторов общий на процесс, поэтому этот тест — единственный
//! в своём бинарнике: параллельные соседи меняли бы базовую линию.
use std::time::Duration;
use xshm::{
    Beacon, CancellationToken, ChannelConfig, Client, ConnectBudget, DispatchClientOptions, Error,
    PrivateNamespace, Security, Server, ServerTrust, ServerWatch, Wait, WatchOptions,
};

const LIMIT: Duration = Duration::from_secs(5);

/// Всё, что открывает HANDLE: удачи, отказы и приватное пространство.
fn cycle(name: &str) {
    let namespace = PrivateNamespace::open(name).unwrap();
    let config = ChannelConfig {
        namespace: Some(namespace.clone()),
        ..ChannelConfig::default()
    };
    let mut server = Server::bind(name, config).unwrap();
    let beacon = Beacon::open_with(name, Security::CurrentUser, Some(namespace.clone())).unwrap();
    beacon.raise().unwrap();
    std::thread::scope(|scope| {
        let connect = || Client::connect_in(name, &namespace, ServerTrust::SameUser, LIMIT, None);
        let connecting = scope.spawn(connect);
        let mut session = server.accept(Wait::For(LIMIT), None).unwrap();
        let mut client = connecting.join().unwrap().unwrap();
        assert!(matches!(connect(), Err(Error::Busy)));
        client.try_send(b"data").unwrap();
        session.wait_readable(Wait::For(LIMIT), None).unwrap();
    });
    // Одно пространство держит сервер, другое — только сам наблюдатель.
    let missing = PrivateNamespace::open(&format!("{name}_watch")).unwrap();
    for (namespace, present) in [(namespace, true), (missing, false)] {
        let options = WatchOptions {
            namespace: Some(namespace),
            ..WatchOptions::default()
        };
        let mut watch = ServerWatch::open(name, options).unwrap();
        let short = Wait::For(Duration::from_millis(1));
        assert_eq!(watch.wait_present(short, None).is_ok(), present);
        if let Some(server) = watch.current().unwrap() {
            let gone = watch.wait_gone(server.instance, Wait::Immediate, None);
            assert!(matches!(gone, Err(Error::Timeout)), "{gone:?}");
        }
    }
    let missing = Client::connect(name, ServerTrust::SameUser, LIMIT, None);
    assert!(matches!(missing, Err(Error::NotFound)));
    let options = DispatchClientOptions::default();
    let missing = Client::connect_dispatch(name, 1, "", options, ConnectBudget::Attempt, None);
    assert!(matches!(missing, Err(Error::NotFound)));
    let token = CancellationToken::new().unwrap();
    let clone = token.clone();
    drop(token);
    clone.cancel().unwrap();
}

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
    // Одноразовая инициализация C-ядра и системы — вне базовой линии.
    for _ in 0..4 {
        cycle(&name);
    }
    let before = handles();
    for _ in 0..32 {
        cycle(&name);
    }
    assert_eq!(handles(), before);
}
