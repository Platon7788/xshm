//! Низкоуровневый C ABI xipc 3.
//!
//! # Безопасность
//!
//! Условия каждого вызова описаны в заголовках `xipc/*.h`; здесь — общие.
//!
//! - Указатель на непрозрачный тип получен от его же `*_alloc` и ещё не
//!   освобождён его `*_free`.
//! - Вызовы одного [`Conn`] не пересекаются. Так же и у [`ServerWatch`]: в каждый
//!   момент с ним работает один поток.
//! - С [`Multi`] и [`Dispatch`] работает один поток. Только `xipc_multi_wake` и
//!   `xipc_dispatch_wake` можно звать из любого, но не одновременно со `start`,
//!   `stop` и `free` того же сервера.
//! - `xipc_beacon_open` и `xipc_beacon_free` не пересекаются с другими вызовами
//!   того же [`Beacon`]; остальные можно звать одновременно.
//!
//! Объявления этого файла при сборке сверяет с заголовками C компилятор C:
//! значения констант, сигнатуры, размер, выравнивание и поля структур. Проверку
//! создаёт `build/abi.rs` из текста файла, поэтому здесь допустимы только
//! известные ему формы: любая другая останавливает сборку.
use std::ffi::{c_char, c_void};
use std::marker::{PhantomData, PhantomPinned};

/// Ожидание без срока.
pub const INFINITE: u32 = 0xFFFF_FFFF;
/// Предел слотов Multi.
pub const MULTI_MAX_SLOTS: u32 = 256;
/// Значение `MultiEvent::slot`, когда событие не относится к слоту.
pub const MULTI_NO_SLOT: u32 = 0xFFFF_FFFF;
/// Предел клиентов Dispatch.
pub const DISPATCH_MAX_SLOTS: u32 = 256;
/// Предел имени клиента Dispatch в байтах, без завершающего NUL.
pub const DISPATCH_MAX_NAME: u32 = 64;

/// Перечисление C `xipc_status`; значения — в [`status`].
pub type Status = i32;
/// Перечисление C `xipc_disconnect_reason`; значения — в [`reason`].
pub type DisconnectReason = i32;
/// Перечисление C `xipc_security_kind`; значения — в [`security`].
pub type SecurityKind = i32;
/// Перечисление C `xipc_multi_event_kind`; значения — в [`event`].
pub type MultiEventKind = i32;
/// Перечисление C `xipc_dispatch_event_kind`; значения — в [`event`].
pub type DispatchEventKind = i32;
/// Перечисление C `xipc_server_trust`; значения — в [`trust`].
pub type Trust = i32;
/// Перечисление C `xipc_when_full`; значения — в [`when_full`].
pub type WhenFull = i32;
/// Перечисление C `xipc_admit_verdict`; значения — в [`verdict`].
pub type AdmitVerdict = i32;
/// Перечисление C `xipc_server_kind`; значения — в [`server_kind`].
pub type ServerKind = i32;

