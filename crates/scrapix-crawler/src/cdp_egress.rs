//! The CDP renderer's way out: a SOCKS5 proxy on loopback that connects
//! only to addresses a rendered page may reach.
//!
//! Each render has one of its own, the proxy of its browser context, so every
//! TCP connection a page causes goes through it, whichever part of the page
//! asked, and ends with the render. The browser is launched with another one,
//! for what belongs to no render.
//!
//! A page's connections include those its request guard is never shown
//! (requests of cross-site iframes and shared workers, WebSockets,
//! speculative prefetches). Chrome sends host names unresolved: the address
//! checked here is the address connected to, so a name cannot resolve to one
//! address for the check and to another for the connection.
//!
//! Chrome's own fallback between a host's addresses goes with its name
//! resolution, so it is done here: see [`connect_first`].

use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::pin::{pin, Pin};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use futures::future::select_all;
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::debug;

use crate::renderer_cdp::AbortOnDrop;
use crate::safe_dns::{is_link_local_or_metadata, is_public_ip};

/// Longest a client may take to say where it wants to connect.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest a host name may take to resolve, the wait for its turn included.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Lookups the browser renders of this process run at once, those they gave
/// up on included. Each holds a thread of Tokio's blocking pool (512, shared
/// with the rest of the process).
const MAX_LOOKUPS: usize = 96;

/// Lookups of the pages to render themselves, counted apart: names a page
/// asks for never keep another page from being reached.
const MAX_TARGET_LOOKUPS: usize = 32;

/// Lookups one render runs at once.
const MAX_RENDER_LOOKUPS: usize = 16;

/// Longest attempt to connect to a host, all its addresses together.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long one address of a host is tried before the next one is too.
const NEXT_ADDRESS_DELAY: Duration = Duration::from_millis(250);

/// Most addresses of a host tried.
const MAX_ADDRESSES: usize = 16;

/// Most addresses of a host tried at the same time.
const MAX_ATTEMPTS: usize = 3;

/// How long an address is tried, at least, before another takes its place:
/// time for a lost first packet to be sent again (after 1 s) and answered.
const MIN_ATTEMPT: Duration = Duration::from_secs(2);

/// How long the other side of a tunnel is served once one side is done.
const CLOSE_GRACE: Duration = Duration::from_secs(3);

/// Longest a tunnel may carry nothing, in either direction.
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// Connections a proxy serves at once. Chrome opens at most 32 to the proxy
/// of a browser context, WebSockets aside.
const MAX_CONNECTIONS: usize = 64;

const SOCKS5: u8 = 5;
const NO_AUTH: u8 = 0;
const CONNECT: u8 = 1;

/// SOCKS5 reply codes.
const SUCCEEDED: u8 = 0;
const NOT_ALLOWED: u8 = 2;
const HOST_UNREACHABLE: u8 = 4;
const COMMAND_NOT_SUPPORTED: u8 = 7;

/// The DNS lookups of one render, its request guard's and its egress
/// proxy's: clones share the render's places, and all share the process's.
///
/// The system resolver cannot be interrupted: a lookup given up on keeps its
/// thread, and so its places, until the resolver answers.
#[derive(Clone)]
pub(crate) struct Lookups {
    pub(crate) render: Arc<Semaphore>,
    pub(crate) process: Arc<Semaphore>,
    /// The host of the page to render, and the places of such hosts.
    target: Option<(Arc<str>, Arc<Semaphore>)>,
    timeout: Duration,
}

impl Lookups {
    /// The lookups of a new render.
    pub(crate) fn new() -> Self {
        static PROCESS: LazyLock<Arc<Semaphore>> =
            LazyLock::new(|| Arc::new(Semaphore::new(MAX_LOOKUPS)));
        Self {
            render: Arc::new(Semaphore::new(MAX_RENDER_LOOKUPS)),
            process: PROCESS.clone(),
            target: None,
            timeout: LOOKUP_TIMEOUT,
        }
    }

    /// The lookups of a render of `url`.
    pub(crate) fn of(url: &str) -> Self {
        static TARGETS: LazyLock<Arc<Semaphore>> =
            LazyLock::new(|| Arc::new(Semaphore::new(MAX_TARGET_LOOKUPS)));
        let host = url::Url::parse(url)
            .ok()
            .and_then(|url| url.host_str().map(Arc::from));
        Self {
            target: host.map(|host| (host, TARGETS.clone())),
            ..Self::new()
        }
    }

