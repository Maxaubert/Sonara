//! TCP JSON lines: one JSON object per line each way. The first message must
//! be `hello` with the token, else `E_AUTH` and the connection closes.
//! Replies and events share the connection; a reply has `ok`, an event has
//! `event`.
use crate::protocol::{After, Server, Session};
use crate::wire::{self, Code, Failure};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

/// Longest accepted line (bytes, newline included).
pub const MAX_LINE: usize = 1 << 20;

/// How long a new connection may wait before a successful `hello`; then it
/// gets `E_AUTH` and is closed.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the rest of a refused line is read and thrown away before the
/// connection closes: closing with unread input resets it, and the client
/// loses the reply.
const DRAIN_MAX: Duration = Duration::from_secs(2);

pub async fn serve(listener: TcpListener, server: Arc<Server>) {
    serve_with(listener, server, HELLO_TIMEOUT).await
}

pub async fn serve_with(listener: TcpListener, server: Arc<Server>, hello_timeout: Duration) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let server = server.clone();
                tokio::spawn(async move {
                    let _ = connection(stream, server, hello_timeout).await;
                });
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

enum Line {
    Text(String),
    /// Too long, or not UTF-8: answered, then the connection closes.
    Bad(Failure),
}

/// Reads lines on its own task, so a partly read line is never lost when an
/// event is written meanwhile. After a `Line::Bad` the rest is thrown away
/// until the client closes (`DRAIN_MAX` bounds it).
async fn read_lines(stream: tokio::net::tcp::OwnedReadHalf, tx: mpsc::Sender<Line>) {
    let mut reader = BufReader::new(stream);
    loop {
        let mut buf = Vec::new();
        let n = match (&mut reader)
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut buf)
            .await
        {
            Ok(n) => n,
            Err(_) => return,
        };
        if n == 0 {
            return;
        }
        let line = if buf.len() > MAX_LINE {
            Line::Bad(Failure::new(Code::BadRequest, "line too long"))
        } else {
            match String::from_utf8(buf) {
                Ok(s) => Line::Text(s),
                Err(_) => Line::Bad(Failure::new(Code::BadRequest, "not UTF-8")),
            }
        };
        let bad = matches!(line, Line::Bad(_));
        if tx.send(line).await.is_err() {
            return;
        }
        if bad {
            let _ = tokio::io::copy(&mut reader, &mut tokio::io::sink()).await;
            return;
        }
    }
}

async fn send(w: &mut tokio::net::tcp::OwnedWriteHalf, v: &str) -> std::io::Result<()> {
    let mut line = String::with_capacity(v.len() + 1);
    line.push_str(v);
    line.push('\n');
    w.write_all(line.as_bytes()).await
}

