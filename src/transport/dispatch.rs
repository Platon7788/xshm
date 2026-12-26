//! Сервер Dispatch: клиенты регистрируются, приложение решает о допуске.
use super::error::check;
use super::options::protocol_milliseconds;
use super::worker::{Hidden, discard_panic};
use super::{DisconnectReason, DispatchOptions, Error, Result, ServerInstance, Wait};
use std::collections::BTreeMap;
use std::ffi::{CString, c_void};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use xipc_sys::{event, reason, status, verdict};

/// Данные регистрации. Их заявил клиент: по PID нельзя решать, кого пускать, это
/// дело [`Security`](crate::Security).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    /// PID из сообщения регистрации.
    pub pid: u32,
    /// Прикладная ревизия клиента.
    pub revision: u16,
    /// UTF-8 имя, сохраняющее в том числе NUL внутри wire-регистрации.
    pub name: String,
}
impl Registration {
    fn copy_from(raw: &xipc_sys::Registration) -> Result<Self> {
        if u32::from(raw.name_len) > xipc_sys::DISPATCH_MAX_NAME {
            return Err(Error::InvalidCoreResult);
        }
        let name = std::str::from_utf8(&raw.name[..usize::from(raw.name_len)])
            .map_err(|_| Error::InvalidCoreResult)?
            .to_owned();
        Ok(Self {
            pid: raw.pid,
            revision: raw.revision,
            name,
        })
    }
}

/// Сведения об успешной регистрации клиента.
#[derive(Debug, Clone, Copy)]
pub struct DispatchConnectionInfo {
    /// Номер, под которым клиента знает сервер. Только для показа: прочитан из
    /// общей памяти без проверки и может быть нулём.
    pub client_id: u32,
    /// Запуск сервера, принявший это подключение.
    pub server: ServerInstance,
}

#[derive(Debug)]
struct WakeState(Mutex<Option<NonNull<xipc_sys::Dispatch>>>);
// SAFETY: shared-указатель используется только для C wake под Mutex;
// закрытие владельцем проходит под тем же Mutex после всех вызовов wake.
unsafe impl Send for WakeState {}
// SAFETY: доступ к указателю сериализован; C разрешает wake параллельно next.
unsafe impl Sync for WakeState {}
/// Межпоточный сигнал; безопасен после закрытия сервера и возвращает Disconnected.
#[derive(Debug, Clone)]
pub struct DispatchWake(Arc<WakeState>);
impl DispatchWake {
    /// Прервать текущее или следующее ожидание; сигналы могут объединяться.
    /// Отказ системы приходит как `KernelCall { status: 0 }`: NTSTATUS этого вызова
    /// ядро не сообщает.
    pub fn wake(&self) -> Result<()> {
        let guard = self
            .0
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ptr = guard.ok_or(Error::Disconnected(DisconnectReason::Local))?;
        // SAFETY: guard запрещает free до возврата, wake — разрешённая C операция.
        let code = unsafe { xipc_sys::xipc_dispatch_wake(ptr.as_ptr()) };
        // NTSTATUS этого вызова C не хранит, а спрашивать сервер может только
        // поток-владелец.
        check(code, || 0)
    }
}

/// Конкретная сессия конкретного сервера. Номер клиента через 2^32 подключений
/// может повториться, а peer — нет.
#[derive(Debug, Clone)]
pub struct DispatchPeer {
    /// Адрес отличает сервер от других. Не WakeState: из-за Mutex внутри clippy
    /// предостерегал бы от peer как ключа HashMap.
    owner: Arc<()>,
    id: u32,
    slot: u32,
    session: u64,
}
impl DispatchPeer {
    /// Идентификатор C для диагностики и сопоставления клиентской регистрации.
    pub const fn client_id(&self) -> u32 {
        self.id
    }
}
impl PartialEq for DispatchPeer {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.owner, &other.owner)
            && self.id == other.id
            && self.slot == other.slot
            && self.session == other.session
    }
}
impl Eq for DispatchPeer {}
impl Hash for DispatchPeer {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Те же поля, что в eq.
        Arc::as_ptr(&self.owner).hash(state);
        self.id.hash(state);
        self.slot.hash(state);
        self.session.hash(state);
    }
}