    /// The addresses of `host`, as the system resolves it.
    pub(crate) async fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        let name = host.to_string();
        let lookup = move || Ok((name.as_str(), port).to_socket_addrs()?.collect());
        self.places_for(host).run(lookup).await
    }

    /// Where a lookup of `host` takes its places.
    fn places_for(&self, host: &str) -> Self {
        match &self.target {
            Some((target, places)) if **target == *host => Self {
                process: places.clone(),
                // Not behind the page's other names either.
                render: Arc::new(Semaphore::new(1)),
                ..self.clone()
            },
            _ => self.clone(),
        }
    }

    /// Run `lookup`, which blocks, once there is a place for it.
    async fn run<T: Send + 'static>(
        &self,
        lookup: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let lookup = async {
            let render = self.render.clone().acquire_owned().await;
            let process = self.process.clone().acquire_owned().await;
            let places = (
                render.map_err(io::Error::other)?,
                process.map_err(io::Error::other)?,
            );
            tokio::task::spawn_blocking(move || {
                // Freed by the lookup's end, not by its caller's.
                let _places = places;
                lookup()
            })
            .await
            .map_err(io::Error::other)?
        };
        in_time(lookup, self.timeout).await
    }
}

/// A running egress proxy; dropping it closes its connections.
pub(crate) struct EgressProxy {
    address: SocketAddr,
    _task: AbortOnDrop,
}

impl EgressProxy {
    /// Listen on a free loopback port. `allow_private_ips` has the meaning
    /// it has for render targets: host names may resolve to private
    /// addresses (never link-local ones), IP literals must stay public.
    pub(crate) async fn start(allow_private_ips: bool, lookups: Lookups) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        let task = tokio::spawn(accept(
            listener,
            allow_private_ips,
            lookups,
            MAX_CONNECTIONS,
        ));
        Ok(Self {
            address,
            _task: task.into(),
        })
    }

    /// The proxy's URL, as Chrome takes it.
    pub(crate) fn url(&self) -> String {
        format!("socks5://{}", self.address)
    }
}

/// Serve what connects to `listener`, at most `max_connections` at once: the
/// others wait to be accepted. The connections end with this future.
async fn accept(
    listener: TcpListener,
    allow_private_ips: bool,
    lookups: Lookups,
    max_connections: usize,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept(), if connections.len() < max_connections => match accepted {
                Ok((client, _)) => {
                    let lookups = lookups.clone();
                    connections.spawn(async move {
                        if let Err(e) = serve(client, allow_private_ips, &lookups).await {
                            debug!(error = %e, "Browser connection ended");
                        }
                    });
                }
                Err(e) => {
                    // Out of file descriptors, most likely: let some go.
                    debug!(error = %e, "Could not accept a browser connection");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            Some(_) = connections.join_next() => {}
        }
    }
}

/// Where a client asks to connect.
enum Target {
    Ip(IpAddr),
    Host(String),
}

async fn serve(
    mut client: TcpStream,
    allow_private_ips: bool,
    lookups: &Lookups,
) -> io::Result<()> {
    let request = in_time(handshake(&mut client), HANDSHAKE_TIMEOUT).await?;
    let Some((target, port)) = request else {
        return reply(&mut client, COMMAND_NOT_SUPPORTED).await;
    };
    let addresses = allowed_addresses(&target, port, allow_private_ips, lookups).await;
    if addresses.is_empty() {
        return reply(&mut client, NOT_ALLOWED).await;
    }
    let Some(server) = connect_first(in_turn(addresses), TcpStream::connect).await else {
        return reply(&mut client, HOST_UNREACHABLE).await;
    };
    let _ = server.set_nodelay(true);
    let _ = client.set_nodelay(true);
    reply(&mut client, SUCCEEDED).await?;
    tunnel(client, server, CLOSE_GRACE, IDLE_TIMEOUT).await
}

/// The result of `step`, an error once it took `limit`.
async fn in_time<T>(step: impl Future<Output = io::Result<T>>, limit: Duration) -> io::Result<T> {
    tokio::time::timeout(limit, step)
        .await
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
}

