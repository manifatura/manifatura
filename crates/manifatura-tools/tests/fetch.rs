use std::sync::{Arc, Mutex};

use manifatura_actions::{Action, Actions, Authorization, Authorize, MemoryJournal};
use manifatura_core::*;
use manifatura_testing::ScriptedProvider;
use manifatura_tools::fetch::{FetchLimits, OtherHost, PrivateHosts, WebFetch};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A server on 127.0.0.1 answering a few paths; its port.
async fn serve() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = vec![0; 8192];
                let mut read = 0;
                while !buf[..read].windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf[read..]).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => read += n,
                    }
                }
                let request = String::from_utf8_lossy(&buf[..read]).into_owned();
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let (status, kind, extra, body) = route(&path, port);
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n{extra}\
                     Connection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            });
        }
    });
    port
}

fn route(path: &str, port: u16) -> (&'static str, &'static str, String, Vec<u8>) {
    let ok = "200 OK";
    match path {
        "/page" => (
            ok,
            "text/html; charset=utf-8",
            String::new(),
            b"<html><head><title>t</title><script>x()</script></head><body><h1>Hello</h1>\
              <p>A <a href=\"/x\">link</a>.</p></body></html>"
                .to_vec(),
        ),
        "/md" => (
            ok,
            "text/markdown",
            String::new(),
            b"# Already *markdown*".to_vec(),
        ),
        "/json" => (
            ok,
            "application/json",
            String::new(),
            br#"{"a":1}"#.to_vec(),
        ),
        "/bin" => (
            ok,
            "image/png",
            String::new(),
            vec![0x89, b'P', b'N', b'G', 0, 0, 1],
        ),
        "/long" => (
            ok,
            "text/plain",
            String::new(),
            "y".repeat(60_000).into_bytes(),
        ),
        "/same" => (
            "302 Found",
            "text/plain",
            "Location: /page\r\n".into(),
            vec![],
        ),
        "/other" => (
            "302 Found",
            "text/plain",
            format!("Location: http://localhost:{port}/page\r\n"),
            vec![],
        ),
        "/loop" => (
            "302 Found",
            "text/plain",
            "Location: /loop\r\n".into(),
            vec![],
        ),
        _ => (
            "404 Not Found",
            "text/plain",
            String::new(),
            b"no such page".to_vec(),
        ),
    }
}

fn fetch(other_host: OtherHost, private_hosts: PrivateHosts) -> WebFetch {
    WebFetch {
        other_host,
        private_hosts,
        user_agent: "test".into(),
        limits: FetchLimits {
            redirects: 10,
            url_chars: 2000,
            page_bytes: 10 * 1024 * 1024,
            chars: 50_000,
            connect_timeout: std::time::Duration::from_secs(15),
            read_timeout: std::time::Duration::from_secs(30),
            deadline: std::time::Duration::from_secs(120),
        },
    }
}

async fn call(fetch: &WebFetch, input: Value) -> ToolResult {
    fetch
        .tool()
        .call(input, ToolCx::detached("c"))
        .await
        .unwrap()
}

#[tokio::test]
async fn private_addresses_are_refused_unless_allowed() {
    let port = serve().await;
    let r = call(
        &fetch(OtherHost::Authorize, PrivateHosts::Refuse),
        json!({"url": format!("http://127.0.0.1:{port}/page")}),
    )
    .await;
    assert!(r.is_error);
    assert!(
        r.output.contains("local and private network addresses"),
        "{}",
        r.output
    );
}

#[tokio::test]
async fn pages_come_back_as_markdown_or_as_they_are() {
    let port = serve().await;
    let fetch = fetch(OtherHost::Authorize, PrivateHosts::Allow);
    let url = |p: &str| json!({"url": format!("http://127.0.0.1:{port}{p}")});

    let r = call(&fetch, url("/page")).await;
    assert!(!r.is_error, "{}", r.output);
    assert_eq!(
        r.output,
        format!("URL: http://127.0.0.1:{port}/page\n\n# Hello\n\nA [link](/x).")
    );
    let r = call(&fetch, url("/md")).await;
    assert!(
        r.output.ends_with("\n\n# Already *markdown*"),
        "{}",
        r.output
    );
    let r = call(&fetch, url("/json")).await;
    assert!(r.output.ends_with("\n\n{\"a\":1}"), "{}", r.output);
    let r = call(&fetch, url("/bin")).await;
    assert!(!r.is_error);
    assert!(
        r.output.contains("is image/png (7 B); only text is shown"),
        "{}",
        r.output
    );

    let r = call(&fetch, url("/missing")).await;
    assert!(r.is_error);
    assert!(
        r.output.contains("answered 404 Not Found\nno such page"),
        "{}",
        r.output
    );

    let r = call(&fetch, url("/long")).await;
    assert!(
        r.output.ends_with(
            "[10000 more characters; call web_fetch again with offset 50000 to read on]"
        ),
        "{}",
        &r.output[r.output.len() - 100..]
    );
    let r = call(
        &fetch,
        json!({"url": format!("http://127.0.0.1:{port}/long"), "offset": 50_000}),
    )
    .await;
    assert!(r.output.ends_with(&"y".repeat(10_000)));
}

