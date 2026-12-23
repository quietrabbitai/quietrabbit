//! Who holds the other end of a connection to the sidecar (items.id=1075).
//!
//! Listener ownership (PROC-6) is checked when the sidecar comes up. A port
//! it later lets go of can be taken by another process before the liveness
//! tick withdraws trust, so each connection is checked on its own: the server
//! end with local `127.0.0.1:<server port>` and peer
//! `127.0.0.1:<client port>` must be held by the sidecar's process. Both ends
//! are IPv4 loopback; the caller has checked that.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use hyper_util::client::legacy::connect::{Connection, HttpInfo};
use tower_layer::Layer;
use tower_service::Service;

#[cfg(target_os = "linux")]
use super::socket_inode;
use super::Listener;

/// How often, and how far apart, a connection not yet seen in its holder is
/// looked for again: the server may not have accepted it yet.
const ATTEMPTS: u32 = 50;
const RETRY_WAIT: Duration = Duration::from_millis(10);
/// How many looks in a row must find another holder before that is final. On
/// Linux, accept() gives the socket its inode before it puts the descriptor in
/// the server's table, so for that long the sidecar's own connection looks
/// held by another. The other systems' lookups have no such gap.
const FOREIGN_LOOKS: u32 = if cfg!(target_os = "linux") { 10 } else { 1 };

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Why a new connection was dropped before anything was written to it.
#[derive(Debug, thiserror::Error)]
#[error("connection to the local AI refused: {0}")]
struct Refused(&'static str);

/// Whether `error` is a connection [`ProveSidecarConnection`] refused.
pub(crate) fn refused_connection(error: &(dyn std::error::Error + 'static)) -> bool {
    std::iter::successors(Some(error), |e| e.source()).any(|e| e.is::<Refused>())
}

/// A reqwest `connector_layer`: hands a new connection on only once its far
/// end is proven to be the trusted sidecar's (module doc).
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProveSidecarConnection;

impl<S> Layer<S> for ProveSidecarConnection {
    type Service = Proven<S>;

    fn layer(&self, inner: S) -> Proven<S> {
        Proven(inner)
    }
}

/// The connector under [`ProveSidecarConnection`].
#[derive(Debug, Clone)]
pub(crate) struct Proven<S>(S);

impl<S, R> Service<R> for Proven<S>
where
    S: Service<R>,
    S::Response: Connection + Send + 'static,
    S::Error: Into<BoxError>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<S::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        self.0.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, request: R) -> Self::Future {
        let connecting = self.0.call(request);
        Box::pin(async move {
            let connection = connecting.await.map_err(Into::into)?;
            let mut extras = http::Extensions::new();
            connection.connected().get_extras(&mut extras);
            let ends = extras
                .get::<HttpInfo>()
                .map(|info| (info.remote_addr(), info.local_addr()));
            if let Err(refused) = prove(ends).await {
                log::warn!("ollama_sidecar: {refused}; nothing was sent (items.id=1075)");
                return Err(refused.into());
            }
            Ok(connection)
        })
    }
}

/// `ends` is the connection's (server, client) addresses. Passes only when both
/// are IPv4 loopback, the server's port is the trusted sidecar's and the
/// server end is held by its process.
async fn prove(ends: Option<(SocketAddr, SocketAddr)>) -> Result<(), Refused> {
    let Some((SocketAddr::V4(server), SocketAddr::V4(client))) = ends else {
        return Err(Refused("its addresses are not known"));
    };
    let loopback = std::net::Ipv4Addr::LOCALHOST;
    if *server.ip() != loopback || *client.ip() != loopback {
        return Err(Refused("it is not on 127.0.0.1"));
    }
    wait_for_holder(|| {
        // Read again each time: trust may be withdrawn while this waits.
        let Some((port, pid)) = super::trusted_target() else {
            return Err(Refused("the sidecar is not trusted"));
        };
        if server.port() != port {
            return Err(Refused("it is not to the sidecar's port"));
        }
        Ok(connection_owner(port, client.port(), pid))
    })
    .await
}

