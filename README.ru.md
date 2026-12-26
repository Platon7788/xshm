# xshm 2.0

Безопасный обмен между процессами Windows 10 и новее, x86 и x64, на Rust. Протокол
реализует единственное C-ядро **xipc**, 3.0.0 или новее (3.x), из
[`xhook/ipc`](https://github.com/Platon7788/xhook/tree/main/ipc). Программы на C и
C++ берут то же ядро напрямую; Rust добавляет владение, проверку времени жизни,
отмену и фоновые потоки с ограниченными очередями.

**Переходите с xshm 1.x?** Версии 1.x и 2.0 друг с другом не соединяются: обе стороны
канала обновляют вместе. Начните с [MIGRATION.md](MIGRATION.md).

## Первый обмен

Сервер, клиент, сообщение туда и обратно:

```rust
use std::time::Duration;
use xshm::{ChannelConfig, Client, ClientConnectOptions, ConnectBudget, Server, Wait};

fn main() -> xshm::Result<()> {
    let limit = Duration::from_secs(5);
    let name = format!("xshm_readme_ru_{}", std::process::id());
    let mut server = Server::bind(&name, ChannelConfig::default())?;

    // Обычно это другой процесс. Он может запуститься и раньше сервера.
    let client = std::thread::spawn(move || -> xshm::Result<Vec<u8>> {
        let options = ClientConnectOptions::default();
        let budget = ConnectBudget::For(limit);
        let mut client = Client::connect_when_available(&name, options, budget, None)?;
        client.try_send(b"ping")?;
        client.wait_readable(Wait::For(limit), None)?;
        let mut buffer = vec![0; 65_535];
        let len = client.receive_into(&mut buffer)?;
        buffer.truncate(len);
        Ok(buffer)
    });

    let mut session = server.accept(Wait::For(limit), None)?;
    session.wait_readable(Wait::For(limit), None)?;
    let mut buffer = vec![0; 65_535];
    let len = session.receive_into(&mut buffer)?;
    session.try_send(&buffer[..len])?;

    assert_eq!(client.join().unwrap()?, b"ping");
    Ok(())
}
```

Другие примеры собираются вместе с крейтом:
[`examples/recipes.rs`](examples/recipes.rs).

## Какой тип взять

| Нужно | Сервер | Клиент |
|---|---|---|
| один клиент за раз | `Server`, `Session` | `Client::connect`, `connect_when_available` |
| до 256 клиентов, свой цикл | `MultiServer` | `Client::connect_multi` |
| то же, и решать, кого пускать | `DispatchServer` | `Client::connect_dispatch` |
| то же в фоновом потоке | `DispatchWorker` | `ClientWorker` поверх любого подключённого `Client` |
| только знать, есть ли сервер | — | `ServerWatch` |

Имена у всех видов общие: двух серверов с одним именем не бывает.

## Что знать до первой строки

**Отправка.** `try_send` ничего не теряет и без места возвращает `Full`.
`send_overwriting` вытесняет старые непрочитанные сообщения и возвращает их число.
После `Full` ждут в `wait_for_space`, а сервер многих клиентов просит через
`request_writable` одно событие `Writable`.

**Последние сообщения.** `SendClosed` значит: пир ушёл, но сказанное им ещё не
прочитано. Читайте до `Disconnected`, потом закрывайте:

```rust
use xshm::{Client, Error, Result};

fn send_or_drain(client: &mut Client, message: &[u8], buffer: &mut Vec<u8>) -> Result<()> {
    match client.try_send(message) {
        Err(Error::SendClosed) => loop {
            match client.receive_into(buffer) {
                Ok(len) => println!("{:?}", &buffer[..len]),
                Err(Error::BufferTooSmall { required }) => buffer.resize(required, 0),
                Err(Error::Disconnected(_)) => return Ok(()), // прочитано всё
                Err(error) => return Err(error),
            }
        },
        other => other,
    }
}
```

**Подключение со сроком ждёт только сервера и места.** `AccessDenied`,
`VersionMismatch`, `Untrusted` и отказы системы приходят сразу, даже при
`ConnectBudget::Infinite`. Повторяет после них само приложение, с паузой.
`ConnectBudget::Attempt` — одна попытка; живого сервера и она ждёт до
`handshake_timeout`.

**Смерть пира замечает ожидание**, а не отправка. Кто только отправляет, изредка
вызывает `check_peer`.

**Отправлено не значит прочитано.** `CommandCompletion` и `stop_after_drain` говорят,
что сообщение лежит в общей памяти, а не что пир его прочёл.

**Между вызовами ничего не происходит.** У `Server`, `MultiServer` и `DispatchServer`
нет своего потока: клиенты входят, только пока выполняется `accept` или `next_event`.

## Сервер многих клиентов в фоновом потоке

```rust
use xshm::*;

fn serve(lobby: &str) -> Result<DispatchWorker> {
    DispatchWorker::start_with_admission(
        lobby,
        DispatchOptions::default(),
        QueueLimits::default(),
        |registration| registration.revision == 1, // впустить?
        |sender, event| match event {
            DispatchWorkerEvent::Message { peer, data, .. } => {
                if let Ok(completion) = sender.submit_try_send(&peer, data) {
                    drop(completion); // итог здесь не важен
                }
            }
            DispatchWorkerEvent::Failed { error } => eprintln!("сервер остановлен: {error}"),
            _ => {}
        },
    )
}

/// Дождаться и сервера, и свободного места.
fn register(lobby: &str, stop: &CancellationToken) -> Result<Client> {
    let options = DispatchClientOptions {
        when_full: WhenFull::Wait,
        ..Default::default()
    };
    let budget = ConnectBudget::Infinite;
    let (client, _info) = Client::connect_dispatch(lobby, 1, "app", options, budget, Some(stop))?;
    Ok(client)
}
```

- Ресурсы заводите по `Connected`, убирайте по `Disconnected`: допуск не обещает, что
  клиент дождётся ответа.
- Очередь ограничена числом команд и байтами. Методы `submit_*_owned` забирают
  `Vec<u8>` без копии и считают его **capacity**; при отказе `OwnedSendError`
  возвращает вектор. Две копии обмена остаются: в общую память и из неё.
- `stop` отменяет очередь, `stop_after_drain` сначала досылает её. Оба ждут
  обработчиков, поэтому из самого обработчика их звать нельзя.
- Не останавливайте и не освобождайте worker в `DllMain`: под блокировкой загрузчика
  его поток не завершится, и ожидание не кончится никогда.
- Паника перехватывается только при `panic=unwind`. При `panic=abort` она завершает
  процесс.

## Есть ли сервер

```rust
use xshm::{CancellationToken, Result, ServerWatch, Wait, WatchOptions};

fn follow(name: &str, stop: &CancellationToken) -> Result<()> {
    let mut watch = ServerWatch::open(name, WatchOptions::default())?;
    loop {
        let server = watch.wait_present(Wait::Infinite, Some(stop))?; // спит
        println!("сервер {} работает", server.pid);
        watch.wait_gone(server.instance, Wait::Infinite, Some(stop))?; // остановлен или убит
        println!("сервера {} больше нет", server.pid);
    }
}
```

Ошибка наблюдателя значит «узнать нельзя», а не «сервера нет». Если есть подключение,
ждите конца `Client::server_instance`: увиденный раньше сервер мог быть другим.

## Безопасность

- Сервер говорит, кого пускать: `Security`. По умолчанию — этого пользователя и
  SYSTEM, с меткой от Medium.
- Клиент говорит, кого считать сервером: `ServerTrust`. По умолчанию — сервер того же
  пользователя, SYSTEM или Administrators. Для сервера другого пользователя нужны и
  `ServerTrust::AnyUser` здесь, и подходящая `Security` там. Клиент от Medium к серверу
  Low не подключается никогда.
- `PrivateNamespace` не даёт другому пользователю занять имя первым. Обе стороны
  описывают его одной границей и одним конструктором:

```rust
use xshm::*;

fn private() -> Result<PrivateNamespace> {
    PrivateNamespace::open("my_app")
}
fn bind(name: &str) -> Result<Server> {
    let config = ChannelConfig {
        namespace: Some(private()?),
        ..Default::default()
    };
    Server::bind(name, config)
}
fn connect(name: &str) -> Result<Client> {
    let options = ClientConnectOptions {
        namespace: Some(private()?),
        ..Default::default()
    };
    Client::connect_when_available(name, options, ConnectBudget::Infinite, None)
}
```

Кого пустила `Security`, тот может писать в общую память. Длины и позиции проверяет
ядро, поэтому за пределы буферов запись не выведет, а смысл сообщений проверяйте сами.
`peer_pid` у сервера и всё в `Registration` назвал клиент. `client_id`, номер места и
раскладка у клиента — только для показа.

## Сборка

Rust 1.100+, Windows MSVC. Для сборки из исходников нужны CMake 4 и инструменты
MSVC C/C++. Задайте ровно один источник, всегда абсолютным путём:

```powershell
$env:XIPC_SOURCE_DIR = 'D:/GitHub/VsProjects/xhook/ipc'
cargo test --workspace
# либо XIPC_SDK_PREFIX: установленный hosted Release SDK, xipc 3.0.0 или новее (3.x)
```

Путь относительно проекта задайте через Cargo, в `.cargo/config.toml`:

```toml
[env]
XIPC_SDK_PREFIX = { value = "sdk/xipc-x64", relative = true }
```

```toml
[dependencies]
xshm = { path = "../xshm" }
```

- Архитектура SDK и его статический или динамический Release CRT должны совпадать с
  Rust. В этом репозитории CRT статический. Debug CRT и сборка без CRT отвергаются.
- Компилятор C сверяет каждое объявление `xipc-sys` с заголовками xipc. Ядро другой
  старшей версии, новый код или новое поле останавливают сборку.
- Смена источника, CRT, флагов или набора инструментов пересобирает `xipc-sys`. Cargo
  сравнивает время файлов, а установка SDK сохраняет прежнее: после замены SDK по тому
  же пути выполните `cargo clean -p xipc-sys` или возьмите новый каталог.

## Проверки

GitHub CI не используется, всё выполняется локально: Debug и Release, обе цели.
Команды — в [README.md](README.md#verification), матрица процессов C и Rust — в
[INTEROP.md](INTEROP.md).

## Дальше

[MIGRATION](MIGRATION.md) — переход с 1.x · [CHANGELOG](CHANGELOG.md) — изменения ·
[INTEROP](INTEROP.md) — договор с C и между версиями · `cargo doc --open` — API.

Лицензия MIT.
