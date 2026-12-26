//! Безопасный интерфейс единственного C-ядра xipc.
//!
//! Соединение имеет одного владельца, операции требуют `&mut self`, а сведения о
//! нём читаются через `&self`.
//! Приём копирует данные в буфер вызывающего: ссылок на изменяемую пиром
//! разделяемую память этот API не предоставляет.
mod cancel;
mod client_queue;
mod client_worker;
mod connection;
mod dispatch;
mod error;
mod multi;
mod options;
mod resources;
mod wait;
mod watch;
mod worker;

pub use cancel::CancellationToken;
pub use client_queue::{ClientSender, SenderId};
pub use client_worker::{ClientEvent, ClientWorker, SpawnError};
pub use connection::{Client, Server, ServerInstance, Session};
pub use dispatch::{
    DispatchConnectionInfo, DispatchEvent, DispatchPeer, DispatchServer, DispatchWake, Registration,
};
pub use error::{DisconnectReason, Error, Result};
pub use multi::{MultiEvent, MultiPeer, MultiServer, MultiWake};
pub use options::{
    ChannelConfig, ConnectBudget, Layout, MultiOptions, RingConfig, Security, ServerTrust, Wait,
    WhenFull,
};
pub use options::{ClientConnectOptions, Readiness};
pub use options::{DispatchClientOptions, DispatchOptions};
pub use resources::{Beacon, PrivateNamespace};
pub use wait::{ProcessExit, wait_any};
pub use watch::{ServerInfo, ServerKind, ServerWatch, WatchOptions};
pub use worker::{
    CommandCompletion, DispatchSender, DispatchWorker, DispatchWorkerEvent, DrainOutcome,
    OwnedSendError, QueueLimits, Sent,
};