/// Looks until the far end is seen in the sidecar's hands, which alone passes.
/// Refuses on [`FOREIGN_LOOKS`] in a row finding another holder, and after
/// [`ATTEMPTS`] looks in all.
async fn wait_for_holder(
    mut look: impl FnMut() -> Result<Listener, Refused>,
) -> Result<(), Refused> {
    let mut foreign_in_a_row = 0;
    for _ in 0..ATTEMPTS {
        match look()? {
            Listener::Child => return Ok(()),
            Listener::Foreign => foreign_in_a_row += 1,
            Listener::Unknown => foreign_in_a_row = 0,
        }
        if foreign_in_a_row == FOREIGN_LOOKS {
            return Err(Refused("another process holds the far end"));
        }
        tokio::time::sleep(RETRY_WAIT).await;
    }
    Err(Refused("the sidecar was not seen to hold the far end"))
}

/// The inode of the established socket with local `127.0.0.1:server_port` and
/// peer `127.0.0.1:client_port` in the text of `/proc/net/tcp`. 0 while the
/// server has not accepted the connection. Other systems' builds use this in
/// tests only.
#[cfg(any(target_os = "linux", test))]
fn server_end_inode(table: &str, server_port: u16, client_port: u16) -> Option<u64> {
    // The table prints each address as one native-endian word.
    let loopback = format!("{:08X}", u32::from_ne_bytes([127, 0, 0, 1]));
    let local = format!("{loopback}:{server_port:04X}");
    let peer = format!("{loopback}:{client_port:04X}");
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let established = *fields.get(3)? == "01";
        (established && *fields.get(1)? == local && *fields.get(2)? == peer)
            .then(|| fields.get(9)?.parse().ok())
            .flatten()
    })
}

/// Linux: that socket's inode must be among `pid`'s open files. `Unknown` when
/// it cannot be told yet (not accepted, or a table that could not be read).
/// `Foreign` can be momentary ([`FOREIGN_LOOKS`]).
#[cfg(target_os = "linux")]
fn connection_owner(server_port: u16, client_port: u16, pid: u32) -> Listener {
    let Ok(table) = std::fs::read_to_string("/proc/net/tcp") else {
        return Listener::Unknown;
    };
    let inode = match server_end_inode(&table, server_port, client_port) {
        Some(inode) if inode != 0 => inode,
        _ => return Listener::Unknown,
    };
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return Listener::Unknown;
    };
    let held = fds
        .filter_map(|e| std::fs::read_link(e.ok()?.path()).ok())
        .any(|target| socket_inode(&target.to_string_lossy()) == Some(inode));
    if held {
        Listener::Child
    } else {
        Listener::Foreign
    }
}

/// Windows: the connection table names the owning process.
#[cfg(windows)]
fn connection_owner(server_port: u16, client_port: u16, pid: u32) -> Listener {
    match crate::ollama_ownership::connection_pid(server_port, client_port) {
        Some(owner) if owner == pid => Listener::Child,
        Some(0) | None => Listener::Unknown,
        Some(_) => Listener::Foreign,
    }
}

