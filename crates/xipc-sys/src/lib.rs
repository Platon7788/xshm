//! Низкоуровневый C ABI. Указатели соединений принадлежат C-аллокатору.
//! Все вызовы одного соединения обязаны быть последовательными.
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
}
/// Политики доступа `xipc_security_kind`.
pub mod security {
    pub const CURRENT_USER: i32 = 0;
    pub const CURRENT_USER_ALLOW_LOW: i32 = 1;
    pub const EVERYONE: i32 = 2;
    pub const DESCRIPTOR: i32 = 3;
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

/// Непрозрачный многоклиентский сервер и заимствованное хранилище слотов.
#[repr(C)]
#[derive(Debug)]
pub struct Multi {
    _private: [u8; 0],
    _marker: PhantomData<(*mut u8, PhantomPinned)>,
}
#[repr(C)]
#[derive(Debug)]
pub struct MultiSlot {
    _private: [u8; 0],
    _marker: PhantomData<(*mut u8, PhantomPinned)>,
}
/// Непрозрачный Dispatch-сервер и его заимствованные слоты.
#[repr(C)]
#[derive(Debug)]
pub struct Dispatch {
    _private: [u8; 0],
    _marker: PhantomData<(*mut u8, PhantomPinned)>,
}
#[repr(C)]
#[derive(Debug)]
pub struct DispatchSlot {
    _private: [u8; 0],
    _marker: PhantomData<(*mut u8, PhantomPinned)>,
}

/// Декодированная регистрация; имя содержит name_len байт, включая возможные NUL.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Registration {
    pub pid: u32,
    pub revision: u16,
    pub name_len: u8,
    pub name: [u8; 65],
}
pub type AdmitFn = unsafe extern "C" fn(*mut c_void, *const Registration) -> bool;
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DispatchOptions {
    pub max_clients: u32,
    pub lobby_timeout_ms: u32,
    pub channel_connect_timeout_ms: u32,
    pub lobby_layout: Layout,
    pub channel_layout: Layout,
    pub security: Security,
    pub ns: *const Namespace,
    pub admit: Option<AdmitFn>,
    pub admit_ctx: *mut c_void,
}
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DispatchClientOptions {
    pub lobby_timeout_ms: u32,
    pub response_timeout_ms: u32,
    pub channel_timeout_ms: u32,
    pub security: Security,
    pub ns: *const Namespace,
}
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DispatchEvent {
    pub kind: DispatchEventKind,
    pub client_id: u32,
    pub len: u32,
    pub reason: DisconnectReason,
    pub error: Status,
    pub reg: *const Registration,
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
}
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MultiClientOptions {
    pub slot_timeout_ms: u32,
    pub retry_delay_ms: u32,
    pub ns: *const Namespace,
    pub discovery_fallback_ms: u32,
    pub security: *const Security,
}
/// Поиск доступного одиночного канала через уведомления C-ядра.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ClientWaitOptions {
    pub handshake_timeout_ms: u32,
    pub retry_delay_ms: u32,
    pub discovery_fallback_ms: u32,
    pub security: *const Security,
    pub ns: *const Namespace,
}

// Размер, выравнивание и смещения каждой структуры глазами rustc. Те же числа
// в OUT_DIR проверяет компилятор C.
include!(concat!(env!("OUT_DIR"), "/abi_layout.rs"));

// SAFETY: сигнатуры и раскладки совпадают с public-заголовками xipc ABI 2:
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
    pub fn xipc_process_exit_open(pid: u32, handle: *mut *mut c_void) -> Status;
    pub fn xipc_process_exit_close(handle: *mut c_void);
    pub safe fn xipc_dispatch_options_default() -> DispatchOptions;
    pub safe fn xipc_dispatch_client_options_default() -> DispatchClientOptions;
    pub fn xipc_dispatch_server_alloc(count: u32, slots: *mut *mut DispatchSlot) -> *mut Dispatch;
    pub fn xipc_dispatch_server_free(server: *mut Dispatch);
    pub fn xipc_dispatch_server_start(
        server: *mut Dispatch,
        slots: *mut DispatchSlot,
        count: u32,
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
    ) -> Status;
    pub fn xipc_dispatch_disconnect_client(server: *mut Dispatch, id: u32) -> Status;
    pub fn xipc_dispatch_wake(server: *mut Dispatch) -> Status;
    pub fn xipc_dispatch_connect(
        lobby: *const c_char,
        revision: u16,
        name: *const c_char,
        options: *const DispatchClientOptions,
        cancel: *mut c_void,
        conn: *mut Conn,
        id: *mut u32,
        channel_name: *mut c_char,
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
    pub fn xipc_conn_generation(conn: *const Conn) -> u32;
    pub fn xipc_conn_end_reason(conn: *const Conn) -> DisconnectReason;
    pub safe fn xipc_namespace_alloc() -> *mut Namespace;
    pub fn xipc_namespace_free(ns: *mut Namespace);
    pub fn xipc_namespace_open(
        ns: *mut Namespace,
        boundary: *const c_char,
        alias: *const c_char,
        security: *const Security,
    ) -> Status;
    pub fn xipc_lobby_exists(name: *const c_char, ns: *const Namespace) -> bool;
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
    pub fn xipc_beacon_clear_if_stale(beacon: *mut Beacon, cleared: *mut bool) -> Status;
    pub fn xipc_beacon_wait(beacon: *const Beacon, timeout: u32) -> Status;
    pub fn xipc_beacon_handle(beacon: *const Beacon) -> *mut c_void;
    pub fn xipc_wait_any(handles: *const *mut c_void, count: u32, timeout: u32) -> i32;
    pub safe fn xipc_multi_options_default() -> MultiOptions;
    pub safe fn xipc_multi_client_options_default() -> MultiClientOptions;
    pub fn xipc_multi_alloc(count: u32, slots: *mut *mut MultiSlot) -> *mut Multi;
    pub fn xipc_multi_free(server: *mut Multi);
    pub fn xipc_multi_start(
        server: *mut Multi,
        slots: *mut MultiSlot,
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
        data: *const c_void,
        len: u32,
    ) -> Status;
    pub fn xipc_multi_send(server: *mut Multi, slot: u32, data: *const c_void, len: u32) -> Status;
    pub fn xipc_multi_disconnect_client(server: *mut Multi, slot: u32) -> Status;
    pub fn xipc_multi_wake(server: *mut Multi) -> Status;
    pub fn xipc_multi_client_connect(
        conn: *mut Conn,
        base: *const c_char,
        options: *const MultiClientOptions,
        timeout: u32,
        cancel: *mut c_void,
        slot: *mut u32,
    ) -> Status;
}