/// Коды `xipc_status`.
pub mod status {
    pub const OK: i32 = 0;
    pub const INVALID_ARG: i32 = 1;
    pub const INVALID_CONFIG: i32 = 2;
    pub const NAME_TOO_LONG: i32 = 3;
    pub const TIMEOUT: i32 = 4;
    pub const CANCELLED: i32 = 5;
    pub const NOT_FOUND: i32 = 6;
    pub const NAME_COLLISION: i32 = 7;
    pub const ACCESS_DENIED: i32 = 8;
    pub const NOT_READY: i32 = 9;
    pub const VERSION_MISMATCH: i32 = 10;
    pub const CORRUPTED: i32 = 11;
    pub const ALREADY_CONNECTED: i32 = 12;
    pub const HANDSHAKE_FAILED: i32 = 13;
    pub const NOT_CONNECTED: i32 = 14;
    pub const PEER_DIED: i32 = 15;
    pub const QUEUE_FULL: i32 = 16;
    pub const QUEUE_EMPTY: i32 = 17;
    pub const MESSAGE_TOO_SMALL: i32 = 18;
    pub const MESSAGE_TOO_LARGE: i32 = 19;
    pub const BUFFER_TOO_SMALL: i32 = 20;
    pub const NO_FREE_SLOT: i32 = 21;
    pub const REJECTED: i32 = 22;
    pub const OBJECT_TYPE_MISMATCH: i32 = 23;
    pub const NT: i32 = 24;
    pub const NO_MEMORY: i32 = 25;
    pub const UNTRUSTED: i32 = 26;
    pub const SEND_CLOSED: i32 = 27;
    pub const SECURITY_MISMATCH: i32 = 28;
}
/// Причины `xipc_disconnect_reason`.
pub mod reason {
    pub const NONE: i32 = 0;
    pub const GRACEFUL: i32 = 1;
    pub const PEER_DIED: i32 = 2;
    pub const LOCAL: i32 = 3;
    pub const ERROR: i32 = 4;
}
/// Виды событий `xipc_multi_event` и `xipc_dispatch_event` (значения совпадают).
pub mod event {
    pub const TIMEOUT: i32 = 0;
    pub const CONNECT: i32 = 1;
    pub const MESSAGE: i32 = 2;
    pub const DISCONNECT: i32 = 3;
    pub const WAKE: i32 = 4;
    pub const ERROR: i32 = 5;
    pub const WRITABLE: i32 = 6;
}
/// Политики доступа `xipc_security_kind`.
pub mod security {
    pub const CURRENT_USER: i32 = 0;
    pub const CURRENT_USER_ALLOW_LOW: i32 = 1;
    pub const EVERYONE: i32 = 2;
    pub const DESCRIPTOR: i32 = 3;
}
/// Кого клиент принимает за сервер, `xipc_server_trust`.
pub mod trust {
    pub const SAME_USER: i32 = 0;
    pub const ANY_USER: i32 = 1;
}
/// Что делает клиент Dispatch со сроком, когда мест нет, `xipc_when_full`.
pub mod when_full {
    pub const FAIL: i32 = 0;
    pub const WAIT: i32 = 1;
}
/// Решение о допуске `xipc_admit_verdict`. Ноль — ошибка, а не отказ.
pub mod verdict {
    pub const ERROR: i32 = 0;
    pub const ADMIT: i32 = 1;
    pub const REJECT: i32 = 2;
}
/// Вид сервера `xipc_server_kind`.
pub mod server_kind {
    pub const SINGLE: i32 = 1;
    pub const MULTI: i32 = 2;
    pub const DISPATCH: i32 = 3;
}
/// Маска готовности `xipc_wait_activity`.
pub mod ready {
    pub const READABLE: u32 = 1;
    pub const WRITABLE: u32 = 2;
}

// Непрозрачные типы не Send, не Sync и не Unpin: потокобезопасность и адрес
// знает только C. Права на другой поток объявляет владелец указателя в xshm.

/// Непрозрачное соединение: его внутреннюю раскладку Rust не копирует.
#[repr(C)]
#[derive(Debug)]
pub struct Conn {
    _private: [u8; 0],
    _marker: PhantomData<(*mut u8, PhantomPinned)>,
}

/// Непрозрачное пространство имён, которым владеет C.
#[repr(C)]
#[derive(Debug)]
pub struct Namespace {
    _private: [u8; 0],
    _marker: PhantomData<(*mut u8, PhantomPinned)>,
}
/// Непрозрачный маяк, которым владеет C.
#[repr(C)]
#[derive(Debug)]
pub struct Beacon {
    _private: [u8; 0],
    _marker: PhantomData<(*mut u8, PhantomPinned)>,
}

/// Непрозрачный многоклиентский сервер, которым владеет C.
#[repr(C)]
#[derive(Debug)]
pub struct Multi {
    _private: [u8; 0],
    _marker: PhantomData<(*mut u8, PhantomPinned)>,
}
/// Непрозрачный Dispatch-сервер, которым владеет C.
#[repr(C)]
#[derive(Debug)]
pub struct Dispatch {
    _private: [u8; 0],
    _marker: PhantomData<(*mut u8, PhantomPinned)>,
}
/// Непрозрачный наблюдатель за сервером, которым владеет C.
#[repr(C)]
#[derive(Debug)]
pub struct ServerWatch {
    _private: [u8; 0],
    _marker: PhantomData<(*mut u8, PhantomPinned)>,
}

