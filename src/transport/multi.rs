//! Однопоточный диспетчер C с защищённым межпоточным пробуждением.
use super::error::check;
use super::worker::Hidden;
use super::{DisconnectReason, Error, MultiOptions, Result, Wait};
use std::ffi::CString;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use xipc_sys::event;

#[derive(Debug)]
struct WakeState(Mutex<Option<NonNull<xipc_sys::Multi>>>);
// SAFETY: разделяемый указатель используется только для разрешённого C wake.
// Mutex не допускает пересечения wake с закрытием/освобождением объекта.
unsafe impl Send for WakeState {}
// SAFETY: все обращения к указателю защищены тем же Mutex; next с wake
// может пересекаться по контракту C, handle появляется после start.
unsafe impl Sync for WakeState {}

/// Пробуждает диспетчер из другого потока. После Drop сервера даёт Disconnected.
#[derive(Debug, Clone)]
pub struct MultiWake(Arc<WakeState>);
impl MultiWake {
    /// Прервать текущее либо следующее ожидание события; сигналы объединяются.
    /// Отказ системы приходит как `KernelCall { status: 0 }`: NTSTATUS этого вызова
    /// ядро не сообщает.
    pub fn wake(&self) -> Result<()> {
        let guard = self
            .0
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ptr = guard.ok_or(Error::Disconnected(DisconnectReason::Local))?;
        // SAFETY: guard удерживает аллокацию до возврата, C разрешает wake
        // из другого потока одновременно с next, но не с free.
        let code = unsafe { xipc_sys::xipc_multi_wake(ptr.as_ptr()) };
        // NTSTATUS этого вызова C не хранит, а спрашивать сервер может только
        // поток-владелец.
        check(code, || 0)
    }
}

/// Идентификатор конкретной сессии конкретного сервера. Старый идентификатор
/// не адресует нового клиента, занявшего тот же слот.
#[derive(Debug, Clone)]
pub struct MultiPeer {
    /// Адрес отличает сервер от других. Не WakeState: из-за Mutex внутри clippy
    /// предостерегал бы от peer как ключа HashMap.
    owner: Arc<()>,
    slot: u32,
    session: u64,
}
impl MultiPeer {
    /// Номер слота для диагностики.
    pub const fn slot(&self) -> u32 {
        self.slot
    }
}
impl PartialEq for MultiPeer {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.owner, &other.owner)
            && self.slot == other.slot
            && self.session == other.session
    }
}
impl Eq for MultiPeer {}
impl Hash for MultiPeer {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Те же поля, что в eq.
        Arc::as_ptr(&self.owner).hash(state);
        self.slot.hash(state);
        self.session.hash(state);
    }
}

/// Событие диспетчера. Данные заимствованы из буфера вызывающего, а не сервера:
/// пока они читаются, серверу можно отправить ответ.
///
/// `Debug` показывает длину сообщения, но не содержимое: события пишут в журнал.
#[non_exhaustive]
pub enum MultiEvent<'buffer> {
    /// Истёк срок без события.
    Timeout,
    /// Началась новая сессия.
    Connected(MultiPeer),
    /// Получено сообщение, скопированное C-ядром в переданный буфер.
    Message {
        peer: MultiPeer,
        data: &'buffer [u8],
    },
    /// Сообщение длиной `payload_len`, названной в
    /// [`request_writable`](MultiServer::request_writable), помещается, если
    /// сессия ещё жива. Приходит один раз на запрос.
    Writable { peer: MultiPeer, payload_len: usize },
    /// Сессия завершилась после доставки последних кадров.
    Disconnected {
        peer: MultiPeer,
        reason: DisconnectReason,
        error: Option<Error>,
    },
    /// Вызван межпоточный wake.
    Wake,
    /// Отказ, после которого сервер работает дальше и повторяет попытку сам;
    /// приходит один раз на смену кода.
    ///
    /// `slot: None` — нет места для следующего клиента, потому что не хватило
    /// памяти ([`Error::Allocation`], [`Error::KernelCall`]), либо отказало
    /// ожидание сервера; действующие сессии это не затрагивает. `Some` — отказало
    /// ожидание этого клиента, его сессия продолжается.
    Fault { slot: Option<u32>, error: Error },
}
impl fmt::Debug for MultiEvent<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("Timeout"),
            Self::Connected(peer) => f.debug_tuple("Connected").field(peer).finish(),
            Self::Message { peer, data } => f
                .debug_struct("Message")
                .field("peer", peer)
                .field("data", &Hidden(data))
                .finish(),
            Self::Writable { peer, payload_len } => f
                .debug_struct("Writable")
                .field("peer", peer)
                .field("payload_len", payload_len)
                .finish(),
            Self::Disconnected {
                peer,
                reason,
                error,
            } => f
                .debug_struct("Disconnected")
                .field("peer", peer)
                .field("reason", reason)
                .field("error", error)
                .finish(),
            Self::Wake => f.write_str("Wake"),
            Self::Fault { slot, error } => f
                .debug_struct("Fault")
                .field("slot", slot)
                .field("error", error)
                .finish(),
        }
    }
}

