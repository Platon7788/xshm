# Переход на xshm 2.0 и xipc 3.0

Для тех, чьи программы обмениваются данными через xshm (Rust) или xipc (C и C++). Одна
правка на обоих языках: протокол, права и часть вызовов другие.

**Главное: 1.x и 2.0 друг с другом не соединяются.** То же с xipc 2.x и 3.0 и с любыми
разными старшими версиями, кто бы ни был новее. Все программы, которые открывают один
канал, пересобирают и обновляют вместе.

- [Что сделать по шагам](#что-сделать-по-шагам)
- [Чего компилятор не покажет](#чего-компилятор-не-покажет)
- [Rust: было и стало](#rust-было-и-стало)
- [C и C++: было и стало](#c-и-c-было-и-стало)
- [Права и приватные пространства](#права-и-приватные-пространства)
- [Если встретятся старый и новый процессы](#если-встретятся-старый-и-новый-процессы)
- [Чего ждать не стоит](#чего-ждать-не-стоит)

## Что сделать по шагам

**1. Найдите всех участников канала.** Имя канала ищите во всех своих проектах, в
библиотеках и в DLL, которые загружаются в чужие процессы. Забытый участник не
соединится, а ждущий бесконечно ещё и промолчит. Пользуетесь `prof-shm` — вьюер и все
профилируемые программы тоже пересобирают вместе.

**2. Решите, когда обновляетесь.** Кто берёт xshm или xhook по пути к папке, получит
новую версию при следующей сборке. Нужно остаться на прежней — возьмите отдельную
копию: xshm 1.2.2, коммит `4d6e4fb`, и xhook с xipc 2.3.2, коммит `fe6133a`. Все
участники канала должны остаться на ней вместе.

**3. Обновите сборку.** Сначала новый xhook, сразу за ним новый xshm: между этими двумя
шагами сборка не пройдёт, потому что xshm не берёт ядро другой старшей версии.

- Rust: Rust 1.100 или новее, `XIPC_SOURCE_DIR` — папка `ipc` нового xhook, либо
  `XIPC_SDK_PREFIX` — установленный SDK 3.x. Старое ядро останавливает сборку.
- CMake: `find_package(xipc 3 CONFIG REQUIRED)`; запрос версии 2 новый SDK отклонит.
- CMake через xhook: `find_package(xhook 3 CONFIG REQUIRED)`; запросы 2 и 2.1 новый
  пакет отклонит. Номер xhook поднят из-за ядра обмена, API перехватов прежний. Если
  нужны только перехваты, поменяйте номер в `find_package` и в своей проверке
  `XHOOK_VERSION_MAJOR`, если она есть. Программу, которая сверяет
  `xhook_abi_version()` с `XHOOK_VERSION_NUM`, пересоберите обязательно: собранная с
  прежними заголовками новую DLL не примет.
- **`find_package(xhook)` и `find_package(xipc)` без номера версию не проверяют**, и та
  же строка молча даст xipc 3.0. Пока переходите, поставьте в коде проверку:

  ```c
  #include <xipc/xipc.h>
  #if XIPC_VERSION_MAJOR != 3
  #error xipc 3.x is required
  #endif
  ```

  То же в CMake, после `find_package(xhook)`; у прежних пакетов переменной нет, и
  проверка тоже остановит сборку:

  ```cmake
  if(NOT xhook_ipc_VERSION VERSION_GREATER_EQUAL 3 OR NOT xhook_ipc_VERSION VERSION_LESS 4)
      message(FATAL_ERROR "xipc 3.x is required")
  endif()
  ```

**4. Соберите и исправьте ошибки по таблицам** [Rust](#rust-было-и-стало) или
[C](#c-и-c-было-и-стало). Имена удалённого, для поиска заранее:

```powershell
# Rust
rg 'lobby_exists|clear_if_stale|retry_delay|channel_name|MultiClientOptions|AdmissionPanicked|HandshakeFailed|wait_timeout|lobby_timeout|response_timeout|channel_timeout|channel_connect_timeout|lobby_layout' .
# C и C++
rg 'xipc_lobby_exists|clear_if_stale|_presence|xipc_conn_generation|retry_delay_ms|slot_timeout_ms|xipc_multi_client_options|xipc_multi_slot|xipc_dispatch_slot|\.admit\b|lobby_timeout_ms|channel_timeout_ms' .
```

**5. Прочтите [список того, чего компилятор не покажет](#чего-компилятор-не-покажет)**
и пройдите по нему свой код. Большая часть поломок после перехода — отсюда.

**6. Обновите разом:** остановите все старые программы, серверы и клиенты, поставьте новые,
запустите. Старый процесс, который ещё держит объекты канала, не даст новому серверу
запуститься: `VersionMismatch`.

**7. Проверьте на настоящих процессах**, а не только тестами внутри одного:

| Проверка | Что должно быть |
|---|---|
| клиент запущен раньше сервера | подключается, когда сервер появился |
| сервер убит посреди обмена и запущен снова | клиент видит конец и подключается к новому |
| сервер прощается и сразу уходит | клиент прочёл прощание |
| мест нет | клиент получает `NoFreeSlot` либо ждёт, как вы выбрали |
| клиент и сервер с разными правами или пользователями | подключаются либо получают понятный отказ |

## Чего компилятор не покажет

Код собирается, но ведёт себя иначе. Имена Rust; в скобках — C, если имя другое.

| Что изменилось | Кого касается | Что сделать |
|---|---|---|
| Отправка ушедшему пиру даёт `SendClosed` (`XIPC_E_SEND_CLOSED`), пока есть непрочитанное; раньше `Disconnected` (`NOT_CONNECTED`) | всех, кто по ошибке отправки закрывает соединение | [дочитать, потом закрыть](#последнее-сообщение) |
| Подключение со сроком и без срока ждёт только сервера и места. `AccessDenied`, `VersionMismatch`, `Untrusted`, `ObjectTypeMismatch`, `KernelCall` приходят сразу | кто полагался на повторы внутри вызова | повторять самому, [с паузой](#повторы) |
| Истёкший срок `connect_when_available` и `connect_multi` (`*_connect_wait`, `xipc_multi_client_connect`) — всегда `Timeout`; раньше бывали `NotFound`, `Busy`, `NoFreeSlot`. Одна попытка отвечает ими по-прежнему | ветка `Err(NotFound) => запустить сервер` после срока молча перестанет работать | сменить её на `Timeout` либо спросить `ServerWatch::current()` |
| Клиент проверяет, кто создал сервер | сервер другого пользователя; клиент-служба SYSTEM у сервера обычного пользователя | `ServerTrust::AnyUser` (`XIPC_TRUST_ANY_USER`) |
| Клиент от Medium не подключается к серверу Low | сервер в песочнице | запустить сервер с меткой от Medium; настройки, которая это обходит, нет |
| Допуск Dispatch не обещает подключения | кто заводит ресурсы в обработчике допуска | заводить по `Connected` (`CLIENT_CONNECT`) |
| По умолчанию клиент Dispatch при нехватке мест получает `NoFreeSlot` сразу, при любом сроке | кто ждал места | `when_full: WhenFull::Wait` |
| `Fault` (`XIPC_DEV_ERROR`) о клиенте, который не вошёл, больше не приходит | кто заводил ресурсы в допуске и освобождал по нему: **будет утечка** | заводить по `Connected` (`CLIENT_CONNECT`), освобождать по `Disconnected` |
| `submit_disconnect` не ждёт отложенных lossless-команд | кто прощается последним сообщением и сразу отключает | сначала [дождаться подтверждения](#worker) |
| Смерть пира замечает ожидание, отправка — нет | кто только отправляет с вытеснением | изредка `check_peer` (`xipc_conn_check_peer`) |
| Отказ ожидания `KernelCall` (`XIPC_E_NT`) сессию не кончает | цикл, который ждал конца сессии | повторять не бесконечно или закрыть |
| `bind` (`*_start`) сразу после гибели прежнего сервера ждёт до 6,3 с, в приватном пространстве дольше; отменить нельзя | запуск из потока интерфейса | вызывать в другом потоке |
| `bind` может вернуть `SecurityMismatch`: имя ещё держат с другой политикой | кто меняет `Security` между запусками | закрыть прежних участников; раньше сервер молча работал со старыми правами |
| Сервер остановился или умер посреди подключения: `NotFound` | кто ждал `Disconnected` (`NOT_CONNECTED`, `PEER_DIED`) | сменить ветку |
| Число мест вне 1…256: `InvalidArgument` | проверки на `InvalidConfig` | сменить ветку |
| `receive_batch: 0` (`recv_batch`) значит 32, а не 1 | кто писал 0 | нужна 1 — написать 1 |
| `discovery_fallback`: не длиннее 10 с, отключить нельзя; ноль — ошибка | кто писал ноль, `None` или больше | взять умолчание |
| Срок рукопожатия — от 1 мс до 10 минут, иначе ошибка; раньше у Multi обрезался до 8 с | нулевой и бесконечный срок | задать конечный |
| Single и Multi с одним именем рядом не живут | кто так делал | `NameCollision`: развести имена |
| Приватное пространство держат серверы, подключения и маяки, а не ваше описание | кто открывал его, чтобы удержать | держать сервер |
| Маяк не слышит маяка прежней версии | маяк общий с необновлённой программой | обновить вместе |
| Дескриптор безопасности с маской `0x00100007` клиенту мал | свой `Descriptor` | дать `0x00120007`, владельцу — и запись |
| `DisconnectReason` после `disconnect` — настоящая, если клиент ушёл раньше | кто считал каждую своей (`Local`) | не считать |
| Команды в очереди worker при уходе пира получают `Disconnected`, а не `WorkerStopped` | разбор исходов | добавить ветку |
| `Debug` событий печатает длину вместо байтов | кто писал сообщения в журнал так | печатать `data` |

Только в C и C++:

| Что изменилось | Что сделать |
|---|---|
| Занятый сервер Single: `XIPC_E_NO_FREE_SLOT`, раньше `XIPC_E_ALREADY_CONNECTED`. В Rust по-прежнему `Busy` | сменить сравнение. `ALREADY_CONNECTED` остался у `xipc_server_accept` |
| `XIPC_E_PEER_DIED` и `XIPC_E_HANDSHAKE_FAILED` больше не приходят | о смерти говорит `xipc_conn_end_reason` |
| Повторный `xipc_wait_readable` после конца даёт в `*reason` причину, а не `NONE` | — |
| `start` и `connect` на открытом `xipc_conn`: `INVALID_ARG`, раньше прежнее соединение молча терялось | сначала `stop` или `close` |
| Функция допуска, возвращавшая `bool` и приведённая к новому типу, — ошибка, даже если собралась | вернуть `XIPC_ADMIT` или `XIPC_REJECT`, [пример](#допуск-в-c) |
| Из допуска `next`, `send` и `request_writable` отвечают `NOT_READY`, раньше `INVALID_ARG` | — |
| После `stop` из допуска ни один поток не должен звать `wake` | снять доступ под своим замком до `stop` |
| `xipc_layout_segment_size` — 512 байт и ёмкости, раньше 256 | не хранить прежнее число |

### Последнее сообщение

```rust
// было: последнее сообщение терялось
Err(Error::Disconnected(_)) => return Ok(()),

// стало
Err(Error::SendClosed) => loop {
    match client.receive_into(&mut buffer) {
        Ok(len) => handle(&buffer[..len]),
        Err(Error::BufferTooSmall { required }) => buffer.resize(required, 0), // кадр цел
        Err(Error::Disconnected(_)) => return Ok(()),                          // прочитано всё
        Err(error) => return Err(error),
    }
},
Err(Error::Disconnected(_)) => return Ok(()),
```

```c
// было
xipc_status s = xipc_try_send(c, p, n);
if (s == XIPC_E_NOT_CONNECTED) xipc_client_close(c);

// стало
if (s == XIPC_E_SEND_CLOSED) {
    while ((s = xipc_recv(c, buf, cap, &len)) == XIPC_OK) handle(buf, len);
    // XIPC_E_BUFFER_TOO_SMALL: кадр цел, увеличьте буфер до len и читайте дальше
}
if (s == XIPC_E_NOT_CONNECTED) xipc_client_close(c);
```

`SendClosed` приходит и из ожидания места. Обрабатывайте его и там.

### Повторы

```rust
fn persistent(name: &str, stop: &CancellationToken) -> Result<Client> {
    let options = ClientConnectOptions::default();
    loop {
        let budget = ConnectBudget::Infinite;
        match Client::connect_when_available(name, options.clone(), budget, Some(stop)) {
            Err(error @ (Error::AccessDenied | Error::VersionMismatch | Error::KernelCall { .. })) => {
                report(&error);
                pause(stop)?; // без паузы цикл займёт процессор
            }
            other => return other,
        }
    }
}
```

## Rust: было и стало

Все новые вызовы собраны в примерах [`examples/recipes.rs`](examples/recipes.rs): их
можно копировать.

### Подключение

| Было | Стало |
|---|---|
| `Client::connect(name, Wait::For(d), cancel)` | `Client::connect(name, ServerTrust::SameUser, d, cancel)`: одна попытка, `d` — срок ответа сервера |
| `Client::connect(name, Wait::Infinite, cancel)`, нужна одна попытка | `Client::connect(name, trust, d, cancel)`, `d` не больше 10 минут |
| `Client::connect(name, Wait::Infinite, cancel)`, нужно дождаться сервера | `Client::connect_when_available(name, options, ConnectBudget::Infinite, cancel)` |
| `Client::connect_in(name, ns, wait, cancel)` | `connect_in(name, ns, trust, handshake_timeout, cancel)` |
| `connect_dispatch(lobby, revision, name, options, cancel)` | `connect_dispatch(lobby, revision, name, options, budget, cancel)`; прежнее поведение — `ConnectBudget::Attempt`, свой цикл повторов — `For(d)` или `Infinite` |
| `connect_multi(base, MultiClientOptions { .. }, ..)` | `connect_multi(base, ClientConnectOptions { .. }, ..)` |
| поле `security` у клиента | `trust: ServerTrust`. **Не переводите механически:** `security` говорила, кого пустить к объектам клиента, `trust` — какому серверу верить |
| `retry_delay` | удалено |
| `DispatchClientOptions { lobby_timeout, response_timeout, channel_timeout, .. }` | `{ handshake_timeout, discovery_fallback, when_full, trust, namespace }` |
| `DispatchConnectionInfo::channel_name` | удалено: отдельного канала нет. Вместо него `server: ServerInstance` |
| `is_connected`, `layout`, `peer_pid` с `&mut self` | с `&self`; вызовы менять не нужно |
| — | `Client::server_instance`, `check_peer` |

```rust
// было
let (client, info) =
    Client::connect_dispatch("lobby", 1, "app", DispatchClientOptions::default(), Some(stop))?;
// стало: дождаться и сервера, и места
let options = DispatchClientOptions { when_full: WhenFull::Wait, ..Default::default() };
let (client, info) =
    Client::connect_dispatch("lobby", 1, "app", options, ConnectBudget::Infinite, Some(stop))?;
```

### Ошибки

| Было | Стало |
|---|---|
| `Error::KernelCall` | `Error::KernelCall { status }`, NTSTATUS; в образце — `KernelCall { .. }` |
| `Error::AdmissionPanicked` | удалён: клиент получает `Rejected`, сервер — `Fault` и работает дальше |
| `Error::HandshakeFailed` | удалён: молчащий сервер — `Timeout`, умерший — `NotFound` |
| — | `SendClosed`, `Untrusted`, `SecurityMismatch` |
| `Allocation` | только исчерпанная куча вашего процесса; отказ системы, в том числе по её памяти, — `KernelCall { status }` |

### Серверы

| Было | Стало |
|---|---|
| `send_overwriting(&peer, data) -> Result<()>` у Multi и Dispatch | `-> Result<u32>`, число вытесненных |
| опрос места по таймеру | `request_writable(&peer, len)` после `Full`, затем событие `Writable { peer, payload_len }` |
| `DispatchOptions { lobby_timeout, channel_connect_timeout, lobby_layout, .. }` | `registration_timeout`, 5 с по умолчанию |
| `DispatchEvent::Fault { client_id, error }` | добавлено `registration`; в образце — `..` |
| `DispatchEvent::Failed` | удалён; у worker — `DispatchWorkerEvent::Failed` |
| `Fault` о клиенте, который не вошёл (неверная регистрация, срок, нет места) | не приходит |
| `Server::accept` при нехватке памяти — `Timeout` | `Allocation` или `KernelCall { status }`; зовите `accept` снова |
| `client_id` как ключ | `DispatchPeer`: номер ушедшего клиента может повториться |

```rust
match server.try_send(&peer, frame) {
    Err(Error::Full) => server.request_writable(&peer, frame.len())?, // позже придёт Writable
    other => other?,
}
```

### Worker

| Было | Стало |
|---|---|
| `CommandCompletion` | `CommandCompletion<Sent>` у отправок, `CommandCompletion<()>` у `submit_disconnect` |
| `completion.wait()` | `wait(Wait::Infinite)`; у отправок возвращает `Sent { overwritten }` |
| `completion.wait_timeout(d)` | `wait(Wait::For(d))` |
| `completion.result_timeout(d)` | `result_timeout(Wait::For(d))`, ноль — `Wait::Immediate` |
| подтверждение молча отбрасывали | предупреждение компилятора; ненужное — `drop(..)` |
| `ClientWorker::spawn(..) -> Result<ClientWorker>` | `-> Result<ClientWorker, SpawnError>`: `?` работает как раньше, `into_parts()` возвращает `Client` |
| `ClientEvent::Writable { payload_len }` | `Writable { sender, payload_len }`; сравните с `ClientSender::id()`. У каждого клона номер свой: держите одного отправителя, а не берите нового на каждое сообщение |
| обработчик `DispatchWorker` берёт `DispatchEvent` | берёт `DispatchWorkerEvent`; веток `Timeout` и `Wake` нет, их и раньше не приходило |
| `stop()` отменяет очередь | так же; дослать — `stop_after_drain(wait)` |
| у `DispatchSender` нет lossless | `submit_lossless`, `submit_lossless_owned` |
| `OwnedSendError` разбирали вручную | работает и `?`, но буфер при этом теряется |

Перед `submit_disconnect` дождитесь подтверждения последнего сообщения: отключение
отложенных команд не ждёт, и прощание пропадёт.

```rust
let said = sender.submit_lossless(&peer, last)?.wait(Wait::For(limit));
sender.submit_disconnect(&peer)?.wait(Wait::Infinite)?;
said?;
```

### Есть ли сервер

| Было | Стало |
|---|---|
| `lobby_exists(name, ns)` | `ServerWatch::current()`: `Some`, `None` или ошибка «узнать нельзя» |
| свой маяк «сервер готов» и `Beacon::clear_if_stale` | `ServerWatch::wait_present` |
| свой маяк «сервер ушёл», `ProcessExit` и запасной срок | `ServerWatch::wait_gone(instance, ..)`; замечает и убитый сервер |

```rust
let mut watch = ServerWatch::open(name, WatchOptions::default())?;
let server = watch.wait_present(Wait::Infinite, Some(stop))?;   // спит, пока сервера нет
watch.wait_gone(server.instance, Wait::Infinite, Some(stop))?;  // остановился или убит
```

После подключения ждите конца `client.server_instance()` или `info.server`, а не
увиденного раньше: сервер мог смениться. Номер годится только наблюдателю того же имени и
пространства. Наблюдатель можно передать другому потоку, но не разделить.

`Beacon` остался событием вашего приложения с ручным сбросом. О сервере он не говорит.

### Пространства

| Было | Стало |
|---|---|
| `PrivateNamespace::open(boundary, Security::CurrentUserAllowLow)` | `PrivateNamespace::open_allow_low(boundary)` |
| `PrivateNamespace::open(boundary, security)` с другой политикой | `PrivateNamespace::open(boundary)`; кого пускать, говорит `Security` сервера |
| ошибки доступа приходили из `open` | приходят из `bind` и подключения |

`xipc-sys` 3.0.0 повторяет C API из следующего раздела; список — в
[CHANGELOG.md](CHANGELOG.md).

## C и C++: было и стало

Номера кодов 0–25, событий 0–5 и причин 0–4 прежние. Новые коды:
`XIPC_E_UNTRUSTED` 26, `XIPC_E_SEND_CLOSED` 27, `XIPC_E_SECURITY_MISMATCH` 28.

### Подключение

| Было | Стало |
|---|---|
| `xipc_client_connect(c, name, ns, timeout_ms, cancel)` | `(c, name, ns, trust, handshake_timeout_ms, cancel)`, одна попытка, срок 1…600000 |
| то же с `XIPC_INFINITE`, нужна одна попытка | `xipc_client_connect` со сроком не больше 600000 |
| то же с `XIPC_INFINITE`, нужно дождаться сервера | `xipc_client_connect_wait(c, name, opt, XIPC_INFINITE, cancel)` |
| `xipc_client_wait_options { handshake_timeout_ms, retry_delay_ms, discovery_fallback_ms, security, ns }` | `{ handshake_timeout_ms, discovery_fallback_ms, trust, ns }` |
| `xipc_multi_client_options`, `xipc_multi_client_options_default()` | `xipc_client_wait_options`, `xipc_client_wait_options_default()`; `slot_timeout_ms` → `handshake_timeout_ms`. Прочие параметры `xipc_multi_client_connect` прежние |
| `xipc_dispatch_connect(lobby, rev, name, opt, cancel, ch, id, channel_name)` | `(ch, lobby, rev, name, opt, total_timeout_ms, cancel, id)`; срок 0 — одна попытка, как прежде |
| `xipc_dispatch_client_options { lobby_timeout_ms, response_timeout_ms, channel_timeout_ms, security, ns }` | `{ handshake_timeout_ms, discovery_fallback_ms, when_full, trust, ns }` |

Обнулённые параметры больше не годятся: ноль в `discovery_fallback_ms` и
`handshake_timeout_ms` — ошибка. Берите `*_default()` и меняйте нужное.

### Серверы

| Было | Стало |
|---|---|
| `xipc_multi_alloc(n, &slots)`, `xipc_multi_start(m, slots, n, base, opt)` | `xipc_multi_alloc()`, `xipc_multi_start(m, n, base, opt)` |
| `xipc_dispatch_server_alloc(n, &slots)`, `xipc_dispatch_server_start(d, slots, n, lobby, opt)` | `xipc_dispatch_server_alloc()`, `xipc_dispatch_server_start(d, lobby, opt)`; число мест — `opt.max_clients` |
| `xipc_multi`, `xipc_dispatch_server`, `xipc_multi_slot`, `xipc_dispatch_slot` на стеке или полем | сервер только из `*_alloc`, слотов нет |
| `xipc_multi_send(m, slot, p, n)` | `(m, slot, session, p, n, &overwritten)`, последний может быть NULL |
| `xipc_multi_{try_send,disconnect_client,is_connected}(m, slot, ..)` | `(m, slot, session, ..)`. `session` берите из события `CONNECT`: опоздавший вызов не тронет следующего клиента |
| `xipc_dispatch_send(d, id, p, n)` | `(d, id, p, n, &overwritten)` |
| `xipc_dispatch_options { lobby_timeout_ms, channel_connect_timeout_ms, lobby_layout, admit, admit_ctx, .. }` | `{ registration_timeout_ms, decide, decide_ctx, .. }` |
| `xipc_admit_fn` возвращает `bool` | возвращает `xipc_admit_verdict` |
| `XIPC_DEV_ERROR` о клиенте, который не вошёл | не приходит: ресурсы, заведённые в допуске, по нему не освободить. Заводите их по `CLIENT_CONNECT` |
| события без причины отказа | поля `ntstatus` и `session`, у Dispatch ещё `slot` |
| — | `xipc_multi_request_writable`, `xipc_dispatch_request_writable`, событие `WRITABLE` 6; `xipc_dispatch_client_count`, `xipc_dispatch_is_connected`; `xipc_multi_last_ntstatus`, `xipc_dispatch_last_ntstatus` |

#### Допуск в C

```c
// было
static bool admit(void* ctx, const xipc_registration* r) { return allowed(ctx, r); }
opt.admit = admit;  opt.admit_ctx = ctx;

// стало
static xipc_admit_verdict admit(void* ctx, const xipc_registration* r) {
    return allowed(ctx, r) ? XIPC_ADMIT : XIPC_REJECT;
}
opt.decide = admit;  opt.decide_ctx = ctx;
```

### Остальное

| Было | Стало |
|---|---|
| поля `xipc_conn`; `xipc_ring`, `xipc_event_idx`, `*_STORAGE_U64` | закрыты или удалены. `xipc_conn` можно держать на стеке, нельзя копировать и двигать |
| `xipc_conn_generation` → `uint32_t` | `xipc_conn_session_id` → `uint64_t`, случайный, для журнала |
| `bool xipc_lobby_exists(name, ns)` | `xipc_status xipc_server_probe(name, ns, trust, &info)` |
| `xipc_server_presence`, `xipc_multi_presence`, `xipc_dispatch_server_presence`, `xipc_presence_status` | удалены: сервер маяка не поднимает. Клиентам нужен `xipc_server_watch_*` |
| `xipc_beacon_clear_if_stale` | удалён, вместо него `xipc_server_watch_wait_gone` |
| `xipc_beacon` на стеке или полем | `xipc_beacon_alloc()` и `xipc_beacon_free()` |
| `bool xipc_beacon_is_raised(b)` | `xipc_status xipc_beacon_is_raised(b, &raised)` |
| `xipc_namespace_open(ns, boundary, alias, sec)` | `(ns, boundary, allow_low)`; описание можно закрыть сразу после `start` или `connect`. Закрытое — `INVALID_ARG`, а не открытое имя |
| `xipc_wait_any(h, n, t)`, `xipc_process_exit_open(pid, &h)` | плюс `int32_t* ntstatus`, может быть NULL |
| — | `xipc_conn_check_peer`, `xipc_conn_server_instance`, `xipc_server_watch_*`, `xipc_beacon_last_ntstatus` |
| `serialized_client::connect_dispatch(lobby, rev, name, options, id, channel)` | `(lobby, rev, name, options, total_timeout_ms, id)`; `send` даёт `SEND_CLOSED`, пока есть непрочитанное |

Программы, которые сами открывали объекты ядра или читали общую память по смещениям,
работать не будут: имена и раскладка другие. Пользуйтесь API.

## Права и приватные пространства

- **Сервер другого пользователя** — `ServerTrust::AnyUser` у клиента **и** подходящая
  `Security` у сервера. Одного из двух мало.
- **Клиент-служба SYSTEM** к серверу обычного пользователя — тоже `AnyUser`.
- **Сервер Low** в приватном пространстве не запускается: `AccessDenied`. Общайтесь по
  открытому имени, клиентами Low.
- **Допуск Low к пространству одинаков у всех.** Его закрепляет тот, кто пришёл первым,
  хотя бы и ждущий клиент. Остальные получают `SecurityMismatch`, пока прежние не
  закроются, в том числе брошенные соединения с уже умершим сервером.
- **Клиента Low пускают двое:** и пространство, и политика сервера. В 2.x хватало
  политики `CurrentUserAllowLow` (`ALLOW_LOW`), теперь нужен ещё `open_allow_low`
  (`allow_low = true`) у всех. Клиент Low, который сам назвал `open`, получит
  `AccessDenied`; назвал `open_allow_low`, а пространство создано без него, —
  `SecurityMismatch`. Зато чужой для пространства процесс Low не удержит его имя.
- **Свой дескриптор.** Клиенту — `0x00120007`, владельцу — ещё и запись. Вместе с меткой
  не больше 1024 байт.
- Приватное пространство требует Windows 10.

Этим значениям не верьте, решая, кого пускать. Доступ ограничивает только `Security`.

| Значение | Кто может подделать |
|---|---|
| `peer_pid` у сервера, всё в `Registration` | клиент: можно назвать чужой живой процесс |
| причина конца, `is_connected`, число клиентов | любой, кого пустила `Security` |
| `client_id`, номер места, раскладка у клиента | любой допущенный; `client_id` может быть нулём |
| `Rejected` и `NoFreeSlot` у клиента | любой допущенный |
| содержимое сообщения | собеседник и любой допущенный |

## Если встретятся старый и новый процессы

_Таблица проверена на настоящих процессах x64 и x86 во всех сочетаниях. Старой стороной
были ядра xipc 2.2.0, 2.3.0, 2.3.1 и 2.3.2 и программы на xshm 1.1.0 и 1.2.2. Программу
на xshm 1.0 не запускали: за неё проверено только её ядро, xipc 2.2.0._

Портить друг другу данные они не могут: общей памяти у них нет. Но старый клиент с
бесконечным сроком будет ждать молча. Версия 3.0 отвечает старым программам так, как
сказано ниже; если эти ответы уберут, об этом заранее скажет CHANGELOG.

| Встреча | Что видит тот, кто пришёл |
|---|---|
| клиент xshm 1.2 (xipc 2.3) Single или Multi → новый сервер, кроме Multi → Single или Dispatch | одна попытка — `VersionMismatch`; со сроком — он же в конце срока; без срока — **не вернётся** |
| клиент xshm 1.2 Dispatch → новый сервер | `VersionMismatch` сразу |
| клиент xshm 1.0–1.1 (xipc 2.2) → новый сервер, кроме Multi → Single или Dispatch | `AccessDenied`; со сроком — в конце срока; без срока — **не вернётся** |
| новый клиент → старый сервер того же вида | `VersionMismatch` сразу; кто ждал раньше, чем сервер появился, — не позже 10 с |
| новый клиент Single или Dispatch → старый сервер Multi | сервера не видно: `NotFound` или ожидание |
| клиент xshm 1.2 Multi → новый сервер Single или Dispatch | сервера не видно: `NotFound`; со сроком — он же в конце срока; без срока — **не вернётся** |
| клиент xshm 1.0–1.1 Multi → новый сервер Single или Dispatch | сервера не видно: `Disconnected`; со сроком — он же в конце срока; без срока — **не вернётся** |
| новый клиент Single ↔ старый сервер Dispatch и наоборот | `VersionMismatch` |
| новый клиент Multi или `ServerWatch` → старый сервер любого вида | `VersionMismatch`, а не «сервера нет» |
| старый сервер при работающем новом | `NameCollision` |
| старый сервер Multi и новый Single или Dispatch, в любом порядке | **ошибки нет**, работают рядом: старый Multi занимает только `B_0`, `B_1`…, а имени `B` не трогает |
| новый сервер при старом, даже умершем, если его имя держит клиент | `VersionMismatch` примерно через секунду |
| маяки 1.x и 2.0 под одним открытым именем | второй пришедший получает ошибку; маяк 2.0 — `VersionMismatch` |
| то же в приватном пространстве | **ошибки нет**, сигналов друг друга не слышат |

- `lobby_exists` версии 1.2 о новом сервере отвечает «есть», хотя подключиться не даст;
  версии 1.0–1.1 — «нет», и попытка запустить свой сервер кончится `NameCollision`.
- Если у нового сервера Multi свой `Descriptor` с полными правами, клиент Multi 1.0–1.1
  получает `NoFreeSlot`, а не `VersionMismatch`, и повторами это не проходит.
- Старая программа, которая ждёт только маяк сервера, нового сервера не увидит и ничего
  не сообщит.
- Новый клиент, получивший `VersionMismatch` от ещё живого старого сервера, сам
  подключаться снова не будет: повторяет приложение.
- В приватном пространстве с допуском Low процесс Low может изобразить старый сервер.
  Это помеха, а не подмена. Без допуска Low старый сервер, сам допускавший Low, не виден
  вовсе: `NotFound`.

## Чего ждать не стоит

- **Сервер найдётся сразу, но не всегда.** Обычно ждущий клиент просыпается сам. Если
  сигнал потерян — например, прежний сервер умер, едва успев запуститься, — пройдёт до
  10 с.
- **`NameCollision` без второго сервера.** Имя держится, пока открыта хоть одна копия
  описателя, например у монитора или антивируса. Умирающий процесс, который нельзя
  открыть, даёт её сразу. Повторите запуск чуть позже.
- **`NoFreeSlot` бывает устаревшим**, пока серверу не хватает памяти на новое место. Не
  ждите на нём конца сервера, берите `WhenFull::Wait`.
- **Смерть пира, процесс которого нельзя открыть,** видна с опозданием до 3 с.
- **Бесконечное ожидание рассчитано на честных участников.** Процесс, которому политика
  дала права, может съесть чужой сигнал. Не доверяете допущенным — задавайте срок.
- **Приватное пространство может изредка разойтись:** если последний участник убит в тот
  миг, когда входит сервер, сервер работает, а клиенты его не находят. Помогает
  перезапуск сервера.
- **Частые короткие сессии дороже прежнего.** Само подключение к ждущему серверу не
  медленнее, чем в 2.3.2: 36–42 мкс против 45–52. Дороже полный цикл, то есть
  подключение, уход и готовность сервера к следующему клиенту: в 1,3–1,8 раза, на
  17–52 мкс. Каждая сессия получает новую память, а 2.3.2 держал её между сессиями,
  поэтому дольше в 2,4–2,9 раза и первый полный проход по кольцу: заполнить его до конца
  и вычитать. Это добавляет 16–18 мкс для кольца в 64 КиБ, 0,24–0,28 мс для 1 МиБ и
  4,5–5 мс для 16 МиБ, один раз за сессию; измерено от клиента к серверу. Если сессии короткие и
  частые, держите соединение открытым, а кольцо берите не больше нужного. Сервер Multi
  зато не держит память всех мест заранее, а когда занято 255 мест из 256, цикл стал
  быстрее: 81–88 мкс против 927–984. Измерено на одной машине с Windows 11, у вас числа
  будут другими.