async fn connection(
    stream: TcpStream,
    server: Arc<Server>,
    hello_timeout: Duration,
) -> std::io::Result<()> {
    let _ = stream.set_nodelay(true);
    let (rd, mut wr) = stream.into_split();
    let (tx, mut lines) = mpsc::channel(16);
    let mut reader_task = tokio::spawn(read_lines(rd, tx));
    let mut refused = false;
    let mut session = Session::tcp();
    let mut events: Option<mpsc::Receiver<crate::events::WireEvent>> = None;
    let mut client = None;
    // Keeps the `system` extension armed while this connection lives.
    let mut system_hold = None;
    let hello_deadline = tokio::time::sleep(hello_timeout);
    tokio::pin!(hello_deadline);
    let result = loop {
        let next_event = async {
            match events.as_mut() {
                Some(rx) => rx.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            line = lines.recv() => {
                let text = match line {
                    None => break Ok(()),
                    Some(Line::Bad(mut f)) => {
                        // Before hello, garbage is an authentication failure.
                        if !session.authed {
                            f.code = Code::Auth;
                        }
                        let _ = send(&mut wr, &wire::error_reply(None, &f).to_string()).await;
                        refused = true;
                        break Ok(());
                    }
                    Some(Line::Text(t)) => t,
                };
                if text.trim().is_empty() {
                    continue;
                }
                // Only a client with the token keeps the runtime from its idle
                // exit, as over HTTP; a good hello counts through `client`.
                if session.authed {
                    server.lifetime().touch();
                }
                let request: Value = match serde_json::from_str(&text) {
                    Ok(v) => v,
                    Err(e) if session.authed => {
                        let f = Failure::new(Code::BadRequest, format!("invalid JSON: {e}"));
                        if let Err(e) = send(&mut wr, &wire::error_reply(None, &f).to_string()).await {
                            break Err(e);
                        }
                        continue;
                    }
                    // Before hello, garbage is an authentication failure.
                    Err(_) => Value::Null,
                };
                let srv = server.clone();
                let s = session;
                let (outcome, s) = match tokio::task::spawn_blocking(move || {
                    let mut s = s;
                    let o = srv.handle(&mut s, &request);
                    (o, s)
                })
                .await
                {
                    Ok(r) => r,
                    Err(_) => break Ok(()),
                };
                session = s;
                if session.authed && client.is_none() {
                    client = Some(server.lifetime().client());
                }
                if session.system && system_hold.is_none() {
                    let srv = server.clone();
                    system_hold = tokio::task::spawn_blocking(move || srv.hold_system())
                        .await
                        .ok()
                        .flatten();
                }
                if let Err(e) = send(&mut wr, &outcome.reply.to_string()).await {
                    break Err(e);
                }
                match outcome.after {
                    After::Nothing => {}
                    After::Close => break Ok(()),
                    After::Subscribe(rx) => events = Some(rx),
                    After::Exit => {
                        let _ = wr.flush().await;
                        server.exit_for_takeover();
                        break Ok(());
                    }
                }
            }
            _ = &mut hello_deadline, if !session.authed => {
                let f = Failure::new(Code::Auth, "no hello with the token in time");
                let _ = send(&mut wr, &wire::error_reply(None, &f).to_string()).await;
                break Ok(());
            }
            ev = next_event => {
                match ev {
                    Some(ev) => {
                        if let Err(e) = send(&mut wr, &ev.json).await {
                            break Err(e);
                        }
                    }
                    // A viewer that did not read in time is gone: closing
                    // tells it to attach again.
                    None if session.relay.is_some() => break Ok(()),
                    None => events = None,
                }
            }
        }
    };
    if !refused {
        reader_task.abort();
    }
    let _ = wr.shutdown().await;
    if let Some(id) = session.relay {
        // The sessions it read are read here again.
        let srv = server.clone();
        let _ = tokio::task::spawn_blocking(move || srv.relay_end(id)).await;
    }
    if let Some(hold) = system_hold {
        // The last client that needed `system` left: other apps are
        // restored and the hotkeys released (joins their threads).
        let _ = tokio::task::spawn_blocking(move || drop(hold)).await;
    }
    drop(client);
    if refused {
        let _ = tokio::time::timeout(DRAIN_MAX, &mut reader_task).await;
        reader_task.abort();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifetime::Lifetime;
    use sonara_audio::TestOutput;
    use sonara_engine::fake::FakeEngine;
    use sonara_reader::{Config, ReaderHandle, Registry};
    use std::time::Duration;

    fn server() -> Arc<Server> {
        server_with(Lifetime::new(Duration::from_secs(30), false))
    }

    fn server_with(life: Arc<Lifetime>) -> Arc<Server> {
        let registry = Registry::default();
        registry.register(Arc::new(FakeEngine::new())).unwrap();
        let (out, rx) = TestOutput::new();
        let reader =
            ReaderHandle::new(Config::new(registry).with_output(Box::new(out), rx)).unwrap();
        Arc::new(Server::new(reader, "secret".into(), life))
    }

    #[tokio::test]
    async fn a_connection_without_hello_is_closed_with_e_auth() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve_with(listener, server(), Duration::from_millis(200)));
        let stream = TcpStream::connect(addr).await.unwrap();
        let mut lines = BufReader::new(stream);
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), lines.read_line(&mut line))
            .await
            .expect("the silent connection was not closed")
            .unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["error"]["code"], "E_AUTH");
        line.clear();
        let n = tokio::time::timeout(Duration::from_secs(5), lines.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(n, 0, "the connection closes after E_AUTH");
    }

    /// A connection to a fresh server, after `hello` when `authed`.
    async fn connect(server: Arc<Server>, authed: bool) -> BufReader<TcpStream> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, server));
        let mut c = BufReader::new(TcpStream::connect(addr).await.unwrap());
        if authed {
            let r = request(&mut c, b"{\"type\":\"hello\",\"token\":\"secret\"}\n").await;
            assert_eq!(r["ok"], true, "{r}");
        }
        c
    }

    async fn read(c: &mut BufReader<TcpStream>) -> String {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(10), c.read_line(&mut line))
            .await
            .expect("no reply")
            .unwrap();
        line
    }

    async fn request(c: &mut BufReader<TcpStream>, line: &[u8]) -> Value {
        c.get_mut().write_all(line).await.unwrap();
        serde_json::from_str(&read(c).await).unwrap()
    }

    /// `get volume` as a line of `len` bytes, newline included.
    fn padded(len: usize) -> Vec<u8> {
        let mut line = b"{\"type\":\"get\",\"key\":\"volume\"}".to_vec();
        line.resize(len - 1, b' ');
        line.push(b'\n');
        line
    }

    #[tokio::test]
    async fn a_line_too_long_or_not_utf8_is_e_auth_before_hello_and_e_bad_request_after() {
        for (authed, code) in [(false, "E_AUTH"), (true, "E_BAD_REQUEST")] {
            for bad in [padded(MAX_LINE + 1), b"\xFF\xFE\n".to_vec()] {
                let mut c = connect(server(), authed).await;
                let r = request(&mut c, &bad).await;
                assert_eq!(r["error"]["code"], code, "authed {authed}: {r}");
                assert_eq!(read(&mut c).await, "", "the connection closes");
            }
        }
    }

    #[tokio::test]
    async fn a_line_far_over_the_limit_still_gets_its_reply() {
        // Closing with unread input resets the connection, which lost the
        // reply (and broke the client's send).
        for (authed, code) in [(false, "E_AUTH"), (true, "E_BAD_REQUEST")] {
            let mut c = connect(server(), authed).await;
            c.get_mut().write_all(&padded(4 * MAX_LINE)).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            let r: Value = serde_json::from_str(&read(&mut c).await).unwrap();
            assert_eq!(r["error"]["code"], code, "authed {authed}: {r}");
            assert_eq!(read(&mut c).await, "", "the connection closes");
        }
    }

    #[tokio::test]
    async fn a_line_of_the_longest_length_is_accepted() {
        let mut c = connect(server(), true).await;
        let r = request(&mut c, &padded(MAX_LINE)).await;
        assert_eq!(r["ok"], true, "{r}");
    }

    #[tokio::test]
    async fn a_line_without_the_token_does_not_reset_the_idle_timer() {
        let server = server_with(Lifetime::new(Duration::from_millis(100), false));
        let life = server.lifetime().clone();
        let mut c = connect(server, false).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(life.idle_expired());
        let r = request(&mut c, b"{\"type\":\"hello\",\"token\":\"stale\"}\n").await;
        assert_eq!(r["error"]["code"], "E_AUTH", "{r}");
        assert!(life.idle_expired(), "the idle timer was reset");
    }
}