/// Событие с принадлежащей Rust регистрацией и данными в буфере вызывающего.
///
/// `Debug` показывает длину сообщения, но не содержимое: события пишут в журнал.
#[non_exhaustive]
pub enum DispatchEvent<'buffer> {
    /// Истёк срок без события.
    Timeout,
    /// Клиент подключён. Ресурсы заводят здесь, а не при допуске: допущенный
    /// клиент мог уйти, не дождавшись ответа, и тогда событий о нём нет.
    Connected {
        peer: DispatchPeer,
        registration: Arc<Registration>,
    },
    /// Сообщение можно использовать для ответа без дополнительной копии.
    Message {
        peer: DispatchPeer,
        data: &'buffer [u8],
        registration: Arc<Registration>,
    },
    /// Сообщение длиной `payload_len`, названной в
    /// [`request_writable`](DispatchServer::request_writable), помещается, если
    /// сессия ещё жива. Приходит один раз на запрос.
    Writable {
        peer: DispatchPeer,
        payload_len: usize,
    },
    /// Последние кадры доставлены, сессия завершена.
    Disconnected {
        peer: DispatchPeer,
        reason: DisconnectReason,
        error: Option<Error>,
        registration: Arc<Registration>,
    },
    /// Получен межпоточный сигнал.
    Wake,
    /// Отказ, после которого сервер работает дальше.
    ///
    /// - `client_id: None` с регистрацией, [`Error::Rejected`]: обработчик допуска
    ///   не смог решить об этом клиенте, и клиенту отказано.
    /// - `client_id: None` без регистрации: нет места для следующего клиента,
    ///   потому что не хватило памяти ([`Error::Allocation`],
    ///   [`Error::KernelCall`]), либо отказало ожидание сервера. Сессии работают,
    ///   сервер повторяет попытку сам; приходит один раз на смену кода, а о том,
    ///   что всё снова работает, события нет.
    /// - `client_id: Some`: отказало ожидание этого клиента, его сессия
    ///   продолжается.
    ///
    /// О клиенте, который не зарегистрировался вовремя или верно, не застал места
    /// либо получил отказ допуска, события нет.
    Fault {
        client_id: Option<u32>,
        error: Error,
        registration: Option<Arc<Registration>>,
    },
}

impl fmt::Debug for DispatchEvent<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("Timeout"),
            Self::Connected { peer, registration } => f
                .debug_struct("Connected")
                .field("peer", peer)
                .field("registration", registration)
                .finish(),
            Self::Message {
                peer,
                data,
                registration,
            } => f
                .debug_struct("Message")
                .field("peer", peer)
                .field("data", &Hidden(data))
                .field("registration", registration)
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
                registration,
            } => f
                .debug_struct("Disconnected")
                .field("peer", peer)
                .field("reason", reason)
                .field("error", error)
                .field("registration", registration)
                .finish(),
            Self::Wake => f.write_str("Wake"),
            Self::Fault {
                client_id,
                error,
                registration,
            } => f
                .debug_struct("Fault")
                .field("client_id", client_id)
                .field("error", error)
                .field("registration", registration)
                .finish(),
        }
    }
}

type Admit = dyn FnMut(&Registration) -> bool;
/// Решение о допуске для C. Паника отклоняет одного клиента и не идёт дальше:
/// обработчик остаётся на месте и решает о следующем.
unsafe extern "C" fn decide(
    ctx: *mut c_void,
    reg: *const xipc_sys::Registration,
) -> xipc_sys::AdmitVerdict {
    let answer = catch_unwind(AssertUnwindSafe(|| -> Result<bool> {
        // SAFETY: ctx — неподвижный Box<Admit> сервера. C зовёт decide только
        // внутри next владельца, а Rust в это время к нему не обращается.
        let admit = unsafe { &mut *ctx.cast::<Box<Admit>>() };
        // SAFETY: C передаёт непустой указатель на свою копию регистрации, живую
        // весь вызов.
        let registration = Registration::copy_from(unsafe { &*reg })?;
        Ok(admit(&registration))
    }));
    match answer {
        Ok(Ok(true)) => verdict::ADMIT,
        Ok(Ok(false)) => verdict::REJECT,
        Ok(Err(_)) => verdict::ERROR,
        Err(payload) => {
            discard_panic(payload);
            verdict::ERROR
        }
    }
}

