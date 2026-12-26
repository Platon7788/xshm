# xshm 2.0

Safe Rust IPC for Windows 10 and later, x86 and x64, over the single **xipc C
core**, 3.0.0 or a later 3.x. C and C++ programs use the same core directly;
Rust adds ownership, checked lifetimes, cancellation and bounded background
workers. The C sources live in
[`xhook/ipc`](https://github.com/Platon7788/xhook/tree/main/ipc).

**Coming from xshm 1.x?** Versions 1.x and 2.0 do not talk to each other: update
both sides of a channel together. Start with [MIGRATION.md](MIGRATION.md)
(in Russian).

## Quick start

A server, a client, one message there and back:

```rust
use std::time::Duration;
use xshm::{ChannelConfig, Client, ClientConnectOptions, ConnectBudget, Server, Wait};

fn main() -> xshm::Result<()> {
    let limit = Duration::from_secs(5);
    let name = format!("xshm_readme_{}", std::process::id());
    let mut server = Server::bind(&name, ChannelConfig::default())?;

    // Usually another process. It may start before the server.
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

More examples, all of them built with the crate, are in
[`examples/recipes.rs`](examples/recipes.rs).

## Which type to take

| You need | Server | Client |
|---|---|---|
| one client at a time | `Server`, `Session` | `Client::connect`, `connect_when_available` |
| up to 256 clients, your own loop | `MultiServer` | `Client::connect_multi` |
| the same, and to decide who gets in | `DispatchServer` | `Client::connect_dispatch` |
| the same on a background thread | `DispatchWorker` | `ClientWorker` around any connected `Client` |
| only to know whether a server is there | — | `ServerWatch` |

All kinds share the names: two servers of any kind cannot have the same one.

## What to know before writing code

**Sending.** `try_send` never drops anything and returns `Full` when there is no
room; `send_overwriting` evicts the oldest unread messages and returns their
number. After `Full` wait with `wait_for_space`; a server of many asks with
`request_writable` for one `Writable` event.

**The last messages.** `SendClosed` means: the peer is gone, but what it said has
not been read yet. Read until `Disconnected`, then close:

```rust
use xshm::{Client, Error, Result};

fn send_or_drain(client: &mut Client, message: &[u8], buffer: &mut Vec<u8>) -> Result<()> {
    match client.try_send(message) {
        Err(Error::SendClosed) => loop {
            match client.receive_into(buffer) {
                Ok(len) => println!("{:?}", &buffer[..len]),
                Err(Error::BufferTooSmall { required }) => buffer.resize(required, 0),
                Err(Error::Disconnected(_)) => return Ok(()), // everything has been read
                Err(error) => return Err(error),
            }
        },
        other => other,
    }
}
```

**A connection that waits, waits for a server and a place only.** `AccessDenied`,
`VersionMismatch`, `Untrusted` and failures of the system are returned at once,
even with `ConnectBudget::Infinite`. To go on, call again after a pause of your own.
`ConnectBudget::Attempt` is one attempt; against a living server it still takes up
to `handshake_timeout`.

**The death of a peer is noticed by a wait**, not by a send. Who only sends calls
`check_peer` from time to time.

**A completed send is not a read message.** `CommandCompletion` and
`stop_after_drain` say that a message is in shared memory, not that the peer has
read it.

**Between calls nothing moves.** `Server`, `MultiServer` and `DispatchServer` have
no thread of their own; clients get in only while `accept` or `next_event` runs.

## A server of many on a background thread

```rust
use xshm::*;

fn serve(lobby: &str) -> Result<DispatchWorker> {
    DispatchWorker::start_with_admission(
        lobby,
        DispatchOptions::default(),
        QueueLimits::default(),
        |registration| registration.revision == 1, // let it in?
        |sender, event| match event {
            DispatchWorkerEvent::Message { peer, data, .. } => {
                if let Ok(completion) = sender.submit_try_send(&peer, data) {
                    drop(completion); // the outcome does not matter here
                }
            }
            DispatchWorkerEvent::Failed { error } => eprintln!("the server is down: {error}"),
            _ => {}
        },
    )
}

/// Waits for the server and for a free place.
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

- Take resources at `Connected` and give them back at `Disconnected`: being let in
  is no promise that the client will be there.
- Queues are bounded by the number of commands and by bytes. The `submit_*_owned`
  methods take a `Vec<u8>` without copying it and charge its **capacity**; when a
  command is refused, `OwnedSendError` gives the vector back. Two copies of IPC
  remain: into shared memory and out of it.
- `stop` cancels what is queued, `stop_after_drain` sends it first. Both wait for the
  callbacks and cannot be called from one of them.
- Never stop or drop a worker in `DllMain`: under the loader lock its thread cannot
  end, and the wait lasts for ever.
- A panic is contained with `panic=unwind` only. With `panic=abort` it ends the
  process.

## Is the server there?

```rust
use xshm::{CancellationToken, Result, ServerWatch, Wait, WatchOptions};

fn follow(name: &str, stop: &CancellationToken) -> Result<()> {
    let mut watch = ServerWatch::open(name, WatchOptions::default())?;
    loop {
        let server = watch.wait_present(Wait::Infinite, Some(stop))?; // sleeps
        println!("server {} is there", server.pid);
        watch.wait_gone(server.instance, Wait::Infinite, Some(stop))?; // stopped or killed
        println!("server {} has gone", server.pid);
    }
}
```

An error of a watch means "it cannot be told", never "there is no server". If you
have a connection, wait for the end of `Client::server_instance`: the server seen
earlier may have been another one.

## Security

- The server says who may come: `Security`. By default this user and SYSTEM, from
  Medium integrity up.
- The client says whom it takes for a server: `ServerTrust`. By default a server of
  the same user, of SYSTEM or of Administrators. A server of another user needs both
  `ServerTrust::AnyUser` here and a suitable `Security` there. A client from Medium up
  never connects to a Low server.
- `PrivateNamespace` keeps other users from taking a name first. Both sides describe
  it with the same boundary and the same constructor:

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

Whoever `Security` admits can write to the shared memory. The core checks lengths
and positions, so nothing written there leads out of the buffers; the meaning is
yours to check. `peer_pid` at a server and everything in `Registration` are claimed by
the client. `client_id`, the slot and the layout at a client are for display.

## Build

Rust 1.100+, Windows MSVC. For source builds install CMake 4 and the MSVC C/C++
tools. Set exactly one input, always an absolute path:

```powershell
$env:XIPC_SOURCE_DIR = 'D:/GitHub/VsProjects/xhook/ipc'
cargo test --workspace
# or XIPC_SDK_PREFIX: an installed hosted Release SDK, xipc 3.0.0 or a later 3.x
```

For a path relative to the project let Cargo resolve it in `.cargo/config.toml`:

```toml
[env]
XIPC_SDK_PREFIX = { value = "sdk/xipc-x64", relative = true }
```

```toml
[dependencies]
xshm = { path = "../xshm" }
```

- The architecture and the static or dynamic Release CRT of the SDK must match Rust.
  This repository uses the static CRT. Debug CRT and CRT-free archives are rejected.
- The C compiler checks every declaration of `xipc-sys` against the xipc headers. A
  core of another major version, a new C code or a new field stops the build.
- A change of the input, CRT, compiler flags or toolset rebuilds `xipc-sys`. Cargo
  compares file times, and installing an SDK keeps the original ones: after replacing
  an SDK in place run `cargo clean -p xipc-sys`, or use a new prefix.

## Verification

GitHub CI is not used; everything runs locally, Debug and Release, on both targets:

```powershell
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
$env:RUSTDOCFLAGS = '-D warnings'; cargo doc --workspace --no-deps
# after a change of xipc-sys, its build script or the C headers, with XIPC_SOURCE_DIR
cargo test -p xipc-sys --test build_script -- --ignored
# a panic of a callback ends a process built with panic=abort
cargo test --test panic_abort -- --ignored
cargo deny check
```

The matrix of C and Rust processes is run from xhook, see [INTEROP](INTEROP.md).

## More

[MIGRATION](MIGRATION.md) from 1.x · [CHANGELOG](CHANGELOG.md) ·
[INTEROP](INTEROP.md), the contract with C and between versions ·
`cargo doc --open` for the API.

MIT. Dependencies retain their respective licenses.