/// Перевести событие C. `buffer` — тот, куда C скопировал сообщение.
fn translate<'buffer>(
    owner: &Arc<()>,
    raw: &xipc_sys::MultiEvent,
    buffer: &'buffer [u8],
) -> Result<MultiEvent<'buffer>> {
    let peer = || MultiPeer {
        owner: owner.clone(),
        slot: raw.slot,
        session: raw.session,
    };
    let error = || check(raw.error, || raw.ntstatus).err();
    match raw.kind {
        event::TIMEOUT => Ok(MultiEvent::Timeout),
        event::WAKE => Ok(MultiEvent::Wake),
        event::ERROR => Ok(MultiEvent::Fault {
            slot: (raw.slot != xipc_sys::MULTI_NO_SLOT).then_some(raw.slot),
            error: error().ok_or(Error::InvalidCoreResult)?,
        }),
        event::CONNECT => Ok(MultiEvent::Connected(peer())),
        event::MESSAGE => Ok(MultiEvent::Message {
            peer: peer(),
            data: buffer
                .get(..raw.len as usize)
                .ok_or(Error::InvalidCoreResult)?,
        }),
        event::WRITABLE => Ok(MultiEvent::Writable {
            peer: peer(),
            payload_len: raw.len as usize,
        }),
        event::DISCONNECT => Ok(MultiEvent::Disconnected {
            peer: peer(),
            reason: raw.reason.into(),
            error: error(),
        }),
        _ => Err(Error::InvalidCoreResult),
    }
}

/// Сервер Multi. Создаётся, обслуживается и закрывается одним потоком. Своего
/// потока у него нет: между вызовами [`next_event`](Self::next_event) никто не
/// подключается, и об уходе клиента сервер не узнаёт.
///
/// ```compile_fail
/// fn requires_send<T: Send>() {}
/// requires_send::<xshm::MultiServer>();
/// ```
#[derive(Debug)]
pub struct MultiServer {
    ptr: NonNull<xipc_sys::Multi>,
    wake: Arc<WakeState>,
    identity: Arc<()>,
    _owner_thread: PhantomData<Rc<()>>,
}
impl MultiServer {
    /// Занять имя для 1..=256 клиентов; другое число — [`Error::InvalidArgument`].
    ///
    /// Сколько это может длиться и чем заканчивается, если имя занято, — то же,
    /// что у [`Server::bind`](crate::Server::bind).
    pub fn bind(base: &str, count: u32, options: MultiOptions) -> Result<Self> {
        let base = CString::new(base)?;
        let channel = options.channel.raw()?;
        let raw = xipc_sys::MultiOptions {
            layout: channel.layout,
            security: channel.security,
            ns: channel.ns,
            recv_batch: options.receive_batch,
        };
        let ptr = NonNull::new(xipc_sys::xipc_multi_alloc()).ok_or(Error::Allocation)?;
        let server = Self {
            ptr,
            wake: Arc::new(WakeState(Mutex::new(Some(ptr)))),
            identity: Arc::new(()),
            _owner_thread: PhantomData,
        };
        // SAFETY: незапущенный сервер, которым владеет только этот вызов; строка
        // и параметры с пространством и дескриптором живы до возврата, C их не
        // сохраняет.
        let code = unsafe {
            xipc_sys::xipc_multi_start(ptr.as_ptr(), count, base.as_ptr(), &raw const raw)
        };
        server.status(code)?;
        Ok(server)
    }
    fn status(&self, code: i32) -> Result<()> {
        check(code, || {
            // SAFETY: живой сервер в потоке-владельце.
            unsafe { xipc_sys::xipc_multi_last_ntstatus(self.ptr.as_ptr()) }
        })
    }
    /// Получить безопасный межпоточный сигнал пробуждения.
    pub fn wake_handle(&self) -> MultiWake {
        MultiWake(self.wake.clone())
    }