/// Регистрация клиента; имя содержит name_len байт, включая возможные NUL. Всё
/// заявлено самим клиентом, `pid` может быть чужим.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Registration {
    pub pid: u32,
    pub revision: u16,
    pub name_len: u8,
    pub name: [u8; 65],
}
/// Допуск клиента: паника, исключение и longjmp не должны выйти наружу.
pub type AdmitFn = unsafe extern "C" fn(*mut c_void, *const Registration) -> AdmitVerdict;
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DispatchOptions {
    pub max_clients: u32,
    pub registration_timeout_ms: u32,
    pub channel_layout: Layout,
    pub security: Security,
    pub ns: *const Namespace,
    pub decide: Option<AdmitFn>,
    pub decide_ctx: *mut c_void,
}
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DispatchClientOptions {
    pub handshake_timeout_ms: u32,
    pub discovery_fallback_ms: u32,
    pub when_full: WhenFull,
    pub trust: Trust,
    pub ns: *const Namespace,
}
/// Событие сервера Dispatch. `reg` принадлежит серверу и действителен до
/// следующего `xipc_dispatch_server_next`, `stop` или `free`; NULL — регистрации
/// у события нет.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DispatchEvent {
    pub kind: DispatchEventKind,
    pub client_id: u32,
    pub slot: u32,
    pub len: u32,
    pub reason: DisconnectReason,
    pub error: Status,
    pub ntstatus: i32,
    pub reg: *const Registration,
    pub session: u64,
}

/// Параметры одного кольца, стабильная публичная структура C.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RingConfig {
    pub capacity: u32,
    pub max_messages: u32,
    pub max_message_size: u32,
}
/// Раскладка двух направлений.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Layout {
    pub s2c: RingConfig,
    pub c2s: RingConfig,
}
/// Политика создания объектов. Дескриптор заимствован на время вызова.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Security {
    pub kind: SecurityKind,
    pub descriptor: *const c_void,
    pub descriptor_len: u32,
}
/// Конфигурация именованного канала.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ChannelConfig {
    pub layout: Layout,
    pub security: Security,
    pub ns: *const Namespace,
}

/// Публичные параметры и событие Multi; enum C представлен числом.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MultiOptions {
    pub layout: Layout,
    pub security: Security,
    pub ns: *const Namespace,
    pub recv_batch: u32,
}
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct MultiEvent {
    pub kind: MultiEventKind,
    pub slot: u32,
    pub len: u32,
    pub reason: DisconnectReason,
    pub error: Status,
    pub ntstatus: i32,
    pub session: u64,
}
/// Подключение к серверу Single или Multi с ожиданием сервера и места.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ClientWaitOptions {
    pub handshake_timeout_ms: u32,
    pub discovery_fallback_ms: u32,
    pub trust: Trust,
    pub ns: *const Namespace,
}
/// Работающий сервер глазами [`ServerWatch`]; `instance` — номер этого запуска.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct ServerInfo {
    pub pid: u32,
    pub kind: ServerKind,
    pub instance: u64,
}

// Размер, выравнивание и смещения каждой структуры глазами rustc. Те же числа
// в OUT_DIR проверяет компилятор C. Там же build.rs объявляет CORE_VERSION.
include!(concat!(env!("OUT_DIR"), "/abi_layout.rs"));

