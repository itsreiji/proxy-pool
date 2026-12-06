use std::{
    io,
    net::{Ipv4Addr, Ipv6Addr},
    sync::Arc,
    time::Duration,
};

use proxy_pool_core::{
    auth::{constant_time_eq, verify_password},
    config::ProxyConfig,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::TcpStream,
    time::{Instant, timeout, timeout_at},
};

use crate::{
    connect::{TunnelAccounting, UpstreamFailure, open_upstream},
    observe::CountingIo,
    server::ProxyState,
};

pub(crate) async fn serve(mut stream: TcpStream, state: ProxyState) -> io::Result<()> {
    let mut shutdown = state.shutdown.subscribe();
    if *shutdown.borrow() {
        return Ok(());
    }
    let budget = Duration::from_millis(state.cfg.connect_timeout_ms);
    let deadline = state
        .negotiation_deadline
        .or_else(|| Instant::now().checked_add(budget))
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "SOCKS5 negotiation deadline"))?;
    let target = tokio::select! {
        biased;
        _ = shutdown.changed() => return Ok(()),
        target = timeout_at(deadline, negotiate(&mut stream, &state.cfg)) => {
            target.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "SOCKS5 negotiation timed out"))??
        }
    };
    let Some((host, port)) = target else {
        return Ok(());
    };

    let target = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let connection =
        state
            .shared
            .connections
            .register(state.peer.to_string(), state.listener.id(), target);
    let opened = tokio::select! {
        biased;
        _ = shutdown.changed() => return Ok(()),
        opened = open_upstream(&state, &host, port) => opened,
    };
    let status = match &opened {
        Ok(upstream) => {
            if let Some(connection) = &connection {
                connection.set_route(upstream.pool.clone(), upstream.endpoint.clone());
            }
            0
        }
        Err(UpstreamFailure::Timeout) => 6,
        Err(_) => 1,
    };
    tokio::select! {
        biased;
        _ = shutdown.changed() => return Ok(()),
        sent = timeout(budget, reply(&mut stream, status)) => {
            sent.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "SOCKS5 reply timed out"))??;
        }
    }
    let Ok(upstream) = opened else {
        return Ok(());
    };
    if let Some(connection) = &connection {
        connection.set_active();
    }
    let tunnel = TunnelAccounting::new(upstream, connection);
    tokio::spawn(async move {
        let mut tunnel = tunnel;
        // Keep the whole upstream owner: its Drop alone ends the attempt.
        if *shutdown.borrow() {
            return;
        }
        let mut upstream =
            CountingIo::new(&mut tunnel.upstream.stream, Arc::clone(&tunnel.counters));
        tokio::select! {
            biased;
            _ = shutdown.changed() => {},
            _ = copy_bidirectional(&mut stream, &mut upstream) => {},
        }
    });
    Ok(())
}

async fn negotiate(stream: &mut TcpStream, cfg: &ProxyConfig) -> io::Result<Option<(String, u16)>> {
    let mut greeting = [0; 2];
    stream.read_exact(&mut greeting).await?;
    let mut methods = [0; 255];
    let count = usize::from(greeting[1]);
    stream.read_exact(&mut methods[..count]).await?;
    let method = if cfg.password_hash.is_some() { 2 } else { 0 };
    if greeting[0] != 5 || count == 0 || !methods[..count].contains(&method) {
        stream.write_all(&[5, 255]).await?;
        return Ok(None);
    }
    stream.write_all(&[5, method]).await?;
    if let Some(hash) = &cfg.password_hash
        && !authenticate(stream, &cfg.username, hash).await?
    {
        return Ok(None);
    }
    match read_target(stream).await {
        Ok(target) => Ok(Some(target)),
        Err(status) => {
            reply(stream, status).await?;
            Ok(None)
        }
    }
}