#[cfg(target_os = "macos")]
use crate::ollama_mac_ports::connection_owner;

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when \
                          retrnsmt   uid  timeout inode\n";

    fn row(local: ([u8; 4], u16), peer: ([u8; 4], u16), state: &str, inode: u64) -> String {
        let end = |(ip, port): ([u8; 4], u16)| format!("{:08X}:{port:04X}", u32::from_ne_bytes(ip));
        format!(
            "   0: {} {} {state} 00000000:00000000 00:00000000 00000000  1000        0 {inode} 1\n",
            end(local),
            end(peer)
        )
    }

    #[test]
    fn only_the_server_end_of_this_very_connection_is_found() {
        const LO: [u8; 4] = [127, 0, 0, 1];
        let server = (LO, 21434);
        let client = (LO, 50000);
        let found =
            |rows: &[String]| server_end_inode(&format!("{HEADER}{}", rows.concat()), 21434, 50000);
        assert_eq!(found(&[row(server, client, "01", 7)]), Some(7));
        // Not yet accepted.
        assert_eq!(found(&[row(server, client, "01", 0)]), Some(0));
        for other in [
            // The client's own end.
            row(client, server, "01", 7),
            // Another connection to the same listener, and the listener.
            row(server, (LO, 50001), "01", 7),
            row(server, ([0, 0, 0, 0], 0), "0A", 7),
            // Half closed.
            row(server, client, "05", 7),
            // The right ports on another address.
            row(([127, 0, 0, 2], 21434), client, "01", 7),
            row(server, ([127, 0, 0, 2], 50000), "01", 7),
        ] {
            assert_eq!(found(std::slice::from_ref(&other)), None, "{other}");
        }
    }

    // -- the check on real connections ----------------------------------------

    #[cfg(unix)]
    use std::io::{BufRead, BufReader};
    use std::io::{Read, Write};
    #[cfg(unix)]
    use std::net::Ipv4Addr;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::super::{force_port_for_test, force_sidecar_pid_for_test, force_trust_for_test};
    use crate::conductor::failure::ConductorError;
    use crate::providers::ollama_client::{OllamaClient, OllamaModelError};

    /// Trust and the port override, both cleared on drop.
    struct Trust;

    impl Trust {
        fn on(port: u16, pid: u32) -> Self {
            force_port_for_test(Some(port));
            force_sidecar_pid_for_test(pid);
            Trust
        }
    }

    impl Drop for Trust {
        fn drop(&mut self) {
            force_trust_for_test(false);
            force_port_for_test(None);
        }
    }

    /// A live process that holds none of this test's sockets.
    struct Bystander(std::process::Child);

    impl Bystander {
        fn start() -> Self {
            #[cfg(unix)]
            let mut command = std::process::Command::new("sleep");
            #[cfg(unix)]
            command.arg("60");
            #[cfg(windows)]
            let mut command = std::process::Command::new("ping");
            #[cfg(windows)]
            command.args(["-n", "60", "127.0.0.1"]);
            command.stdout(std::process::Stdio::null());
            Bystander(command.spawn().unwrap())
        }
    }

    impl Drop for Bystander {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    const ANSWER: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}";

    /// A listener in this process. Each connection is accepted after `wait`,
    /// answered once it has sent something, then read to its end while staying
    /// open for another request.
    struct Mock {
        port: u16,
        connections: Arc<AtomicUsize>,
        bytes: Arc<AtomicUsize>,
    }

    impl Mock {
        fn start(wait: Duration) -> Self {
            Self::on(TcpListener::bind("127.0.0.1:0").unwrap(), wait)
        }

        fn on(listener: TcpListener, wait: Duration) -> Self {
            let port = listener.local_addr().unwrap().port();
            let connections = Arc::new(AtomicUsize::new(0));
            let bytes = Arc::new(AtomicUsize::new(0));
            let (accepted, read) = (connections.clone(), bytes.clone());
            std::thread::spawn(move || loop {
                std::thread::sleep(wait);
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                accepted.fetch_add(1, Ordering::SeqCst);
                let read = read.clone();
                std::thread::spawn(move || {
                    let mut buffer = [0; 4096];
                    while let Ok(n @ 1..) = stream.read(&mut buffer) {
                        read.fetch_add(n, Ordering::SeqCst);
                        let _ = stream.write_all(ANSWER);
                    }
                });
            });
            Mock {
                port,
                connections,
                bytes,
            }
        }

        fn url(&self) -> String {
            format!("http://127.0.0.1:{}/api/generate", self.port)
        }

        /// The bytes received, once a connection the client dropped has had
        /// time to deliver anything it carried.
        async fn received(&self) -> usize {
            tokio::time::sleep(Duration::from_millis(200)).await;
            self.bytes.load(Ordering::SeqCst)
        }
    }

    async fn post(client: &reqwest::Client, url: &str) -> Result<(), reqwest::Error> {
        client
            .post(url)
            // So that a check that stopped refusing fails a test, not hangs it.
            .timeout(Duration::from_secs(5))
            .body("a private prompt")
            .send()
            .await?
            .bytes()
            .await
            .map(|_| ())
    }

    /// [`wait_for_holder`] over `seen`, its last entry repeating, and how many
    /// looks it made.
    async fn settle(seen: &[Listener]) -> (Result<(), &'static str>, usize) {
        let mut looks = 0;
        let result = wait_for_holder(|| {
            looks += 1;
            Ok(seen[(looks - 1).min(seen.len() - 1)])
        })
        .await;
        (result.map_err(|refused| refused.0), looks)
    }

    const ANOTHER_HOLDS: &str = "another process holds the far end";

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn not_held_and_then_held_passes() {
        use Listener::{Child, Foreign, Unknown};
        assert_eq!(settle(&[Foreign, Child]).await, (Ok(()), 2));
        let mut seen = vec![Foreign; FOREIGN_LOOKS as usize - 1];
        seen.push(Child);
        assert_eq!(settle(&seen).await, (Ok(()), seen.len()));
        // Only looks in a row count.
        seen.pop();
        seen.push(Unknown);
        seen.extend_from_within(..);
        seen.push(Child);
        assert_eq!(settle(&seen).await, (Ok(()), seen.len()));
    }

    #[tokio::test]
    async fn a_steady_other_holder_is_refused_without_using_every_attempt() {
        let looks = FOREIGN_LOOKS as usize;
        assert!(looks < ATTEMPTS as usize);
        assert_eq!(
            settle(&[Listener::Foreign]).await,
            (Err(ANOTHER_HOLDS), looks)
        );
    }

    #[tokio::test]
    async fn a_holder_that_never_settles_is_refused_at_the_total_limit() {
        let mut seen = [Listener::Foreign, Listener::Unknown].repeat(ATTEMPTS as usize);
        // Past the limit, so it must never be reached.
        seen.push(Listener::Child);
        let (result, looks) = settle(&seen).await;
        if cfg!(target_os = "linux") {
            assert!(result.is_err());
            assert_eq!(looks, ATTEMPTS as usize);
        } else {
            assert_eq!((result, looks), (Err(ANOTHER_HOLDS), 1));
        }
    }

    /// Each of the three clients: nothing reaches a listener that is not the
    /// sidecar's, and the same request goes through to one that is.
    #[tokio::test]
    async fn each_client_sends_nothing_to_a_listener_that_is_not_the_sidecar() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let bystander = Bystander::start();
        let ollama = OllamaClient::new();
        for (name, client) in ollama.http_clients() {
            let mock = Mock::start(Duration::ZERO);
            let _trust = Trust::on(mock.port, bystander.0.id());
            let asked = std::time::Instant::now();
            let error = post(client, &mock.url()).await.expect_err(name);
            assert!(refused_connection(&error), "{name}: {error:?}");
            assert!(asked.elapsed() < Duration::from_secs(3), "{name}");
            assert_eq!(mock.received().await, 0, "{name}");

            force_sidecar_pid_for_test(std::process::id());
            post(client, &mock.url()).await.expect(name);
            assert!(mock.received().await > 0, "{name}");
        }
    }

    #[tokio::test]
    async fn a_port_that_is_not_the_trusted_one_and_withdrawn_trust_are_refused() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let mock = Mock::start(Duration::ZERO);
        let ollama = OllamaClient::new();
        let [(_, client), ..] = ollama.http_clients();
        let _trust = Trust::on(mock.port ^ 1, std::process::id());
        let error = post(client, &mock.url()).await.unwrap_err();
        assert!(refused_connection(&error), "{error:?}");

        force_port_for_test(Some(mock.port));
        force_trust_for_test(false);
        let error = post(client, &mock.url()).await.unwrap_err();
        assert!(refused_connection(&error), "{error:?}");
        assert_eq!(mock.received().await, 0);
    }

    /// The lookup is made on the trusted port, so a connection to another one
    /// must be refused even when the sidecar holds one with the same client
    /// port.
    #[tokio::test]
    async fn a_connection_to_another_port_does_not_borrow_the_sidecars() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let mock = Mock::start(Duration::ZERO);
        let _trust = Trust::on(mock.port, std::process::id());
        let stream = std::net::TcpStream::connect(("127.0.0.1", mock.port)).unwrap();
        let client = stream.local_addr().unwrap();
        let server = stream.peer_addr().unwrap();
        assert!(prove(Some((server, client))).await.is_ok());
        let mut elsewhere = server;
        elsewhere.set_port(mock.port ^ 1);
        assert!(prove(Some((elsewhere, client))).await.is_err());
    }

    #[tokio::test]
    async fn no_address_information_is_refused() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        assert!(prove(None).await.is_err());
        let six: SocketAddr = "[::1]:21434".parse().unwrap();
        assert!(prove(Some((six, six))).await.is_err());
    }

    #[tokio::test]
    async fn two_requests_never_share_a_connection() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let ollama = OllamaClient::new();
        for (name, client) in ollama.http_clients() {
            let mock = Mock::start(Duration::ZERO);
            let _trust = Trust::on(mock.port, std::process::id());
            post(client, &mock.url()).await.expect(name);
            post(client, &mock.url()).await.expect(name);
            assert_eq!(mock.connections.load(Ordering::SeqCst), 2, "{name}");
        }
    }

    /// Linux shows an unaccepted connection with no inode, macOS in no
    /// process, so the check has to wait for the accept.
    #[tokio::test]
    async fn a_server_slow_to_accept_still_passes_and_one_that_never_does_is_refused() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let ollama = OllamaClient::new();
        let [(_, client), ..] = ollama.http_clients();
        {
            let mock = Mock::start(Duration::from_millis(100));
            let _trust = Trust::on(mock.port, std::process::id());
            post(client, &mock.url()).await.unwrap();
        }
        // Windows names an owner before the accept, so this half is unix.
        #[cfg(unix)]
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let _trust = Trust::on(port, std::process::id());
            let url = format!("http://127.0.0.1:{port}/api/generate");
            let error = post(client, &url).await.unwrap_err();
            assert!(refused_connection(&error), "{error:?}");
            let (mut stream, _) = listener.accept().unwrap();
            let mut got = Vec::new();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream.read_to_end(&mut got).unwrap();
            assert_eq!(got, b"");
        }
    }

    /// Holds a port, then answers every connection, as the sidecar does.
    #[cfg(unix)]
    const SIDECAR: &str = r#"