#[tokio::test]
async fn redirects_within_a_host_are_followed_and_loops_end() {
    let port = serve().await;
    let fetch = fetch(OtherHost::Authorize, PrivateHosts::Allow);
    let r = call(
        &fetch,
        json!({"url": format!("http://127.0.0.1:{port}/same")}),
    )
    .await;
    assert!(
        r.output
            .starts_with(&format!("URL: http://127.0.0.1:{port}/page\n\n# Hello")),
        "{}",
        r.output
    );
    let r = call(
        &fetch,
        json!({"url": format!("http://127.0.0.1:{port}/loop")}),
    )
    .await;
    assert!(r.is_error);
    assert!(
        r.output.contains("redirected more than 10 times"),
        "{}",
        r.output
    );
}

/// The tool's results in a session where it fetched `paths` and the hooks answered
/// redirects with `answer`; and the redirects they were asked about.
async fn in_a_session(
    port: u16,
    paths: &[&str],
    answer: Authorization,
) -> (Vec<(String, bool)>, Vec<Action>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    let agent = Agent::new("x")
        .tool(fetch(OtherHost::Authorize, PrivateHosts::Allow).tool())
        .on(move |a: Authorize, _| {
            let (seen, answer) = (seen.clone(), answer.clone());
            async move {
                // The call itself is allowed; what it finds is asked about.
                if a.action.is_call() {
                    return Authorization::Allow;
                }
                seen.lock().unwrap().push(a.action);
                answer
            }
        });
    let mut p = ScriptedProvider::new();
    for path in paths {
        p = p.call(
            "web_fetch",
            json!({"url": format!("http://127.0.0.1:{port}{path}")}),
        );
    }
    let p = p.text("done");
    let s = Runtime::builder()
        .provider(p.clone())
        .runner(Actions::new().journal(MemoryJournal::new()))
        .build()
        .session(&agent, SessionId::new());
    s.prompt("go").await.unwrap().wait().await.unwrap();
    let results = s
        .history()
        .await
        .unwrap()
        .iter()
        .flat_map(|m| m.content.clone())
        .filter_map(|c| match c {
            Content::ToolResult {
                output, is_error, ..
            } => Some((output, is_error)),
            _ => None,
        })
        .collect();
    let asked = asked.lock().unwrap().clone();
    (results, asked)
}

#[tokio::test]
async fn a_redirect_to_another_host_is_asked_about_first() {
    let port = serve().await;
    let (results, asked) = in_a_session(
        port,
        &["/same", "/other"],
        Authorization::Deny("not this host".into()),
    )
    .await;
    // Within the host, nothing is asked; to `localhost`, the hooks are.
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].name, "web_fetch");
    assert_eq!(
        asked[0].input["from"],
        format!("http://127.0.0.1:{port}/other")
    );
    assert_eq!(
        asked[0].input["url"],
        format!("http://localhost:{port}/page")
    );
    assert!(!results[0].1);
    assert!(results[1].1);
    assert_eq!(
        results[1].0,
        format!(
            "http://127.0.0.1:{port}/other redirected to http://localhost:{port}/page, which \
             was refused: not this host"
        )
    );

    let (results, _) = in_a_session(port, &["/other"], Authorization::Allow).await;
    assert!(
        results[0]
            .0
            .starts_with(&format!("URL: http://localhost:{port}/page\n\n# Hello")),
        "{}",
        results[0].0
    );
}

#[tokio::test]
async fn stop_leaves_a_redirect_to_another_host_to_the_model() {
    let port = serve().await;
    let fetch = fetch(OtherHost::Stop, PrivateHosts::Allow);
    let same = call(
        &fetch,
        json!({"url": format!("http://127.0.0.1:{port}/same")}),
    )
    .await;
    assert!(!same.is_error, "{}", same.output);
    let other = call(
        &fetch,
        json!({"url": format!("http://127.0.0.1:{port}/other")}),
    )
    .await;
    assert!(other.is_error);
    assert_eq!(
        other.output,
        format!(
            "http://127.0.0.1:{port}/other redirected to http://localhost:{port}/page, on \
             another host; fetch http://localhost:{port}/page to follow it"
        )
    );
}
