//! Connection handling for the official Slack transports.
//!
//! Some new TCP connections to Slack get no answer to their SYN. Resending on
//! the same connection does not help, but another connection (new source port,
//! usually another address) does. So connections are kept and reused, and a
//! connection that cannot be established is given up quickly and replaced.

use reqwest::{Client, ClientBuilder, RequestBuilder, Response, redirect::Policy};
use std::time::Duration;

/// Covers TCP and TLS. The HTTP connector splits it evenly between the
/// resolved addresses (four addresses: 2 s each, tried one after another).
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// Connection attempts for one request: at most 24.75 s before it fails,
/// which fits in the 60 s turn of the public collector.
pub(crate) const CONNECT_ATTEMPTS: u32 = 3;
const RETRY_PAUSE: Duration = Duration::from_millis(250);
/// Slack closed an idle connection after 186 s (measured 2026-11-28). Idle
/// connections are dropped before that, and kept past the 90 s default so a
/// collector turn can reuse the connection of the turn before it.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(150);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Slack tokens must never be sent through proxy environment variables, and
/// redirects are never followed.
pub(crate) fn client_builder(connect_timeout: Duration) -> ClientBuilder {
    Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .connect_timeout(connect_timeout)
        .pool_idle_timeout(POOL_IDLE_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
}

/// Sends a request, replacing the connection when it could not be established.
///
/// Only a connection-stage failure (DNS, TCP, TLS) is retried: nothing of the
/// request has been sent then, so Slack cannot see it twice and the single
/// rate budget reservation made by the caller still matches what Slack sees.
/// Any failure after that is returned unchanged.
pub(crate) async fn send(request: RequestBuilder) -> Result<Response, reqwest::Error> {
    for attempt in 1..CONNECT_ATTEMPTS {
        // Only a streaming body cannot be cloned; Slack requests have none.
        let Some(next) = request.try_clone() else {
            break;
        };
        match next.send().await {
            Err(error) if error.is_connect() => {
                // A fixed line: the error itself can carry the URL.
                eprintln!("slack-http: connect_retry attempt={attempt}");
                tokio::time::sleep(RETRY_PAUSE * attempt).await;
            }
            result => return result,
        }
    }
    request.send().await
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) mod test_net {
    //! Synthetic servers. An unanswered SYN is made on loopback: Linux drops
    //! new SYNs while a listener's accept queue is full.

    use std::{
        net::{SocketAddr, TcpStream as StdTcpStream},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpSocket},
    };

    #[derive(Default)]
    pub(crate) struct Seen {
        pub(crate) connections: AtomicUsize,
        pub(crate) requests: AtomicUsize,
    }

    /// A listener whose queue is already full. The returned streams hold it so.
    pub(crate) fn unanswering(address: &str) -> (TcpListener, Vec<StdTcpStream>) {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind(address.parse().unwrap()).unwrap();
        let listener = socket.listen(0).unwrap();
        let address: SocketAddr = listener.local_addr().unwrap();
        let mut held = Vec::new();
        for _ in 0..8 {
            match StdTcpStream::connect_timeout(&address, Duration::from_millis(100)) {
                Ok(stream) => held.push(stream),
                Err(error) => {
                    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
                    return (listener, held);
                }
            }
        }
        panic!("the accept queue did not fill");
    }

    /// Keep-alive HTTP/1.1. `reply` gives the body for the n-th request (from
    /// zero); `None` closes the connection without any answer.
    pub(crate) fn serve(
        listener: TcpListener,
        reply: impl Fn(usize, &str) -> Option<String> + Send + Sync + 'static,
    ) -> Arc<Seen> {
        let seen = Arc::new(Seen::default());
        let reply = Arc::new(reply);
        let counters = seen.clone();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let counters = counters.clone();
                let reply = reply.clone();
                tokio::spawn(async move {
                    let mut bytes = Vec::new();
                    let mut first = true;
                    loop {
                        let mut chunk = [0_u8; 4096];
                        let count = stream.read(&mut chunk).await.unwrap_or(0);
                        if count == 0 {
                            return;
                        }
                        bytes.extend_from_slice(&chunk[..count]);
                        if !bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                            continue;
                        }
                        // Queue fillers never send, so they are not counted.
                        if std::mem::take(&mut first) {
                            counters.connections.fetch_add(1, Ordering::SeqCst);
                        }
                        let index = counters.requests.fetch_add(1, Ordering::SeqCst);
                        let text = String::from_utf8_lossy(&bytes).into_owned();
                        bytes.clear();
                        let Some(body) = reply(index, &text) else {
                            return;
                        };
                        let output = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        if stream.write_all(output.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        seen
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{sync::atomic::Ordering, time::Instant};
    use tokio::net::TcpListener;

    const SHORT: Duration = Duration::from_millis(400);

    #[tokio::test]
    async fn an_unanswered_syn_is_cut_and_a_new_connection_succeeds() {
        let (listener, held) = test_net::unanswering("127.0.0.1:0");
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // After the first attempt has been given up, before the second.
            tokio::time::sleep(Duration::from_millis(500)).await;
            test_net::serve(listener, |_, _| Some("{}".to_owned()))
        });
        let client = client_builder(SHORT).build().unwrap();
        let started = Instant::now();
        let response = send(client.get(format!("http://{address}/")))
            .await
            .unwrap();
        let elapsed = started.elapsed();
        assert!(response.status().is_success());
        assert!(elapsed >= SHORT, "{elapsed:?}");
        // The kernel would resend the first SYN only after 1 s.
        assert!(elapsed < Duration::from_millis(980), "{elapsed:?}");
        let seen = server.await.unwrap();
        assert_eq!(seen.requests.load(Ordering::SeqCst), 1);
        drop(held);
    }

    #[tokio::test]
    async fn attempts_are_bounded_when_no_syn_is_answered() {
        let (listener, held) = test_net::unanswering("127.0.0.1:0");
        let address = listener.local_addr().unwrap();
        let client = client_builder(SHORT).build().unwrap();
        let started = Instant::now();
        let error = send(client.get(format!("http://{address}/")))
            .await
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(error.is_connect() && error.is_timeout());
        // Three attempts of 400 ms with pauses of 250 ms and 500 ms.
        assert!(elapsed >= Duration::from_millis(1_950), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
        drop((listener, held));
    }

    #[tokio::test]
    async fn another_address_is_tried_within_one_attempt() {
        let (silent, held) = test_net::unanswering("127.0.0.2:0");
        let port = silent.local_addr().unwrap().port();
        let good = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        let seen = test_net::serve(good, |_, _| Some("{}".to_owned()));
        let client = client_builder(Duration::from_millis(800))
            .resolve_to_addrs(
                "slack.invalid",
                &[
                    format!("127.0.0.2:{port}").parse().unwrap(),
                    format!("127.0.0.1:{port}").parse().unwrap(),
                ],
            )
            .build()
            .unwrap();
        let started = Instant::now();
        client
            .get(format!("http://slack.invalid:{port}/"))
            .send()
            .await
            .unwrap();
        // Half of the connect timeout goes to the silent address.
        assert!(started.elapsed() >= Duration::from_millis(400));
        assert!(started.elapsed() < Duration::from_millis(800));
        assert_eq!(seen.requests.load(Ordering::SeqCst), 1);
        drop((silent, held));
    }

    #[tokio::test]
    async fn a_request_that_reached_the_server_is_never_sent_again() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let seen = test_net::serve(listener, |_, _| None);
        let client = client_builder(SHORT).build().unwrap();
        for method in [reqwest::Method::GET, reqwest::Method::POST] {
            let error = send(client.request(method, format!("http://{address}/")))
                .await
                .unwrap_err();
            assert!(!error.is_connect());
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(seen.requests.load(Ordering::SeqCst), 2);
    }
}