/// Подключённые клиенты. C узнаёт клиента по номеру, который может повториться,
/// поэтому сессию сверяет Rust. Регистрация копируется один раз на сессию.
#[derive(Debug, Default)]
struct Sessions {
    owner: Arc<()>,
    active: BTreeMap<u32, ActiveSession>,
}
#[derive(Debug)]
struct ActiveSession {
    slot: u32,
    session: u64,
    registration: Arc<Registration>,
}
impl Sessions {
    /// Номер клиента для C, если это та самая сессия этого сервера.
    fn find(&self, peer: &DispatchPeer) -> Result<u32> {
        let found = Arc::ptr_eq(&self.owner, &peer.owner)
            && self
                .active
                .get(&peer.id)
                .is_some_and(|active| (active.slot, active.session) == (peer.slot, peer.session));
        if found {
            Ok(peer.id)
        } else {
            Err(Error::Disconnected(DisconnectReason::Unknown))
        }
    }
    /// Перевести событие C. `reg` — регистрация из него, `buffer` — тот, куда C
    /// скопировал сообщение.
    fn translate<'buffer>(
        &mut self,
        raw: &xipc_sys::DispatchEvent,
        reg: Option<&xipc_sys::Registration>,
        buffer: &'buffer [u8],
    ) -> Result<DispatchEvent<'buffer>> {
        let error = || check(raw.error, || raw.ntstatus).err();
        match raw.kind {
            event::TIMEOUT => return Ok(DispatchEvent::Timeout),
            event::WAKE => return Ok(DispatchEvent::Wake),
            event::ERROR => {
                let registration = match self.active.get(&raw.client_id) {
                    Some(active) => Some(active.registration.clone()),
                    None => reg.map(Registration::copy_from).transpose()?.map(Arc::new),
                };
                return Ok(DispatchEvent::Fault {
                    client_id: (raw.client_id != 0).then_some(raw.client_id),
                    error: error().ok_or(Error::InvalidCoreResult)?,
                    registration,
                });
            }
            event::CONNECT => {
                let reg = reg.ok_or(Error::InvalidCoreResult)?;
                let active = ActiveSession {
                    slot: raw.slot,
                    session: raw.session,
                    registration: Arc::new(Registration::copy_from(reg)?),
                };
                if self.active.insert(raw.client_id, active).is_some() {
                    return Err(Error::InvalidCoreResult);
                }
            }
            _ => {}
        }
        let peer = DispatchPeer {
            owner: self.owner.clone(),
            id: raw.client_id,
            slot: raw.slot,
            session: raw.session,
        };
        let active = self
            .active
            .get(&raw.client_id)
            .filter(|active| (active.slot, active.session) == (raw.slot, raw.session))
            .ok_or(Error::InvalidCoreResult)?;
        let registration = active.registration.clone();
        match raw.kind {
            event::CONNECT => Ok(DispatchEvent::Connected { peer, registration }),
            event::MESSAGE => Ok(DispatchEvent::Message {
                peer,
                registration,
                data: buffer
                    .get(..raw.len as usize)
                    .ok_or(Error::InvalidCoreResult)?,
            }),
            event::WRITABLE => Ok(DispatchEvent::Writable {
                peer,
                payload_len: raw.len as usize,
            }),
            event::DISCONNECT => {
                self.active.remove(&raw.client_id);
                Ok(DispatchEvent::Disconnected {
                    peer,
                    registration,
                    reason: raw.reason.into(),
                    error: error(),
                })
            }
            _ => Err(Error::InvalidCoreResult),
        }
    }
}

