//! Dropping a provider's stream ends its request, wherever the request is, so a server stops
//! writing a reply nobody reads.
#![cfg(all(
    feature = "openai",
    feature = "responses",
    feature = "anthropic",
    feature = "vertex"
))]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use manifatura_core::{Abort, Message, ModelRequest, Provider, StreamEvent};
use manifatura_providers::responses::{BearerFuture, Credentials, Responses};
use manifatura_providers::{Anthropic, OpenAi, Vertex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const SOON: Duration = Duration::from_secs(5);

/// A server that answers its one request with `head`, then says nothing more. Gives its address,
/// a signal once the request is in and `head` is out, and one once the client hangs up.
async fn stalls_after(head: String) -> (String, oneshot::Receiver<()>, oneshot::Receiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (answered, answered_rx) = oneshot::channel();
    let (gone, gone_rx) = oneshot::channel();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buf = [0; 8192];
        while !request.ends_with(b"}") {
            let n = sock.read(&mut buf).await.unwrap();
            request.extend_from_slice(&buf[..n]);
        }
        sock.write_all(head.as_bytes()).await.unwrap();
        let _ = answered.send(());
        // The end of the connection, or an error if it was reset.
        while sock.read(&mut buf).await.is_ok_and(|n| n > 0) {}
        let _ = gone.send(());
    });
    (url, answered_rx, gone_rx)
}

fn response(status: u16, chunk: &str) -> String {
    format!(
        "HTTP/1.1 {status} X\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{chunk}\r\n",
        chunk.len()
    )
}

fn request() -> ModelRequest {
    let mut req = ModelRequest::new("m", vec![Message::user("hi")]);
    req.max_tokens = Some(10);
    req
}

/// Each provider at `url`, with an event that gives it the text "Hi".
fn providers(url: &str) -> Vec<(&'static str, Box<dyn Provider>, &'static str)> {
    vec![
        (
            "openai",
            Box::new(OpenAi::new("k").base_url(url)),
            r#"{"choices":[{"index":0,"delta":{"content":"Hi"}}]}"#,
        ),
        (
            "responses",
            Box::new(Responses::new(url)),
            r#"{"type":"response.output_text.delta","delta":"Hi"}"#,
        ),
        (
            "anthropic",
            Box::new(Anthropic::new("k").base_url(url)),
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}"#,
        ),
        (
            "vertex",
            Box::new(Vertex::key("k").base_url(url)),
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"Hi"}]}}]}"#,
        ),
    ]
}

/// Drops provider `i`'s stream once the server has sent `head`, after reading its first text
/// when `text` is set, and waits for the server to see the connection end.
async fn drops(i: usize, head: impl Fn(&str) -> String, text: bool) {
    let (name, _, event) = providers("http://x").remove(i);
    let start = r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#;
    let events = match name {
        "anthropic" => format!("{start}\n\ndata: {event}\n\n"),
        _ => format!("data: {event}\n\n"),
    };
    let (url, answered, gone) = stalls_after(head(&events)).await;
    let (_, provider, _) = providers(&url).remove(i);
    // Held to the end, as a turn holds it: nothing but the drop ends the request.
    let abort = Abort::new();
    let mut stream = provider.stream(request(), abort.clone());
    if text {
        loop {
            match stream.next().await {
                Some(StreamEvent::TextDelta(t)) if t == "Hi" => break,
                Some(StreamEvent::Done(r)) => panic!("{name} ended early: {:?}", r.stop),
                None => panic!("{name} ended"),
                _ => {}
            }
        }
    }
    tokio::time::timeout(SOON, answered)
        .await
        .unwrap_or_else(|_| panic!("{name} sent no request"))
        .unwrap();
    // The client is waiting for more by now.
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(stream);
    tokio::time::timeout(SOON, gone)
        .await
        .unwrap_or_else(|_| panic!("{name} still holds its request"))
        .unwrap();
    assert!(!abort.is_aborted(), "the turn's signal is not the stream's");
}

#[tokio::test]
async fn while_waiting_for_the_response() {
    for i in 0..4 {
        drops(i, |_| String::new(), false).await;
    }
}

#[tokio::test]
async fn while_the_reply_is_being_written() {
    for i in 0..4 {
        drops(i, |events| response(200, events), true).await;
    }
}

#[tokio::test]
async fn while_an_error_is_being_read() {
    for i in 0..4 {
        drops(i, |_| response(500, "half an err"), false).await;
    }
}

/// A sign-in that takes a while to refresh, and counts the refreshes it finished.
struct Refreshing(Arc<AtomicUsize>);

impl Credentials for Refreshing {
    fn bearer(&self, _refused: bool) -> BearerFuture<'_> {
        Box::pin(async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok("token".into())
        })
    }
}

/// A refresh may have spent its refresh token already: it has to get to save the new one.
#[tokio::test]
async fn a_token_refresh_is_finished_and_no_request_follows() {
    let finished = Arc::new(AtomicUsize::new(0));
    let (url, mut answered, _gone) = stalls_after(String::new()).await;
    let provider = Responses::new(url).credentials(Refreshing(finished.clone()));
    let mut stream = provider.stream(request(), Abort::new());
    let first = tokio::time::timeout(Duration::from_millis(20), stream.next()).await;
    assert!(first.is_err());
    drop(stream);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(finished.load(Ordering::SeqCst), 1);
    assert!(answered.try_recv().is_err(), "a request was sent");
}
