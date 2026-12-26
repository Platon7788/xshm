//! Примеры из описания API и руководства по переходу. Запускать нечего: они
//! здесь, чтобы собираться с каждой версией крейта.
#![expect(dead_code, reason = "примеры собираются, но не вызываются")]
use std::time::Duration;
use xshm::*;

fn main() {}

// Дальше — то, что в приложении своё.
const fn handle(_message: &[u8]) {}
fn retry_later(_client: Client) {}
const fn record(_overwritten: u32) {}
const fn close_all(_error: &Error) {}
const fn report(_error: &Error) {}
const fn log(_client_id: u32) {}
/// Пауза в секунду. Ошибка — только `Cancelled`: без маяка отмену заметят позже,
/// но повторять без отступа нельзя.
fn pause(stop: &CancellationToken) -> Result<()> {
    let second = Duration::from_secs(1);
    match Beacon::unnamed().and_then(|beacon| beacon.wait(Wait::For(second), Some(stop))) {
        Err(Error::Cancelled) => Err(Error::Cancelled),
        Ok(()) | Err(Error::Timeout) => Ok(()),
        Err(error) => {
            report(&error);
            std::thread::sleep(second);
            Ok(())
        }
    }
}

// Подключение, отправка и чтение последнего сообщения.
fn ping(name: &str, stop: &CancellationToken, buffer: &mut Vec<u8>) -> Result<()> {
    let options = ClientConnectOptions::default();
    let budget = ConnectBudget::For(Duration::from_secs(5));
    let mut client = Client::connect_when_available(name, options, budget, Some(stop))?;
    let sent = send_when_fits(&mut client, b"ping", stop);
    // Сервер ушёл, но сказанное им ещё не прочитано.
    if matches!(sent, Err(Error::SendClosed)) {
        drain(&mut client, buffer)?;
    }
    sent
}
// SendClosed приходит и от отправки, и от ожидания места.
fn send_when_fits(client: &mut Client, message: &[u8], stop: &CancellationToken) -> Result<()> {
    loop {
        match client.try_send(message) {
            // Место появилось — отправить снова.
            Err(Error::Full) => {
                client.wait_for_space(message.len(), Wait::Infinite, Some(stop))?;
            }
            other => return other,
        }
    }
}
// После SendClosed: прочитать всё, что сервер успел сказать.
fn drain(client: &mut Client, buffer: &mut Vec<u8>) -> Result<()> {
    loop {
        match client.receive_into(buffer) {
            Ok(n) => handle(&buffer[..n]),
            Err(Error::BufferTooSmall { required }) => buffer.resize(required, 0), // кадр цел
            Err(Error::Disconnected(_)) => return Ok(()),                          // всё прочитано
            Err(error) => return Err(error),
        }
    }
}
fn local(name: &str, stop: &CancellationToken) -> Result<Client> {
    Client::connect(
        name,
        ServerTrust::SameUser,
        Duration::from_secs(1),
        Some(stop),
    )
}
fn any_server() -> ClientConnectOptions {
    ClientConnectOptions {
        trust: ServerTrust::AnyUser,
        ..Default::default()
    }
}

// Приватное пространство: обе стороны описывают его одинаково, одной границей и
// одним конструктором. Иначе — SecurityMismatch.
fn team() -> Result<PrivateNamespace> {
    PrivateNamespace::open("my_app")
}
fn private_server(name: &str) -> Result<Server> {
    let config = ChannelConfig {
        namespace: Some(team()?),
        ..Default::default()
    };
    Server::bind(name, config)
}
fn private_client(name: &str, stop: &CancellationToken) -> Result<Client> {
    let options = ClientConnectOptions {
        namespace: Some(team()?),
        ..Default::default()
    };
    Client::connect_when_available(name, options, ConnectBudget::Infinite, Some(stop))
}

// Повторять после ошибки — дело приложения, и обязательно с паузой.
fn persistent(name: &str, stop: &CancellationToken) -> Result<Client> {
    let options = ClientConnectOptions::default();
    loop {
        let budget = ConnectBudget::Infinite;
        match Client::connect_when_available(name, options.clone(), budget, Some(stop)) {
            Err(
                error @ (Error::AccessDenied | Error::VersionMismatch | Error::KernelCall { .. }),
            ) => {
                report(&error);
                pause(stop)?;
            }
            other => return other,
        }
    }
}

// Dispatch: дождаться и сервера, и места.
fn register(stop: &CancellationToken) -> Result<Client> {
    let options = DispatchClientOptions {
        when_full: WhenFull::Wait,
        ..Default::default()
    };
    let budget = ConnectBudget::Infinite;
    let (client, info) = Client::connect_dispatch("lobby", 1, "app", options, budget, Some(stop))?;
    log(info.client_id); // info.server — запуск, который принял
    Ok(client)
}

// Последнее сообщение сервера не теряется.
fn send_or_drain(client: &mut Client, message: &[u8], buffer: &mut Vec<u8>) -> Result<()> {
    match client.try_send(message) {
        Err(Error::SendClosed) => drain(client, buffer),
        Err(Error::Disconnected(_)) => Ok(()),
        other => other,
    }
}

// Multi: место без опроса и число вытесненных.
fn push(server: &mut MultiServer, peer: &MultiPeer, frame: &[u8]) -> Result<()> {
    match server.try_send(peer, frame) {
        // Позже придёт MultiEvent::Writable.
        Err(Error::Full) => server.request_writable(peer, frame.len()),
        other => other,
    }
}
fn latest(server: &mut MultiServer, peer: &MultiPeer, frame: &[u8]) -> Result<u32> {
    server.send_overwriting(peer, frame)
}