async fn authenticate(stream: &mut TcpStream, username: &str, hash: &str) -> io::Result<bool> {
    let mut header = [0; 2];
    stream.read_exact(&mut header).await?;
    if header[0] != 1 || header[1] == 0 {
        stream.write_all(&[1, 1]).await?;
        return Ok(false);
    }
    let mut user = [0; 255];
    let user = &mut user[..usize::from(header[1])];
    stream.read_exact(user).await?;
    let length = stream.read_u8().await?;
    if length == 0 {
        stream.write_all(&[1, 1]).await?;
        return Ok(false);
    }
    let mut password = vec![0; usize::from(length)];
    stream.read_exact(&mut password).await?;
    let user_ok = constant_time_eq(user, username.as_bytes());
    let password = String::from_utf8(password);
    let utf8_ok = password.is_ok();
    let password = password.unwrap_or_default();
    let hash = hash.to_owned();
    // Even a wrong user or invalid UTF-8 password still runs password verification.
    let pass_ok =
        tokio::task::spawn_blocking(move || matches!(verify_password(&hash, &password), Ok(true)))
            .await
            .map_err(|_| io::Error::other("SOCKS5 password verification failed"))?;
    let accepted = user_ok & utf8_ok & pass_ok;
    stream.write_all(&[1, u8::from(!accepted)]).await?;
    Ok(accepted)
}

async fn read_target(stream: &mut TcpStream) -> Result<(String, u16), u8> {
    let mut header = [0; 4];
    stream.read_exact(&mut header).await.map_err(|_| 1)?;
    if header[0] != 5 || header[2] != 0 {
        return Err(1);
    }
    if header[1] != 1 {
        return Err(7);
    }
    let host = match header[3] {
        1 => {
            let mut ip = [0; 4];
            stream.read_exact(&mut ip).await.map_err(|_| 1)?;
            Ipv4Addr::from(ip).to_string()
        }
        4 => {
            let mut ip = [0; 16];
            stream.read_exact(&mut ip).await.map_err(|_| 1)?;
            Ipv6Addr::from(ip).to_string()
        }
        3 => {
            let length = stream.read_u8().await.map_err(|_| 1)?;
            if length == 0 {
                return Err(1);
            }
            let mut domain = vec![0; usize::from(length)];
            stream.read_exact(&mut domain).await.map_err(|_| 1)?;
            if !domain
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
            {
                return Err(1);
            }
            String::from_utf8(domain).map_err(|_| 1)?
        }
        _ => return Err(8),
    };
    let port = stream.read_u16().await.map_err(|_| 1)?;
    if port == 0 {
        return Err(1);
    }
    Ok((host, port))
}

async fn reply(stream: &mut TcpStream, status: u8) -> io::Result<()> {
    stream.write_all(&[5, status, 0, 1, 0, 0, 0, 0, 0, 0]).await
}

#[cfg(test)]
mod tests {
    use std::{io, sync::Arc, time::Duration};

    use hyper_util::{client::legacy::Client, rt::TokioExecutor};
    use proxy_pool_core::config::Config;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::{Semaphore, watch},
        time::{Instant, timeout},
    };

    use crate::{
        pool::SharedRuntime,
        server::{Listener, ProxyState},
    };

    #[tokio::test]
    async fn socks_dispatch_does_not_restart_the_detection_deadline() {
        let socket = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let mut client = TcpStream::connect(socket.local_addr().unwrap())
            .await
            .unwrap();
        let (stream, peer) = socket.accept().await.unwrap();
        let config = Config::default();
        let shared = SharedRuntime::from_config(&config);
        let state = ProxyState {
            cfg: config.proxy,
            relay: config.relay,
            client: Client::builder(TokioExecutor::new()).build_http(),
            semaphore: Arc::new(Semaphore::new(1)),
            shutdown: watch::channel(false).0,
            pools: None,
            peer,
            listener: Listener::Socks5,
            shared: shared.clone(),
            negotiation_deadline: Some(Instant::now()),
        };
        client.write_all(&[5, 1, 0]).await.unwrap();
        let result = timeout(Duration::from_millis(200), super::serve(stream, state))
            .await
            .expect("an exhausted detection budget cannot restart at SOCKS5 dispatch");
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        let mut response = Vec::new();
        timeout(Duration::from_secs(1), client.read_to_end(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(response.is_empty() || response == [5, 0]);
        assert!(shared.connections.snapshot().is_empty());
        assert_eq!(shared.overall.snapshot().attempts, 0);
    }
}
