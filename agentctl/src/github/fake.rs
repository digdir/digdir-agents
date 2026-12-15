//! A fake GitHub for tests, on a local port, so tests never reach the real one.

#![allow(clippy::expect_used)]

use std::{cell::RefCell, rc::Rc};

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// One canned answer: the status line, extra headers each ending in CRLF, and the body.
#[derive(Clone, Copy)]
pub(crate) struct Answer {
    pub(crate) status: &'static str,
    pub(crate) headers: &'static str,
    pub(crate) body: &'static str,
}

/// An answer of `200 OK` with `body`.
pub(crate) const fn ok(body: &'static str) -> Answer {
    Answer {
        status: "200 OK",
        headers: "",
        body,
    }
}

/// An answer of `200 OK` of which only `body` arrives before the connection closes.
pub(crate) const fn cut_off(body: &'static str) -> Answer {
    Answer {
        status: "200 OK",
        headers: "Content-Length: 1000\r\n",
        body,
    }
}

/// Answers every request with `answer` until the test ends, returning the base URL and every request received.
pub(crate) async fn serve(answer: Answer) -> (String, Rc<RefCell<Vec<String>>>) {
    serve_in_order(vec![answer]).await
}

/// Answers requests with `answers` in order, the last one again for every request after it, until the test ends.
/// Returns the base URL and every request received, each with its headers and body.
pub(crate) async fn serve_in_order(answers: Vec<Answer>) -> (String, Rc<RefCell<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the fake GitHub");
    let base = format!("http://{}", listener.local_addr().expect("local address"));
    let requests = Rc::new(RefCell::new(Vec::new()));
    let seen = requests.clone();
    tokio::task::spawn_local(async move {
        let mut answered = 0;
        while let Ok((mut stream, _)) = listener.accept().await {
            let request = read_request(&mut stream).await;
            seen.borrow_mut().push(request);
            let Answer { status, headers, body } = answers[answered.min(answers.len() - 1)];
            let length = if headers.contains("Content-Length") {
                String::new()
            } else {
                format!("Content-Length: {}\r\n", body.len())
            };
            answered += 1;
            let _ = stream
                .write_all(
                    format!(
                        "HTTP/1.1 {status}\r\n{headers}{length}Content-Type: application/json\r\n\
                         Connection: close\r\n\r\n{body}"
                    )
                    .as_bytes(),
                )
                .await;
        }
    });
    (base, requests)
}

/// Reads one request, its body included when it says how long that is.
async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
    let mut request = Vec::new();
    let mut chunk = [0_u8; 4_096];
    loop {
        let read = stream.read(&mut chunk).await.unwrap_or_default();
        if read == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&request);
        let Some(end) = text.find("\r\n\r\n") else {
            continue;
        };
        let length = text[..end]
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        if request.len() >= end + 4 + length {
            break;
        }
    }
    String::from_utf8_lossy(&request).into_owned()
}