    /// Следующее событие. Буфер должен вмещать c2s.max_message_size:
    /// недостаточный буфер отвергается C до извлечения сообщения.
    pub fn next_event<'buffer>(
        &mut self,
        buffer: &'buffer mut [u8],
        wait: Wait,
    ) -> Result<MultiEvent<'buffer>> {
        let cap = u32::try_from(buffer.len()).map_err(|_| Error::LengthTooLarge)?;
        let ms = wait.milliseconds()?;
        let mut raw = xipc_sys::MultiEvent::default();
        // SAFETY: owner-thread и &mut self исключают конкурирующие операции,
        // кроме разрешённого wake. C копирует не более cap байт в buffer.
        let code = unsafe {
            xipc_sys::xipc_multi_next(
                self.ptr.as_ptr(),
                buffer.as_mut_ptr().cast(),
                cap,
                ms,
                &raw mut raw,
            )
        };
        self.status(code)?;
        translate(&self.identity, &raw, buffer)
    }
    /// Чужой ли peer, знает только Rust; жива ли сессия, решает C.
    fn owns(&self, peer: &MultiPeer) -> Result<()> {
        if Arc::ptr_eq(&self.identity, &peer.owner) {
            Ok(())
        } else {
            Err(Error::Disconnected(DisconnectReason::Unknown))
        }
    }
    /// Отправить без вытеснения старых сообщений. Full не теряет данные; о месте
    /// сообщит [`request_writable`](Self::request_writable).
    ///
    /// Клиент ушёл, но его сообщения ещё придут из `next_event` —
    /// [`Error::SendClosed`]. Их больше нет, сессия закончилась или peer чужой —
    /// [`Error::Disconnected`]. Смерть процесса клиента замечает только
    /// `next_event`, отправка до него успешна.
    pub fn try_send(&mut self, peer: &MultiPeer, data: &[u8]) -> Result<()> {
        self.owns(peer)?;
        let len = u32::try_from(data.len()).map_err(|_| Error::LengthTooLarge)?;
        // SAFETY: уникальный owner-thread, срез живёт весь вызов.
        let code = unsafe {
            xipc_sys::xipc_multi_try_send(
                self.ptr.as_ptr(),
                peer.slot,
                peer.session,
                data.as_ptr().cast(),
                len,
            )
        };
        self.status(code)
    }
    /// Отправить, вытеснив при нехватке места старые сообщения; возвращает их
    /// число. Ошибки те же, что у [`try_send`](Self::try_send), кроме Full.
    pub fn send_overwriting(&mut self, peer: &MultiPeer, data: &[u8]) -> Result<u32> {
        self.owns(peer)?;
        let len = u32::try_from(data.len()).map_err(|_| Error::LengthTooLarge)?;
        let mut overwritten = 0;
        // SAFETY: те же гарантии владения и времени жизни, что у try_send;
        // счётчик доступен для записи.
        let code = unsafe {
            xipc_sys::xipc_multi_send(
                self.ptr.as_ptr(),
                peer.slot,
                peer.session,
                data.as_ptr().cast(),
                len,
                &raw mut overwritten,
            )
        };
        self.status(code)?;
        Ok(overwritten)
    }
    /// Попросить одно событие [`MultiEvent::Writable`], когда поместится
    /// сообщение длиной `payload_len`, хотя бы и сейчас.
    ///
    /// Новый запрос заменяет прежний, конец сессии снимает оба. Длина, которая не
    /// поместится никогда, — [`Error::MessageTooSmall`] или
    /// [`Error::MessageTooLarge`]; после ошибки запроса нет.
    pub fn request_writable(&mut self, peer: &MultiPeer, payload_len: usize) -> Result<()> {
        self.owns(peer)?;
        let len = u32::try_from(payload_len).map_err(|_| Error::LengthTooLarge)?;
        // SAFETY: уникальный сервер в потоке-владельце.
        let code = unsafe {
            xipc_sys::xipc_multi_request_writable(self.ptr.as_ptr(), peer.slot, peer.session, len)
        };
        self.status(code)
    }
    /// Отключить конкретную сессию. Непрочитанные сообщения клиента теряются,
    /// отправленные ему он ещё прочтёт.
    ///
    /// `Disconnected` поступит через `next_event` с причиной `Local`, а если клиент
    /// ушёл или умер раньше — с настоящей.
    pub fn disconnect(&mut self, peer: &MultiPeer) -> Result<()> {
        self.owns(peer)?;
        // SAFETY: уникальный сервер в потоке-владельце.
        let code = unsafe {
            xipc_sys::xipc_multi_disconnect_client(self.ptr.as_ptr(), peer.slot, peer.session)
        };
        self.status(code)
    }
}
impl Drop for MultiServer {
    fn drop(&mut self) {
        let mut guard = self
            .wake
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = None;
        // SAFETY: owner-thread, нет незавершённых вызовов next (&mut self).
        // Mutex исключает wake до полного free.
        unsafe { xipc_sys::xipc_multi_free(self.ptr.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const NO_MEMORY_IN_SYSTEM: i32 = 0xC000_009A_u32.cast_signed();

    /// Отказ системы на настоящем сервере не вызвать, поэтому событие подставлено.
    #[test]
    fn a_fault_keeps_its_place_and_its_ntstatus() {
        for (slot, expected) in [(xipc_sys::MULTI_NO_SLOT, None), (0, Some(0)), (3, Some(3))] {
            let raw = xipc_sys::MultiEvent {
                kind: event::ERROR,
                slot,
                error: xipc_sys::status::NT,
                ntstatus: NO_MEMORY_IN_SYSTEM,
                ..Default::default()
            };
            match translate(&Arc::new(()), &raw, &[]).unwrap() {
                MultiEvent::Fault {
                    slot,
                    error: Error::KernelCall { status },
                } => assert_eq!((slot, status), (expected, NO_MEMORY_IN_SYSTEM)),
                event => panic!("ожидался Fault: {event:?}"),
            }
        }
    }
    #[test]
    fn a_result_outside_the_contract_is_an_error() {
        let message = xipc_sys::MultiEvent {
            kind: event::MESSAGE,
            len: 3,
            ..Default::default()
        };
        let fault_without_code = xipc_sys::MultiEvent {
            kind: event::ERROR,
            ..Default::default()
        };
        let unknown = xipc_sys::MultiEvent {
            kind: 7,
            ..Default::default()
        };
        for raw in [message, fault_without_code, unknown] {
            let result = translate(&Arc::new(()), &raw, &[0; 2]);
            assert!(
                matches!(result, Err(Error::InvalidCoreResult)),
                "{result:?}"
            );
        }
    }
}