// SAFETY: сигнатуры и раскладки совпадают с public-заголовками xipc ABI 3:
// при сборке каждое объявление ниже сверено компилятором C. У `safe fn` нет
// параметров, а значит, и предусловий: C возвращает значения по умолчанию либо
// новый объект или NULL и не зависит от прежних вызовов.
unsafe extern "C" {
    pub safe fn xipc_client_wait_options_default() -> ClientWaitOptions;
    pub fn xipc_client_connect_wait(
        conn: *mut Conn,
        name: *const c_char,
        options: *const ClientWaitOptions,
        timeout: u32,
        cancel: *mut c_void,
    ) -> Status;
    pub fn xipc_wait_for_space(
        conn: *mut Conn,
        payload_len: u32,
        timeout: u32,
        cancel: *mut c_void,
    ) -> Status;
    pub fn xipc_wait_activity(
        conn: *mut Conn,
        pending_len: u32,
        timeout: u32,
        cancel: *mut c_void,
        ready: *mut u32,
        reason: *mut DisconnectReason,
    ) -> Status;
    pub fn xipc_conn_layout(conn: *const Conn) -> *const Layout;
    pub fn xipc_process_exit_open(pid: u32, handle: *mut *mut c_void, ntstatus: *mut i32)
    -> Status;
    pub fn xipc_process_exit_close(handle: *mut c_void);
    pub safe fn xipc_dispatch_options_default() -> DispatchOptions;
    pub safe fn xipc_dispatch_client_options_default() -> DispatchClientOptions;
    pub safe fn xipc_dispatch_server_alloc() -> *mut Dispatch;
    pub fn xipc_dispatch_server_free(server: *mut Dispatch);
    pub fn xipc_dispatch_server_start(
        server: *mut Dispatch,
        lobby: *const c_char,
        options: *const DispatchOptions,
    ) -> Status;
    pub fn xipc_dispatch_server_next(
        server: *mut Dispatch,
        buffer: *mut c_void,
        capacity: u32,
        timeout: u32,
        event: *mut DispatchEvent,
    ) -> Status;
    pub fn xipc_dispatch_try_send(
        server: *mut Dispatch,
        id: u32,
        data: *const c_void,
        len: u32,
    ) -> Status;
    pub fn xipc_dispatch_send(
        server: *mut Dispatch,
        id: u32,
        data: *const c_void,
        len: u32,
        overwritten: *mut u32,
    ) -> Status;
    pub fn xipc_dispatch_request_writable(server: *mut Dispatch, id: u32, len: u32) -> Status;
    pub fn xipc_dispatch_disconnect_client(server: *mut Dispatch, id: u32) -> Status;
    pub fn xipc_dispatch_wake(server: *mut Dispatch) -> Status;
    pub fn xipc_dispatch_last_ntstatus(server: *const Dispatch) -> i32;
    pub fn xipc_dispatch_connect(
        conn: *mut Conn,
        lobby: *const c_char,
        revision: u16,
        name: *const c_char,
        options: *const DispatchClientOptions,
        timeout: u32,
        cancel: *mut c_void,
        id: *mut u32,
    ) -> Status;
    pub safe fn xipc_conn_alloc() -> *mut Conn;
    pub fn xipc_conn_free(conn: *mut Conn);
    pub safe fn xipc_channel_config_default() -> ChannelConfig;
    pub fn xipc_layout_validate(layout: *const Layout) -> Status;
    pub fn xipc_server_start(
        conn: *mut Conn,
        name: *const c_char,
        config: *const ChannelConfig,
    ) -> Status;
    pub fn xipc_server_accept(conn: *mut Conn, timeout: u32, cancel: *mut c_void) -> Status;
    pub fn xipc_server_disconnect(conn: *mut Conn) -> Status;
    pub fn xipc_client_connect(
        conn: *mut Conn,
        name: *const c_char,
        ns: *const Namespace,
        trust: Trust,
        timeout: u32,
        cancel: *mut c_void,
    ) -> Status;
    pub fn xipc_send(
        conn: *mut Conn,
        data: *const c_void,
        len: u32,
        overwritten: *mut u32,
    ) -> Status;
    pub fn xipc_try_send(conn: *mut Conn, data: *const c_void, len: u32) -> Status;
    pub fn xipc_recv(conn: *mut Conn, data: *mut c_void, capacity: u32, len: *mut u32) -> Status;
    pub fn xipc_wait_readable(
        conn: *mut Conn,
        timeout: u32,
        cancel: *mut c_void,
        reason: *mut DisconnectReason,
    ) -> Status;
    pub fn xipc_is_connected(conn: *const Conn) -> bool;
    pub fn xipc_peer_pid(conn: *const Conn) -> u32;
    pub fn xipc_conn_server_instance(conn: *const Conn) -> u64;
    pub fn xipc_conn_check_peer(conn: *mut Conn) -> Status;
    pub fn xipc_conn_end_reason(conn: *const Conn) -> DisconnectReason;
    pub fn xipc_last_ntstatus(conn: *const Conn) -> i32;
    pub safe fn xipc_namespace_alloc() -> *mut Namespace;
    pub fn xipc_namespace_free(ns: *mut Namespace);
    pub fn xipc_namespace_open(
        ns: *mut Namespace,
        boundary: *const c_char,
        allow_low: bool,
    ) -> Status;
    pub safe fn xipc_server_watch_alloc() -> *mut ServerWatch;
    pub fn xipc_server_watch_free(watch: *mut ServerWatch);
    pub fn xipc_server_watch_open(
        watch: *mut ServerWatch,
        name: *const c_char,
        ns: *const Namespace,
        trust: Trust,
        discovery_fallback: u32,
    ) -> Status;
    pub fn xipc_server_watch_current(watch: *mut ServerWatch, info: *mut ServerInfo) -> Status;
    pub fn xipc_server_watch_wait_present(
        watch: *mut ServerWatch,
        timeout: u32,
        cancel: *mut c_void,
        info: *mut ServerInfo,
    ) -> Status;
    pub fn xipc_server_watch_wait_gone(
        watch: *mut ServerWatch,
        instance: u64,
        timeout: u32,
        cancel: *mut c_void,
    ) -> Status;
    pub fn xipc_server_watch_last_ntstatus(watch: *const ServerWatch) -> i32;
    pub safe fn xipc_beacon_alloc() -> *mut Beacon;
    pub fn xipc_beacon_free(beacon: *mut Beacon);
    pub fn xipc_beacon_open(
        beacon: *mut Beacon,
        name: *const c_char,
        security: *const Security,
        ns: *const Namespace,
    ) -> Status;
    pub fn xipc_beacon_unnamed(beacon: *mut Beacon) -> Status;
    pub fn xipc_beacon_raise(beacon: *mut Beacon) -> Status;
    pub fn xipc_beacon_lower(beacon: *mut Beacon) -> Status;
    pub fn xipc_beacon_wait(beacon: *const Beacon, timeout: u32) -> Status;
    pub fn xipc_beacon_handle(beacon: *const Beacon) -> *mut c_void;
    pub fn xipc_beacon_last_ntstatus(beacon: *const Beacon) -> i32;
    pub fn xipc_wait_any(
        handles: *const *mut c_void,
        count: u32,
        timeout: u32,
        ntstatus: *mut i32,
    ) -> i32;
    pub safe fn xipc_multi_options_default() -> MultiOptions;
    pub safe fn xipc_multi_alloc() -> *mut Multi;
    pub fn xipc_multi_free(server: *mut Multi);
    pub fn xipc_multi_start(
        server: *mut Multi,
        count: u32,
        base: *const c_char,
        options: *const MultiOptions,
    ) -> Status;
    pub fn xipc_multi_next(
        server: *mut Multi,
        buffer: *mut c_void,
        capacity: u32,
        timeout: u32,
        event: *mut MultiEvent,
    ) -> Status;
    pub fn xipc_multi_try_send(
        server: *mut Multi,
        slot: u32,
        session: u64,
        data: *const c_void,
        len: u32,
    ) -> Status;
    pub fn xipc_multi_send(
        server: *mut Multi,
        slot: u32,
        session: u64,
        data: *const c_void,
        len: u32,
        overwritten: *mut u32,
    ) -> Status;
    pub fn xipc_multi_request_writable(
        server: *mut Multi,
        slot: u32,
        session: u64,
        len: u32,
    ) -> Status;
    pub fn xipc_multi_disconnect_client(server: *mut Multi, slot: u32, session: u64) -> Status;
    pub fn xipc_multi_wake(server: *mut Multi) -> Status;
    pub fn xipc_multi_last_ntstatus(server: *const Multi) -> i32;
    pub fn xipc_multi_client_connect(
        conn: *mut Conn,
        base: *const c_char,
        options: *const ClientWaitOptions,
        timeout: u32,
        cancel: *mut c_void,
        slot: *mut u32,
    ) -> Status;
}