/// `addresses` with the two IP families alternating, the system's preferred
/// one first, so that a family that does not work costs one attempt.
fn in_turn(addresses: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let count = addresses.len().min(MAX_ADDRESSES);
    let v6_first = addresses.first().is_some_and(SocketAddr::is_ipv6);
    let (first, second): (Vec<_>, Vec<_>) =
        addresses.into_iter().partition(|a| a.is_ipv6() == v6_first);
    let (mut first, mut second) = (first.into_iter(), second.into_iter());
    std::iter::from_fn(|| Some([first.next(), second.next()]))
        .take_while(|pair| pair.iter().any(Option::is_some))
        .flatten()
        .flatten()
        .take(count)
        .collect()
}

/// The first connection made to one of `addresses`. An address that does
/// not answer is left running while the next ones are tried, at most
/// [`MAX_ATTEMPTS`] together: past that the oldest one is given up, once it
/// had [`MIN_ATTEMPT`]. One that fails makes room for the next at once.
async fn connect_first<T, F>(
    addresses: Vec<SocketAddr>,
    connect: impl Fn(SocketAddr) -> F,
) -> Option<T>
where
    F: Future<Output = io::Result<T>>,
{
    let mut addresses = addresses.into_iter();
    // With their start, oldest first.
    let mut attempts: Vec<(Instant, Pin<Box<F>>)> = Vec::with_capacity(MAX_ATTEMPTS);
    let first = async {
        loop {
            match addresses.next() {
                Some(address) => {
                    if attempts.len() == MAX_ATTEMPTS {
                        drop(attempts.remove(0));
                    }
                    attempts.push((Instant::now(), Box::pin(connect(address))));
                }
                None if attempts.is_empty() => return None,
                None => {}
            }
            let mut next = Instant::now() + NEXT_ADDRESS_DELAY;
            if attempts.len() == MAX_ATTEMPTS {
                next = next.max(attempts[0].0 + MIN_ATTEMPT);
            }
            let ended = async {
                let (result, index, _) = select_all(attempts.iter_mut().map(|(_, a)| a)).await;
                (result, index)
            };
            tokio::select! {
                (result, index) = ended => {
                    if let Ok(connection) = result {
                        return Some(connection);
                    }
                    drop(attempts.remove(index));
                }
                () = tokio::time::sleep_until(next), if addresses.len() > 0 => {}
            }
        }
    };
    tokio::time::timeout(CONNECT_TIMEOUT, first)
        .await
        .unwrap_or_default()
}

/// Carry bytes both ways until both sides are done, `grace` after the first
/// one is, or once nothing moved for `idle`. Both connections are closed
/// then: a server that never closes its side cannot keep them.
async fn tunnel(
    mut client: TcpStream,
    mut server: TcpStream,
    grace: Duration,
    idle: Duration,
) -> io::Result<()> {
    let last_byte = Mutex::new(Instant::now());
    let (from_client, to_client) = client.split();
    let (from_server, to_server) = server.split();
    let mut upload = pin!(copy(from_client, to_server, &last_byte));
    let mut download = pin!(copy(from_server, to_client, &last_byte));
    let idle = async {
        loop {
            let until = *last_byte.lock() + idle;
            if until <= Instant::now() {
                return;
            }
            tokio::time::sleep_until(until).await;
        }
    };
    let other: Pin<&mut (dyn Future<Output = io::Result<()>> + Send)> = tokio::select! {
        done = &mut upload => {
            done?;
            download
        }
        done = &mut download => {
            done?;
            upload
        }
        () = idle => return Ok(()),
    };
    tokio::time::timeout(grace, other).await.unwrap_or(Ok(()))
}

/// Copy `from` to `to` until it ends, then say so to the other side.
async fn copy(
    mut from: ReadHalf<'_>,
    mut to: WriteHalf<'_>,
    last_byte: &Mutex<Instant>,
) -> io::Result<()> {
    let mut buffer = vec![0; 8 * 1024];
    loop {
        let read = from.read(&mut buffer).await?;
        if read == 0 {
            return to.shutdown().await;
        }
        to.write_all(&buffer[..read]).await?;
        *last_byte.lock() = Instant::now();
    }
}