/// Однопоточный C-диспетчер. Для фоновой работы создавайте его в потоке-владельце.
/// Между вызовами [`next_event`](Self::next_event) никто не подключается, и об
/// уходе клиента сервер не узнаёт.
///
/// ```compile_fail
/// fn requires_send<T: Send>() {}
/// requires_send::<xshm::DispatchServer>();
/// ```
#[derive(Debug)]
pub struct DispatchServer {
    ptr: NonNull<xipc_sys::Dispatch>,
    wake: Arc<WakeState>,
    sessions: Sessions,
    // Сырой владелец, а не Box: тот же указатель хранит C, и доступ через Box
    // между вызовами next нарушал бы его исключительность. Освобождает Drop.
    admission: Option<NonNull<Box<Admit>>>,
    _owner_thread: PhantomData<Rc<()>>,
}
impl DispatchServer {
    /// Создать сервер, допускающий всех клиентов в пределах max_clients.
    ///
    /// Сколько это может длиться и чем заканчивается, если имя занято, — то же,
    /// что у [`Server::bind`](crate::Server::bind).
    pub fn bind(lobby: &str, options: DispatchOptions) -> Result<Self> {
        Self::bind_inner(lobby, options, None)
    }
    /// О каждом зарегистрировавшемся клиенте спрашивают `callback`: true — впустить,
    /// false — клиент получит [`Error::Rejected`].
    ///
    /// Вызывает его `next_event` в своём потоке, и пока он решает, ждут все
    /// клиенты. Из него можно вызвать [`DispatchWake::wake`]. Допуск не обещает
    /// `Connected`: клиент мог уже уйти.
    ///
    /// Паника отклоняет одного клиента: он получает Rejected, сервер —
    /// [`DispatchEvent::Fault`] с его регистрацией, и о следующем спросят снова.
    /// При panic=abort завершается весь процесс.
    pub fn bind_with_admission<F>(
        lobby: &str,
        options: DispatchOptions,
        callback: F,
    ) -> Result<Self>
    where
        F: FnMut(&Registration) -> bool + 'static,
    {
        Self::bind_inner(lobby, options, Some(Box::new(callback)))
    }
    fn bind_inner(
        lobby: &str,
        options: DispatchOptions,
        callback: Option<Box<Admit>>,
    ) -> Result<Self> {
        let lobby = CString::new(lobby)?;
        let channel = options.channel.raw()?;
        let mut raw = xipc_sys::DispatchOptions {
            max_clients: options.max_clients,
            registration_timeout_ms: protocol_milliseconds(options.registration_timeout)?,
            channel_layout: channel.layout,
            security: channel.security,
            ns: channel.ns,
            decide: None,
            decide_ctx: std::ptr::null_mut(),
        };
        let ptr = NonNull::new(xipc_sys::xipc_dispatch_server_alloc()).ok_or(Error::Allocation)?;
        let server = Self {
            ptr,
            wake: Arc::new(WakeState(Mutex::new(Some(ptr)))),
            sessions: Sessions::default(),
            admission: callback.map(|callback| NonNull::from(Box::leak(Box::new(callback)))),
            _owner_thread: PhantomData,
        };
        if let Some(admission) = server.admission {
            raw.decide = Some(decide);
            raw.decide_ctx = admission.as_ptr().cast();
        }
        // SAFETY: незапущенный сервер, которым владеет только этот вызов; строка
        // и параметры с пространством и дескриптором живы до возврата, C их не
        // сохраняет. Обработчик живёт до C free, start его не вызывает.
        let code = unsafe {
            xipc_sys::xipc_dispatch_server_start(ptr.as_ptr(), lobby.as_ptr(), &raw const raw)
        };
        server.status(code)?;
        Ok(server)
    }
    fn status(&self, code: i32) -> Result<()> {
        check(code, || {
            // SAFETY: живой сервер в потоке-владельце.
            unsafe { xipc_sys::xipc_dispatch_last_ntstatus(self.ptr.as_ptr()) }
        })
    }
    /// Получить межпоточный сигнал пробуждения.
    pub fn wake_handle(&self) -> DispatchWake {
        DispatchWake(self.wake.clone())
    }
    /// Буфер должен вмещать channel.layout.c2s.max_message_size. Регистрация
    /// копируется до следующего C next; event не заимствует память C-сервера.
    pub fn next_event<'buffer>(
        &mut self,
        buffer: &'buffer mut [u8],
        wait: Wait,
    ) -> Result<DispatchEvent<'buffer>> {
        let cap = u32::try_from(buffer.len()).map_err(|_| Error::LengthTooLarge)?;
        let ms = wait.milliseconds()?;
        let mut raw = xipc_sys::DispatchEvent {
            kind: event::TIMEOUT,
            client_id: 0,
            slot: xipc_sys::MULTI_NO_SLOT,
            len: 0,
            reason: reason::NONE,
            error: status::OK,
            ntstatus: 0,
            reg: std::ptr::null(),
            session: 0,
        };
        // SAFETY: уникальный owner-thread, неподвижный обработчик;
        // buffer содержит cap доступных для записи байт и не сохраняется C.
        let code = unsafe {
            xipc_sys::xipc_dispatch_server_next(
                self.ptr.as_ptr(),
                buffer.as_mut_ptr().cast(),
                cap,
                ms,
                &raw mut raw,
            )
        };
        self.status(code)?;
        // SAFETY: указатель пуст либо действителен до следующего next, stop или
        // free; translate копирует данные до возврата.
        let reg = unsafe { raw.reg.as_ref() };
        self.sessions.translate(&raw, reg, buffer)
    }
    /// Отправить конкретной сессии без вытеснения предыдущих сообщений. О месте
    /// после Full сообщит [`request_writable`](Self::request_writable).
    ///
    /// Клиент ушёл, но его сообщения ещё придут из `next_event` —
    /// [`Error::SendClosed`]. Их больше нет, сессия закончилась или peer чужой —
    /// [`Error::Disconnected`]. Смерть процесса клиента замечает только
    /// `next_event`, отправка до него успешна.
    pub fn try_send(&mut self, peer: &DispatchPeer, data: &[u8]) -> Result<()> {
        let id = self.sessions.find(peer)?;
        let len = u32::try_from(data.len()).map_err(|_| Error::LengthTooLarge)?;
        // SAFETY: уникальный owner-thread, срез живёт весь вызов.
        let code = unsafe {
            xipc_sys::xipc_dispatch_try_send(self.ptr.as_ptr(), id, data.as_ptr().cast(), len)
        };
        self.status(code)
    }
    /// Отправить, вытеснив при нехватке места старые сообщения; возвращает их
    /// число. Ошибки те же, что у [`try_send`](Self::try_send), кроме Full.
    pub fn send_overwriting(&mut self, peer: &DispatchPeer, data: &[u8]) -> Result<u32> {
        let id = self.sessions.find(peer)?;
        let len = u32::try_from(data.len()).map_err(|_| Error::LengthTooLarge)?;
        let mut overwritten = 0;
        // SAFETY: те же гарантии сессии и времени жизни, что у try_send; счётчик
        // доступен для записи.
        let code = unsafe {
            xipc_sys::xipc_dispatch_send(
                self.ptr.as_ptr(),
                id,
                data.as_ptr().cast(),
                len,
                &raw mut overwritten,
            )
        };
        self.status(code)?;
        Ok(overwritten)
    }
    /// Попросить одно событие [`DispatchEvent::Writable`], когда поместится
    /// сообщение длиной `payload_len`, хотя бы и сейчас.
    ///
    /// Новый запрос заменяет прежний, конец сессии снимает оба. Длина, которая не
    /// поместится никогда, — [`Error::MessageTooSmall`] или
    /// [`Error::MessageTooLarge`]; после ошибки запроса нет.
    pub fn request_writable(&mut self, peer: &DispatchPeer, payload_len: usize) -> Result<()> {
        let id = self.sessions.find(peer)?;
        let len = u32::try_from(payload_len).map_err(|_| Error::LengthTooLarge)?;
        // SAFETY: уникальный сервер в потоке-владельце.
        let code = unsafe { xipc_sys::xipc_dispatch_request_writable(self.ptr.as_ptr(), id, len) };
        self.status(code)
    }
    /// Сессия этого сервера, о конце которой он ещё не сообщил: событие
    /// Disconnected впереди.
    pub(super) fn knows(&self, peer: &DispatchPeer) -> bool {
        self.sessions.find(peer).is_ok()
    }
    /// Отключить клиента. Его непрочитанные сообщения теряются, отправленные ему
    /// он ещё прочтёт.
    ///
    /// `Disconnected` поступит через `next_event` с причиной `Local`, а если клиент
    /// ушёл или умер раньше — с настоящей.
    pub fn disconnect(&mut self, peer: &DispatchPeer) -> Result<()> {
        let id = self.sessions.find(peer)?;
        // SAFETY: уникальный сервер в потоке-владельце.
        let code = unsafe { xipc_sys::xipc_dispatch_disconnect_client(self.ptr.as_ptr(), id) };
        self.status(code)
    }
}
impl Drop for DispatchServer {
    fn drop(&mut self) {
        let mut guard = self
            .wake
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = None;
        // SAFETY: владелец закрывает C до обработчика допуска. Mutex исключает
        // незавершённые wake; &mut self исключает пересечение с next и callback.
        unsafe { xipc_sys::xipc_dispatch_server_free(self.ptr.as_ptr()) };
        drop(guard);
        if let Some(admission) = self.admission.take() {
            // SAFETY: указатель из Box::leak, C уже освобождён и его не вызовет;
            // take исключает повторное освобождение.
            drop(unsafe { Box::from_raw(admission.as_ptr()) });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registration_uses_explicit_length_and_preserves_embedded_nul() {
        let mut raw = xipc_sys::Registration {
            pid: 42,
            revision: 7,
            name_len: 3,
            name: [0; 65],
        };
        raw.name[..3].copy_from_slice(b"a\0b");
        assert_eq!(Registration::copy_from(&raw).unwrap().name, "a\0b");
        raw.name_len = 65;
        assert!(matches!(
            Registration::copy_from(&raw),
            Err(Error::InvalidCoreResult)
        ));
        raw.name_len = 1;
        raw.name[0] = 0xff;
        assert!(matches!(
            Registration::copy_from(&raw),
            Err(Error::InvalidCoreResult)
        ));
    }

    /// Регистрация и событие, какими их отдаёт C.
    const fn client(revision: u16) -> xipc_sys::Registration {
        xipc_sys::Registration {
            pid: 42,
            revision,
            name_len: 0,
            name: [0; 65],
        }
    }
    const fn raw(kind: i32, session: u64) -> xipc_sys::DispatchEvent {
        xipc_sys::DispatchEvent {
            kind,
            client_id: 7,
            slot: 3,
            len: 0,
            reason: reason::NONE,
            error: status::OK,
            ntstatus: 0,
            reg: std::ptr::null(),
            session,
        }
    }

    /// Номер повторяется только через 2^32 подключений, поэтому события подставлены.
    #[test]
    fn a_returned_client_id_does_not_revive_the_old_peer() {
        let mut sessions = Sessions::default();
        let mut connect = |session| {
            let event = sessions
                .translate(&raw(event::CONNECT, session), Some(&client(1)), &[])
                .unwrap();
            let peer = match event {
                DispatchEvent::Connected { peer, .. } => peer,
                event => panic!("ожидался Connect: {event:?}"),
            };
            assert_eq!(sessions.find(&peer).unwrap(), 7);
            sessions
                .translate(&raw(event::DISCONNECT, session), None, &[])
                .unwrap();
            assert!(sessions.find(&peer).is_err());
            peer
        };
        let old = connect(10);
        let _gone = connect(11);
        sessions
            .translate(&raw(event::CONNECT, 12), Some(&client(1)), &[])
            .unwrap();
        assert!(matches!(
            sessions.find(&old),
            Err(Error::Disconnected(DisconnectReason::Unknown))
        ));
        // Событие прежней сессии не достаётся новой.
        let late = sessions.translate(&raw(event::WRITABLE, 10), None, &[]);
        assert!(matches!(late, Err(Error::InvalidCoreResult)), "{late:?}");
    }

    /// Отказ системы на настоящем сервере не вызвать, поэтому событие подставлено.
    #[test]
    fn a_fault_tells_whom_it_is_about_and_keeps_its_ntstatus() {
        const NO_MEMORY_IN_SYSTEM: i32 = 0xC000_009A_u32.cast_signed();
        let mut sessions = Sessions::default();
        sessions
            .translate(&raw(event::CONNECT, 10), Some(&client(5)), &[])
            .unwrap();
        for (client_id, expected) in [(7, Some(5)), (0, None)] {
            let fault = xipc_sys::DispatchEvent {
                client_id,
                error: status::NT,
                ntstatus: NO_MEMORY_IN_SYSTEM,
                ..raw(event::ERROR, 0)
            };
            match sessions.translate(&fault, None, &[]).unwrap() {
                DispatchEvent::Fault {
                    client_id: about,
                    error: Error::KernelCall { status },
                    registration,
                } => {
                    assert_eq!(about, expected.map(|_| 7));
                    assert_eq!(status, NO_MEMORY_IN_SYSTEM);
                    assert_eq!(registration.map(|client| client.revision), expected);
                }
                event => panic!("ожидался Fault: {event:?}"),
            }
        }
    }
}