import socket
s = socket.socket()
# As Go's listener does; without it the port cannot be bound again at once.
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", 0))
s.listen()
print(s.getsockname()[1], flush=True)
while True:
    c, _ = s.accept()
    if c.recv(4096):
        c.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
    c.close()
"#;

    /// The case the item is about: the sidecar dies, no tick has run, and
    /// another listener takes its port.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_port_taken_after_the_sidecar_died_is_sent_nothing() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let mut child = std::process::Command::new("python3")
            .args(["-c", SIDECAR])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("python3 is needed by this test");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let mut sidecar = Bystander(child);
        let port: u16 = line.trim().parse().unwrap();
        let _trust = Trust::on(port, sidecar.0.id());
        let url = format!("http://127.0.0.1:{port}/api/generate");
        let ollama = OllamaClient::new();
        for (name, client) in ollama.http_clients() {
            post(client, &url).await.expect(name);
        }

        sidecar.0.kill().unwrap();
        sidecar.0.wait().unwrap();
        // std sets SO_REUSEADDR on unix, so the port binds at once.
        let taker = Mock::on(
            TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap(),
            Duration::ZERO,
        );
        assert!(super::super::is_trusted(), "no tick has run");
        for (name, client) in ollama.http_clients() {
            let error = post(client, &url).await.expect_err(name);
            assert!(refused_connection(&error), "{name}: {error:?}");
        }
        assert_eq!(taker.received().await, 0);
    }

    /// The refusal reaches a person as the errors already shown when the local
    /// model is unavailable.
    #[tokio::test]
    async fn a_refusal_is_the_existing_unavailable_error() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let bystander = Bystander::start();
        let mock = Mock::start(Duration::ZERO);
        let _trust = Trust::on(mock.port, bystander.0.id());
        let ollama = OllamaClient::new();
        let tag = crate::providers::curated_models::CURATED_LOCAL_MODEL_TAGS[0];
        let messages = [crate::providers::types::ChatMessage {
            role: crate::providers::types::ChatRole::User,
            content: "a private prompt".to_owned(),
        }];

        let chat = ollama.chat(&messages, tag, "chat", None).await;
        match chat {
            Err(ConductorError::OllamaUnavailable { plain_language }) => assert_eq!(
                plain_language,
                "The local AI isn't responding. Please try again."
            ),
            other => panic!("chat: {other:?}"),
        }
        let pull = ollama.pull_model(tag).await;
        assert!(matches!(pull, Err(OllamaModelError::SidecarUntrusted)));
        let delete = ollama.delete_model(tag).await;
        assert!(matches!(delete, Err(OllamaModelError::SidecarUntrusted)));
        assert_eq!(mock.received().await, 0);
    }
}