/// Read the SOCKS5 greeting and request; `None` for anything but a TCP
/// connection.
async fn handshake(client: &mut TcpStream) -> io::Result<Option<(Target, u16)>> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "not a SOCKS5 client");
    if client.read_u8().await? != SOCKS5 {
        return Err(invalid());
    }
    let mut methods = vec![0; usize::from(client.read_u8().await?)];
    client.read_exact(&mut methods).await?;
    if !methods.contains(&NO_AUTH) {
        return Err(invalid());
    }
    client.write_all(&[SOCKS5, NO_AUTH]).await?;

    if client.read_u8().await? != SOCKS5 {
        return Err(invalid());
    }
    let command = client.read_u8().await?;
    let _reserved = client.read_u8().await?;
    let target = match client.read_u8().await? {
        1 => Target::Ip(Ipv4Addr::from(client.read_u32().await?).into()),
        3 => {
            let mut name = vec![0; usize::from(client.read_u8().await?)];
            client.read_exact(&mut name).await?;
            let name = String::from_utf8(name).map_err(|_| invalid())?;
            // A client may write an IP literal as a name.
            match name.parse() {
                Ok(ip) => Target::Ip(ip),
                Err(_) => Target::Host(name),
            }
        }
        4 => Target::Ip(Ipv6Addr::from(client.read_u128().await?).into()),
        _ => return Err(invalid()),
    };
    let port = client.read_u16().await?;
    Ok((command == CONNECT).then_some((target, port)))
}

/// The addresses of `target` a page may connect to: the rules of the
/// renderer's request guard, applied to the resolved addresses.
async fn allowed_addresses(
    target: &Target,
    port: u16,
    allow_private_ips: bool,
    lookups: &Lookups,
) -> Vec<SocketAddr> {
    match target {
        Target::Ip(ip) if is_public_ip(*ip) => vec![SocketAddr::new(*ip, port)],
        Target::Ip(ip) => {
            debug!(%ip, "Browser connection to a non-public address refused");
            Vec::new()
        }
        Target::Host(host) => {
            let resolved = match lookups.resolve(host, port).await {
                Ok(resolved) => resolved,
                Err(e) => {
                    debug!(host, error = %e, "DNS lookup failed for a browser connection");
                    return Vec::new();
                }
            };
            let allowed = |a: &SocketAddr| {
                if allow_private_ips {
                    !is_link_local_or_metadata(a.ip())
                } else {
                    is_public_ip(a.ip())
                }
            };
            // One refused address refuses the host, as for a render target.
            if !resolved.iter().all(allowed) {
                debug!(host, "Browser connection to a non-public address refused");
                return Vec::new();
            }
            resolved
        }
    }
}

