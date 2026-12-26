//! Обмен сообщениями между процессами Windows через общую память.
//!
//! Протокол целиком в C-ядре xipc 3.x из xhook/ipc; программы на C и C++ берут то
//! же ядро. Rust отвечает за владение, время жизни, отмену и ограниченные очереди.
//! Ссылок на память, которую меняет пир, API не выдаёт: приём копирует данные.
//!
//! # С чего начать
//!
//! | Нужно | Сервер | Клиент |
//! |---|---|---|
//! | один клиент за раз | [`Server`] | [`Client::connect_when_available`] |
//! | до 256 клиентов в своём цикле | [`MultiServer`] | [`Client::connect_multi`] |
//! | то же с допуском | [`DispatchServer`] | [`Client::connect_dispatch`] |
//! | то же в фоновом потоке | [`DispatchWorker`] | [`ClientWorker`] |
//! | узнать, есть ли сервер | — | [`ServerWatch`] |
//!
//! ```
//! use std::time::Duration;
//! use xshm::{ChannelConfig, Client, Server, ServerTrust, Wait};
//!
//! let limit = Duration::from_secs(5);
//! let name = format!("xshm_doc_start_{}", std::process::id());
//! let mut server = Server::bind(&name, ChannelConfig::default())?;
//! let client = std::thread::spawn(move || {
//!     let mut client = Client::connect(&name, ServerTrust::SameUser, limit, None)?;
//!     client.try_send(b"ping")
//! });
//! let mut session = server.accept(Wait::For(limit), None)?;
//! session.wait_readable(Wait::For(limit), None)?;
//! let mut buffer = [0; 16];
//! let len = session.receive_into(&mut buffer)?;
//! assert_eq!(&buffer[..len], b"ping");
//! client.join().unwrap()?;
//! # Ok::<(), xshm::Error>(())
//! ```
//!
//! # Что верно для всех видов
//!
//! - Отправлено — значит записано в общую память, а не прочитано пиром.
//! - [`Error::SendClosed`] — пир ушёл, но его сообщения ещё не прочитаны: читайте до
//!   [`Error::Disconnected`].
//! - Подключение со сроком ждёт только сервера и места, остальные ошибки приходят
//!   сразу. Одна попытка, [`ConnectBudget::Attempt`], ждёт живого сервера не дольше
//!   `handshake_timeout`.
//! - Смерть процесса пира замечают ожидания и `check_peer`, а не отправка.
//! - Своего потока у серверов нет, кроме [`DispatchWorker`]: клиенты входят, только
//!   пока выполняется `accept` или `next_event`.
//!
//! # Чему нельзя верить
//!
//! Кого пускать, решает только [`Security`]. Допущенный процесс может писать в общую
//! память: ядро проверит длины и позиции, но не смысл. PID клиента и всё в
//! [`Registration`] назвал сам клиент. Номер места, `client_id` и раскладка у клиента
//! прочитаны без проверки и годятся для показа.
//!
//! Такой процесс может и съесть чужой сигнал, поэтому [`Wait::Infinite`] и
//! [`ConnectBudget::Infinite`] рассчитаны на честных участников. Кто им не доверяет,
//! задаёт срок.
//!
//! Переход с 1.x описан в `MIGRATION.md`, договор с C и между версиями — в
//! `INTEROP.md`.
mod thread_hook;
mod transport;
pub use thread_hook::{set_thread_start_hook, thread_start_hook};
pub use transport::*;

// Блоки Rust из README собираются как doctest.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
#[doc = include_str!("../README.ru.md")]
struct Readme;
