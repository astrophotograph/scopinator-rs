//! Telling an ASIAIR from any other host, against a scripted ASIAIR.
#![cfg(feature = "asiair")]

#[path = "../../scopinator-asiair/tests/common/mod.rs"]
mod common;

use std::net::SocketAddr;
use std::time::Duration;

use common::{FakeAir, Service};
use scopinator::backend::asiair::{AsiairDiscoverer, is_asiair};
use scopinator::discovery::Discoverer;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const WAIT: Duration = Duration::from_secs(2);

/// A listener that hands each connection to `serve`.
async fn server<F, Fut>(serve: F) -> SocketAddr
where
    F: Fn(tokio::net::TcpStream) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve(stream));
        }
    });
    address
}

/// Answer the first request with `reply`.
async fn answering(reply: &'static str) -> SocketAddr {
    server(move |mut stream| async move {
        let mut request = [0u8; 256];
        let _ = stream.read(&mut request).await;
        let _ = stream.write_all(reply.as_bytes()).await;
    })
    .await
}

#[tokio::test]
async fn a_mount_service_that_answers_is_an_asiair() {
    let fake = FakeAir::start().await;
    assert!(is_asiair(fake.mount_addr, WAIT).await);
    let asked = fake.received(Service::Mount);
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(asked[0]["method"], json!("test_connection"));

    // An event sent before the reply is passed over.
    let chatty = answering(
        "{\"Event\":\"PiStatus\",\"temp\":50.1}\r\n{\"id\":1,\"result\":\"server connected!\",\"code\":0}\r\n",
    )
    .await;
    assert!(is_asiair(chatty, WAIT).await);
}

#[tokio::test]
async fn a_closed_port_is_not_an_asiair() {
    // A port that was open a moment ago and is not any more.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let started = tokio::time::Instant::now();
    assert!(!is_asiair(address, WAIT).await);
    assert!(started.elapsed() < WAIT, "refused at once");
}

#[tokio::test]
async fn a_port_that_accepts_and_says_nothing_is_not_an_asiair_within_the_timeout() {
    let silent = server(|stream| async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        drop(stream);
    })
    .await;
    let wait = Duration::from_millis(300);
    let started = tokio::time::Instant::now();
    assert!(!is_asiair(silent, wait).await);
    let took = started.elapsed();
    assert!(took >= wait && took < wait * 4, "{took:?}");

    // The same from an ASIAIR that does not answer this request.
    let fake = FakeAir::start().await;
    fake.on_silence(Service::Mount, "test_connection");
    assert!(!is_asiair(fake.mount_addr, wait).await);
}

#[tokio::test]
async fn a_host_that_answers_something_else_is_not_an_asiair() {
    for reply in [
        "HTTP/1.1 400 Bad Request\r\n\r\n",
        "{\"id\":1,\"result\":\"hello\",\"code\":0}\r\n",
        "{\"id\":1,\"error\":\"method not found\",\"code\":103}\r\n",
        "SSH-2.0-OpenSSH_9.6\r\n",
        "",
    ] {
        let other = answering(reply).await;
        assert!(!is_asiair(other, WAIT).await, "{reply:?}");
    }
    // A reply with no end of line, and no end.
    let endless = server(|mut stream| async move {
        let chunk = [b'x'; 1024];
        while stream.write_all(&chunk).await.is_ok() {}
    })
    .await;
    assert!(!is_asiair(endless, WAIT).await);
}

#[tokio::test]
async fn the_discoverer_is_one_of_those_this_build_has() {
    assert_eq!(AsiairDiscoverer.kind(), "asiair");
    let kinds: Vec<&str> = scopinator::discovery::discoverers()
        .iter()
        .map(|discoverer| discoverer.kind())
        .collect();
    assert!(kinds.contains(&"asiair"), "{kinds:?}");
}