async fn reply(client: &mut TcpStream, code: u8) -> io::Result<()> {
    // The bound address is not known to the client's benefit: 0.0.0.0:0.
    client
        .write_all(&[SOCKS5, code, 0, 1, 0, 0, 0, 0, 0, 0])
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ask the proxy for `host:port`; the reply code and the connection.
    async fn connect(proxy: &EgressProxy, address: &[u8], port: u16) -> (u8, TcpStream) {
        let mut stream = TcpStream::connect(proxy.address).await.unwrap();
        stream.write_all(&[5, 1, 0]).await.unwrap();
        let mut greeting = [0; 2];
        stream.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [5, 0]);
        let mut request = vec![5, 1, 0];
        request.extend_from_slice(address);
        request.extend_from_slice(&port.to_be_bytes());
        stream.write_all(&request).await.unwrap();
        let mut answer = [0; 10];
        stream.read_exact(&mut answer).await.unwrap();
        (answer[1], stream)
    }

    fn name(host: &str) -> Vec<u8> {
        let mut address = vec![3, u8::try_from(host.len()).unwrap()];
        address.extend_from_slice(host.as_bytes());
        address
    }

    /// A loopback server answering `pong` to whoever connects.
    async fn internal_server() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = s.write_all(b"pong").await;
            }
        });
        (port, hits)
    }

    #[tokio::test]
    async fn refuses_non_public_addresses_however_they_are_written() {
        let (port, hits) = internal_server().await;
        let proxy = EgressProxy::start(false, Lookups::new()).await.unwrap();
        let mapped = Ipv4Addr::LOCALHOST.to_ipv6_mapped().octets();
        let mut v6 = vec![4];
        v6.extend_from_slice(&mapped);
        for address in [
            vec![1, 127, 0, 0, 1],
            vec![1, 169, 254, 169, 254],
            v6,
            name("127.0.0.1"),
            name("localhost"),
        ] {
            let (code, _) = connect(&proxy, &address, port).await;
            assert_eq!(code, NOT_ALLOWED, "{address:?}");
        }
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// With the opt-out a name may resolve to loopback; literals may not.
    #[tokio::test]
    async fn private_opt_out_covers_names_only() {
        let (port, _) = internal_server().await;
        let proxy = EgressProxy::start(true, Lookups::new()).await.unwrap();
        let (code, mut stream) = connect(&proxy, &name("localhost"), port).await;
        assert_eq!(code, SUCCEEDED);
        let mut body = String::new();
        stream.read_to_string(&mut body).await.unwrap();
        assert_eq!(body, "pong");
        for address in [vec![1, 127, 0, 0, 1], vec![1, 169, 254, 169, 254]] {
            assert_eq!(connect(&proxy, &address, port).await.0, NOT_ALLOWED);
        }
    }

    #[tokio::test]
    async fn only_connect_is_supported() {
        let proxy = EgressProxy::start(false, Lookups::new()).await.unwrap();
        let mut stream = TcpStream::connect(proxy.address).await.unwrap();
        // UDP ASSOCIATE.
        stream
            .write_all(&[5, 1, 0, 5, 3, 0, 1, 8, 8, 8, 8, 0, 53])
            .await
            .unwrap();
        let mut answer = [0; 12];
        stream.read_exact(&mut answer).await.unwrap();
        assert_eq!(answer[3], COMMAND_NOT_SUPPORTED);
    }

    /// A loopback server that hands over its connections.
    async fn listening() -> (TcpListener, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    /// Whether the other end of `stream` is gone within `wait`: writes to
    /// a closed connection fail.
    async fn closed_within(stream: &mut TcpStream, wait: Duration) -> bool {
        tokio::time::timeout(wait, async {
            while stream.write_all(b"x").await.is_ok() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .is_ok()
    }

    /// A server that sees the browser leave and keeps its side open.
    #[tokio::test]
    async fn a_server_that_never_closes_does_not_keep_the_connection() {
        let (listener, port) = listening().await;
        let proxy = EgressProxy::start(true, Lookups::new()).await.unwrap();
        let (code, client) = connect(&proxy, &name("localhost"), port).await;
        assert_eq!(code, SUCCEEDED);
        let (mut server, _) = listener.accept().await.unwrap();
        drop(client);
        // Told at once that the browser is done...
        assert_eq!(server.read(&mut [0; 8]).await.unwrap(), 0);
        // ... and cut off without having closed anything. Nothing is
        // written before that: a write would end the tunnel by itself.
        tokio::time::sleep(CLOSE_GRACE + Duration::from_millis(500)).await;
        let _ = server.write_all(b"x").await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            server.write_all(b"x").await.is_err() || server.read(&mut [0; 8]).await.is_err(),
            "the connection to the server is still open"
        );
    }

    /// What the server sends after the client's half-close still arrives.
    #[tokio::test]
    async fn an_answer_after_a_half_close_is_delivered() {
        let (listener, port) = listening().await;
        let proxy = EgressProxy::start(true, Lookups::new()).await.unwrap();
        let (_, mut client) = connect(&proxy, &name("localhost"), port).await;
        let (mut server, _) = listener.accept().await.unwrap();
        client.write_all(b"question").await.unwrap();
        client.shutdown().await.unwrap();
        let mut question = String::new();
        server.read_to_string(&mut question).await.unwrap();
        assert_eq!(question, "question");
        let answer = vec![7; 1024 * 1024];
        server.write_all(&answer).await.unwrap();
        drop(server);
        let mut received = Vec::new();
        client.read_to_end(&mut received).await.unwrap();
        assert!(received == answer, "{} bytes", received.len());
    }

    #[tokio::test]
    async fn dropping_the_proxy_closes_its_connections() {
        let (listener, port) = listening().await;
        let proxy = EgressProxy::start(true, Lookups::new()).await.unwrap();
        let (_, mut client) = connect(&proxy, &name("localhost"), port).await;
        let (mut server, _) = listener.accept().await.unwrap();
        drop(proxy);
        assert!(closed_within(&mut server, Duration::from_secs(2)).await);
        assert!(closed_within(&mut client, Duration::from_secs(2)).await);
    }

    #[tokio::test]
    async fn an_idle_tunnel_is_closed_and_a_busy_one_is_not() {
        let (listener, port) = listening().await;
        let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let (client_side, _) = listener.accept().await.unwrap();
        let server_side = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        let idle = Duration::from_secs(2);
        let running = tokio::spawn(tunnel(client_side, server_side, CLOSE_GRACE, idle));
        // One direction is enough to keep it open.
        for _ in 0..15 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            server.write_all(b"x").await.unwrap();
            client.read_exact(&mut [0; 1]).await.unwrap();
        }
        assert!(!running.is_finished());
        tokio::time::timeout(Duration::from_secs(20), running)
            .await
            .expect("the idle tunnel ends")
            .unwrap()
            .unwrap();
    }

    /// Past the limit a connection waits for its turn, it is not refused.
    #[tokio::test]
    async fn connections_past_the_limit_wait() {
        let (listener, address) = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            (listener, address)
        };
        let task = tokio::spawn(accept(listener, true, Lookups::new(), 1));
        let first = TcpStream::connect(address).await.unwrap();
        let mut second = TcpStream::connect(address).await.unwrap();
        second.write_all(&[5, 1, 0]).await.unwrap();
        let mut greeting = [0; 2];
        let early =
            tokio::time::timeout(Duration::from_millis(300), second.read_exact(&mut greeting));
        assert!(early.await.is_err(), "served past the limit");
        drop(first);
        tokio::time::timeout(Duration::from_secs(2), second.read_exact(&mut greeting))
            .await
            .expect("served once there is room")
            .unwrap();
        task.abort();
    }

    fn addresses(list: &[&str]) -> Vec<SocketAddr> {
        list.iter().map(|a| a.parse().unwrap()).collect()
    }

    #[test]
    fn address_families_take_turns() {
        assert_eq!(
            in_turn(addresses(&[
                "[2001:db8::1]:1",
                "[2001:db8::2]:1",
                "[2001:db8::3]:1",
                "192.0.2.1:1"
            ])),
            addresses(&[
                "[2001:db8::1]:1",
                "192.0.2.1:1",
                "[2001:db8::2]:1",
                "[2001:db8::3]:1"
            ])
        );
        assert_eq!(in_turn(Vec::new()), Vec::new());
        assert_eq!(
            in_turn(vec!["192.0.2.1:1".parse().unwrap(); 100]).len(),
            MAX_ADDRESSES
        );
    }

    /// An IPv6 address whose packets are lost, next to a working IPv4 one.
    #[tokio::test]
    async fn a_silent_address_does_not_hold_back_the_next_one() {
        let started = Instant::now();
        let reached = connect_first(
            addresses(&["[2001:db8::1]:1", "192.0.2.1:1"]),
            |address| async move {
                if address.is_ipv6() {
                    std::future::pending::<()>().await;
                }
                Ok(address)
            },
        )
        .await;
        assert_eq!(reached, Some("192.0.2.1:1".parse().unwrap()));
        assert!(started.elapsed() < CONNECT_TIMEOUT / 2);
    }

    /// Addresses that never answer: a few are waited for, not all of them,
    /// and one that answers is still reached after them.
    #[tokio::test]
    async fn few_silent_addresses_are_tried_together() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        struct Attempt<'a>(&'a AtomicUsize);
        impl Drop for Attempt<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, SeqCst);
            }
        }

        let (running, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let mut list = addresses(&["192.0.2.1:1"; 8]);
        let answering = "192.0.2.2:1".parse().unwrap();
        list.push(answering);
        let reached = connect_first(list, |address| {
            let (running, most) = (&running, &most);
            async move {
                most.fetch_max(running.fetch_add(1, SeqCst) + 1, SeqCst);
                let _attempt = Attempt(running);
                if address != answering {
                    std::future::pending::<()>().await;
                }
                Ok(address)
            }
        })
        .await;
        assert_eq!(reached, Some(answering));
        assert_eq!(most.load(SeqCst), MAX_ATTEMPTS);
        assert_eq!(running.load(SeqCst), 0);
    }

    /// The lookups of `renders` renders in a process with `process` places.
    fn lookups(renders: usize, process: usize, timeout: Duration) -> Vec<Lookups> {
        let process = Arc::new(Semaphore::new(process));
        (0..renders)
            .map(|_| Lookups {
                process: process.clone(),
                timeout,
                ..Lookups::new()
            })
            .collect()
    }

    /// A name server that never answers: the callers are told in time, and
    /// the threads left waiting for it stay within the limits, of the render
    /// and of the process.
    #[tokio::test]
    async fn abandoned_lookups_keep_their_places() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        const PROCESS: usize = MAX_RENDER_LOOKUPS + 4;
        let renders = lookups(3, PROCESS, Duration::from_millis(300));
        let started = Arc::new(AtomicUsize::new(0));
        // Dropping the sender is the name server's answer.
        let (answer, silent) = std::sync::mpsc::channel::<()>();
        let silent = Arc::new(Mutex::new(silent));
        let ask = |render: &Lookups| {
            let (render, started, silent) = (render.clone(), started.clone(), silent.clone());
            async move {
                render
                    .run(move || {
                        started.fetch_add(1, SeqCst);
                        let _ = silent.lock().recv();
                        Ok(())
                    })
                    .await
            }
        };
        let flood = |render| futures::future::join_all((0..60).map(|_| ask(render)));

        for result in flood(&renders[0]).await {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        }
        assert_eq!(started.load(SeqCst), MAX_RENDER_LOOKUPS);
        // Another render still has places...
        renders[1].run(|| Ok(())).await.unwrap();
        // ... until the process has none.
        flood(&renders[1]).await;
        assert_eq!(started.load(SeqCst), PROCESS);
        assert!(renders[2].run(|| Ok(())).await.is_err());

        // The places come back with the answers.
        drop(answer);
        let patient = Lookups {
            timeout: Duration::from_secs(10),
            ..renders[0].clone()
        };
        patient.run(|| Ok(())).await.unwrap();
    }

    /// Names that never answer hold every place: a page to render is still
    /// resolved, by its own render, and only it.
    #[tokio::test]
    async fn a_target_is_resolved_whatever_other_pages_wait_for() {
        let render = Lookups {
            process: Arc::new(Semaphore::new(0)),
            render: Arc::new(Semaphore::new(0)),
            timeout: Duration::from_millis(300),
            ..Lookups::of("http://LOCALHOST:8080/a")
        };
        let answer = Lookups {
            timeout: Duration::from_secs(10),
            ..render.clone()
        };
        assert!(answer.resolve("localhost", 8080).await.is_ok());
        assert!(render.resolve("other.localhost", 80).await.is_err());
    }

    /// The proxy and the request guard of a render share its places.
    #[tokio::test]
    async fn the_proxy_uses_its_renders_lookups() {
        let (port, _) = internal_server().await;
        let render = lookups(1, 1, Duration::from_millis(300)).remove(0);
        let place = render.process.clone().acquire_owned().await.unwrap();
        let proxy = EgressProxy::start(true, render).await.unwrap();
        assert_eq!(
            connect(&proxy, &name("localhost"), port).await.0,
            NOT_ALLOWED
        );
        drop(place);
        assert_eq!(connect(&proxy, &name("localhost"), port).await.0, SUCCEEDED);
    }

    /// Silent IPv6 addresses do not take the place of a slow IPv4 one.
    #[tokio::test]
    async fn a_slow_address_wins_over_many_silent_ones() {
        let list = in_turn(addresses(&[
            "[2001:db8::1]:1",
            "[2001:db8::2]:1",
            "[2001:db8::3]:1",
            "[2001:db8::4]:1",
            "192.0.2.1:1",
        ]));
        for delay in [900, 1500] {
            let reached = connect_first(list.clone(), |address| async move {
                if address.is_ipv6() {
                    std::future::pending::<()>().await;
                }
                tokio::time::sleep(Duration::from_millis(delay)).await;
                Ok(address)
            })
            .await;
            assert_eq!(reached, Some("192.0.2.1:1".parse().unwrap()), "{delay} ms");
        }
    }

    /// A slow address is not given up when the next one is tried.
    #[tokio::test]
    async fn a_slow_address_can_still_win() {
        let reached = connect_first(
            addresses(&["192.0.2.1:1", "192.0.2.2:1"]),
            |address| async move {
                if address.ip() == IpAddr::from([192, 0, 2, 2]) {
                    return Err(io::Error::from(io::ErrorKind::ConnectionRefused));
                }
                tokio::time::sleep(NEXT_ADDRESS_DELAY * 2).await;
                Ok(address)
            },
        )
        .await;
        assert_eq!(reached, Some("192.0.2.1:1".parse().unwrap()));
    }

    #[tokio::test]
    async fn failed_addresses_are_not_waited_for() {
        let started = Instant::now();
        let reached: Option<()> = connect_first(addresses(&["192.0.2.1:1"; 40]), |_| async {
            Err(io::Error::from(io::ErrorKind::ConnectionRefused))
        })
        .await;
        assert_eq!(reached, None);
        assert!(started.elapsed() < NEXT_ADDRESS_DELAY * 20);
    }
}