// Worker: отказ запуска не теряет соединение, остановка досылает очередь.
fn worker(client: Client, frame: Vec<u8>) -> Result<DrainOutcome> {
    let mut worker = match ClientWorker::spawn(client, QueueLimits::default(), |_, _| {}) {
        Ok(worker) => worker,
        Err(failed) => {
            let (error, client) = failed.into_parts();
            retry_later(client);
            return Err(error);
        }
    };
    let completion = worker.sender().submit_lossless_owned(frame)?;
    let sent: Sent = completion.wait(Wait::Infinite)?;
    record(sent.overwritten);
    worker.stop_after_drain(Wait::For(Duration::from_secs(2)))
}
fn short(client: Client) -> Result<ClientWorker> {
    Ok(ClientWorker::spawn(
        client,
        QueueLimits::default(),
        |_, _| {},
    )?)
}
fn confirmed(sender: &ClientSender, data: &[u8]) -> Result<Sent> {
    let limit = Wait::For(Duration::from_secs(1));
    let sent = sender.submit_try_send(data)?.wait(limit)?;
    drop(sender.submit_try_send(data)?); // результат намеренно не нужен
    Ok(sent)
}

// Dispatch: паника допуска отклоняет одного клиента.
fn serve(name: &str) -> Result<DispatchWorker> {
    DispatchWorker::start_with_admission(
        name,
        DispatchOptions::default(),
        QueueLimits::default(),
        |registration| registration.revision == 1,
        |sender, event| match event {
            DispatchWorkerEvent::Message { peer, data, .. } => {
                if let Ok(done) = sender.submit_try_send(&peer, data) {
                    drop(done);
                }
            }
            DispatchWorkerEvent::Failed { error } => close_all(&error),
            _ => {}
        },
    )
}
// Проститься и отключить: сначала дождаться, что последнее сообщение записано.
fn dismiss(sender: &DispatchSender, peer: &DispatchPeer, last: &[u8]) -> Result<()> {
    let limit = Wait::For(Duration::from_secs(1));
    let said = sender.submit_lossless(peer, last)?.wait(limit);
    sender.submit_disconnect(peer)?.wait(Wait::Infinite)?;
    said.map(drop)
}

// Дождаться сервера, затем его конца.
fn until_the_server_ends(name: &str, stop: &CancellationToken) -> Result<()> {
    let mut watch = ServerWatch::open(name, WatchOptions::default())?;
    let server = watch.wait_present(Wait::Infinite, Some(stop))?; // спит, пока сервера нет
    watch.wait_gone(server.instance, Wait::Infinite, Some(stop)) // остановился или упал
}
// Тот же конец, когда подключение есть: ждать надо запуска, который принял.
fn until_my_server_ends(
    watch: &mut ServerWatch,
    client: &Client,
    stop: &CancellationToken,
) -> Result<()> {
    match client.server_instance() {
        Some(server) => watch.wait_gone(server, Wait::Infinite, Some(stop)),
        None => Ok(()),
    }
}

// Производитель prof-shm: каждый путь цикла либо спит, либо выдерживает отступ.
struct Backoff;
impl Backoff {
    /// Ошибка — только `Cancelled`.
    fn wait(&mut self, stop: &CancellationToken) -> Result<()> {
        pause(stop)
    }
    const fn reset(&mut self) {}
}
enum Ended {
    Refused,
    Stable,
    Early,
}
fn run_session(_client: Client, _client_id: u32) -> Ended {
    Ended::Stable
}
// Кончается только отменой. Отступ — после каждого круга: вьюер, который падает
// сразу после старта, иначе крутил бы цикл без пауз.
fn producer(lobby: &str, stop: &CancellationToken, backoff: &mut Backoff) -> Result<()> {
    let mut watch = ServerWatch::open(lobby, WatchOptions::default())?;
    loop {
        match produce_once(lobby, &mut watch, stop, backoff) {
            Ok(()) => {}
            Err(Error::Cancelled) => return Ok(()),
            // Нет доступа, другая версия, чужой сервер; отказало и само ожидание.
            Err(error) => report(&error),
        }
        if backoff.wait(stop).is_err() {
            return Ok(());
        }
    }
}
fn produce_once(
    lobby: &str,
    watch: &mut ServerWatch,
    stop: &CancellationToken,
    backoff: &mut Backoff,
) -> Result<()> {
    let viewer = watch.wait_present(Wait::Infinite, Some(stop))?; // спит, пока вьюера нет
    let options = DispatchClientOptions {
        when_full: WhenFull::Wait, // спит, пока нет мест
        ..Default::default()
    };
    let budget = ConnectBudget::Infinite;
    let refused_by = match Client::connect_dispatch(lobby, 1, "app", options, budget, Some(stop)) {
        Ok((client, info)) => match run_session(client, info.client_id) {
            Ended::Refused => info.server, // вьюер принял и отказал сам
            Ended::Stable => {
                backoff.reset();
                return Ok(());
            }
            Ended::Early => return Ok(()),
        },
        // Отказал допуск. Подключения не было, известен только увиденный запуск.
        Err(Error::Rejected) => viewer.instance,
        Err(error) => return Err(error),
    };
    // Спит до конца отказавшего запуска. Ошибка не значит, что он кончился.
    watch.wait_gone(refused_by, Wait::Infinite, Some(stop))?;
    backoff.reset(); // новому запуску — наименьший отступ
    Ok(())
}
