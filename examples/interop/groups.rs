use super::*;
fn recv(client: &mut Client, buffer: &mut [u8]) -> TestResult<usize> {
    progress();
    loop {
        match client.receive_into(buffer) {
            Err(Error::Empty) => checked(client.wait_readable(finite(), None))?,
            other => return checked(other),
        }
    }
}
fn ping(client: &mut Client, args: &Args) -> TestResult {
    let layout = client.layout().ok_or("missing layout")?;
    let mut buffer = vec![0; layout.s2c.max_message_size as usize];
    for k in 0..args.frames {
        let frame = payload::frame(k, 16);
        checked(client.try_send(&frame))?;
        let n = recv(client, &mut buffer)?;
        if buffer[..n] != xor(&frame, buffer.len()) {
            return Err("incorrect group echo".into());
        }
    }
    Ok(())
}
/// Отвечать, пока сервер не отключит. После `ends` отключённых уходят и остальные.
fn echo(
    client: &mut Client,
    args: &Args,
    cancel: &CancellationToken,
    ended: &AtomicU32,
) -> TestResult {
    let layout = client.layout().ok_or("missing layout")?;
    let mut buffer = vec![0; layout.s2c.max_message_size as usize];
    let reason = loop {
        progress();
        let result = match client.receive_into(&mut buffer) {
            Ok(n) => client.try_send(&xor(&buffer[..n], layout.c2s.max_message_size as usize)),
            Err(Error::Empty) => client.wait_readable(finite(), Some(cancel)),
            Err(error) => Err(error),
        };
        match result {
            Err(Error::Disconnected(reason)) => break reason,
            Err(Error::Cancelled) => return Ok(()),
            other => checked(other)?,
        }
    };
    out(&format!("INFO reason={}", reason_name(reason)));
    if ended.fetch_add(1, Ordering::SeqCst) + 1 >= args.ends.unwrap_or(args.count) {
        checked(cancel.cancel())?;
    }
    Ok(())
}
fn connect_multi(name: &str, args: &Args) -> TestResult<Client> {
    let options = ClientConnectOptions {
        namespace: namespace(args)?,
        ..ClientConnectOptions::default()
    };
    let budget = ConnectBudget::For(Duration::from_secs(20));
    let (client, slot) = checked(Client::connect_multi(name, options, budget, None))?;
    out(&format!("INFO slot={slot}"));
    Ok(client)
}
/// None — сервер отказал так, как и ждали.
fn connect_dispatch(name: &str, args: &Args) -> TestResult<Option<Client>> {
    let options = DispatchClientOptions {
        namespace: namespace(args)?,
        ..DispatchClientOptions::default()
    };
    let budget = ConnectBudget::For(Duration::from_secs(20));
    let result = Client::connect_dispatch(name, 1, &args.cname, options, budget, None);
    if args.expect.is_empty() {
        let (client, info) = checked(result)?;
        out(&format!("INFO id={}", info.client_id));
        return Ok(Some(client));
    }
    let Err(error) = result else {
        return Err("unexpected registration".into());
    };
    let got = err_name(&error);
    out(&format!("INFO err={got}"));
    if got == args.expect {
        Ok(None)
    } else {
        Err(format!("expected {}, got {got}", args.expect))
    }
}
fn clients(name: &str, args: &Args, multi: bool) -> TestResult {
    let pings = if multi {
        args.mode == "ping"
    } else {
        args.mode != "echo"
    };
    let cancel = checked(CancellationToken::new())?;
    let ended = AtomicU32::new(0);
    let one = || -> TestResult<Option<Client>> {
        let client = if multi {
            Some(connect_multi(name, args)?)
        } else {
            connect_dispatch(name, args)?
        };
        let Some(mut client) = client else {
            return Ok(None);
        };
        if pings {
            ping(&mut client, args)?;
        } else {
            echo(&mut client, args, &cancel, &ended)?;
        }
        Ok(Some(client))
    };
    let clients = thread::scope(|scope| {
        let threads: Vec<_> = (0..args.count).map(|_| scope.spawn(one)).collect();
        threads
            .into_iter()
            .map(|thread| {
                thread
                    .join()
                    .map_err(|_| "client thread panic".to_owned())?
            })
            .collect::<TestResult<Vec<_>>>()
    })?;
    if pings && args.expect.is_empty() {
        out(&format!("INFO pinged={}", args.count));
        // Сессии живут, пока их не отпустят.
        wait_for_release(args)?;
    }
    drop(clients);
    Ok(())
}
fn multi_server(name: &str, args: &Args) -> TestResult {
    let options = MultiOptions {
        channel: ChannelConfig {
            layout: args.layout,
            namespace: namespace(args)?,
            ..ChannelConfig::default()
        },
        ..MultiOptions::default()
    };
    let mut server = checked(MultiServer::bind(name, args.n, options))?;
    out("READY");
    let max = args.layout.s2c.max_message_size as usize;
    let mut buffer = vec![0; args.layout.c2s.max_message_size as usize];
    let mut ended = 0;
    let mut kicked = false;
    while ended < args.ends.unwrap_or(args.n) {
        match checked(server.next_event(&mut buffer, Wait::Infinite))? {
            MultiEvent::Connected(peer) => out(&format!("INFO connect={}", peer.slot())),
            MultiEvent::Message { peer, data } => {
                progress();
                checked(server.try_send(&peer, &xor(data, max)))?;
                if !kicked && args.kick == Some(peer.slot()) {
                    checked(server.disconnect(&peer))?;
                    kicked = true;
                }
            }
            MultiEvent::Disconnected { peer, reason, .. } => {
                let reason = reason_name(reason);
                out(&format!("INFO disconnect={}:{reason}", peer.slot()));
                ended += 1;
            }
            MultiEvent::Fault { error, .. } => out(&format!("INFO err={}", err_name(&error))),
            _ => {}
        }
    }
    Ok(())
}
fn dispatch_server(name: &str, args: &Args) -> TestResult {
    let options = DispatchOptions {
        max_clients: args.max_clients,
        channel: ChannelConfig {
            namespace: namespace(args)?,
            ..ChannelConfig::default()
        },
        ..DispatchOptions::default()
    };
    let max = options.channel.layout.s2c.max_message_size as usize;
    let mut buffer = vec![0; options.channel.layout.c2s.max_message_size as usize];
    let refused = args.reject.clone();
    let admit = move |client: &Registration| refused.is_empty() || client.name != refused;
    let mut server = checked(DispatchServer::bind_with_admission(name, options, admit))?;
    out("READY");
    let mut ended = 0;
    while ended < args.ends.unwrap_or(1) {
        match checked(server.next_event(&mut buffer, Wait::Infinite))? {
            DispatchEvent::Connected { peer, registration } => out(&format!(
                "INFO connect={}:{}:{}",
                peer.client_id(),
                registration.name,
                registration.pid
            )),
            DispatchEvent::Message { peer, data, .. } => {
                progress();
                checked(server.try_send(&peer, &xor(data, max)))?;
            }
            DispatchEvent::Disconnected { peer, reason, .. } => {
                let reason = reason_name(reason);
                out(&format!("INFO disconnect={}:{reason}", peer.client_id()));
                ended += 1;
            }
            DispatchEvent::Fault { error, .. } => out(&format!("INFO err={}", err_name(&error))),
            _ => {}
        }
    }
    Ok(())
}
fn watch_client(name: &str, args: &Args) -> TestResult {
    let options = WatchOptions {
        namespace: namespace(args)?,
        ..WatchOptions::default()
    };
    let mut watch = checked(ServerWatch::open(name, options))?;
    out("INFO waiting=1");
    let server = checked(watch.wait_present(finite(), None))?;
    out(&format!("INFO present={}:{:?}", server.pid, server.kind));
    checked(watch.wait_gone(server.instance, finite(), None))?;
    out("INFO gone=1");
    match checked(watch.current())? {
        None => out("INFO current=None"),
        Some(server) => out(&format!("INFO current={}", server.pid)),
    }
    Ok(())
}
pub(super) fn run(scenario: &str, name: &str, args: &Args) -> TestResult {
    // Приватное пространство задают ключи, а не сценарий.
    match scenario.strip_prefix("ns-").unwrap_or(scenario) {
        "multi-server" => multi_server(name, args),
        "multi-client" => clients(name, args, true),
        "dispatch-server" => dispatch_server(name, args),
        "dispatch-client" => clients(name, args, false),
        "dispatch-client-hello-die" => {
            let (name, client) = (name.to_owned(), args.cname.clone());
            let limit = Duration::from_secs(30);
            let options = DispatchClientOptions {
                handshake_timeout: limit,
                ..DispatchClientOptions::default()
            };
            let budget = ConnectBudget::For(limit);
            die_in_handshake(move || {
                Client::connect_dispatch(&name, 1, &client, options, budget, None)
            })
        }
        "watch-client" => watch_client(name, args),
        "beacon-wait" => {
            let beacon = checked(Beacon::open(name))?;
            out("INFO waiting=1");
            checked(beacon.wait(finite(), None))?;
            out("INFO woken=1");
            checked(beacon.lower())
        }
        "beacon-raise" => {
            checked(checked(Beacon::open(name))?.raise())?;
            out("INFO raised=1");
            Ok(())
        }
        _ => Err(format!("unknown scenario {scenario}")),
    }
}
