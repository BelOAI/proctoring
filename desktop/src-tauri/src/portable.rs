//! Browser return channel for a portable client without a registered URL scheme.
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    time::{Duration, Instant},
};

pub fn enabled() -> bool {
    (cfg!(target_os = "linux") && std::env::var_os("APPIMAGE").is_some())
        || (cfg!(any(target_os = "linux", target_os = "windows"))
            && std::env::current_exe()
                .ok()
                .and_then(|exe| {
                    exe.parent()
                        .map(|dir| dir.join("resources/portable").is_file())
                })
                .unwrap_or(false))
}

pub struct Callback {
    listener: TcpListener,
    address: String,
    port: u16,
}

impl Callback {
    pub fn bind() -> Result<Self, String> {
        let bind = || -> std::io::Result<Self> {
            let listener = TcpListener::bind(("127.0.0.1", 0))?;
            listener.set_nonblocking(true)?;
            let address = listener.local_addr()?.to_string();
            Ok(Self {
                port: listener.local_addr()?.port(),
                listener,
                address,
            })
        };
        bind().map_err(|_| "Could not open the local sign-in callback.".into())
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn redirect(&self) -> String {
        format!("http://{}/oauth/callback", self.address)
    }

    /// Ignore probes, favicon requests and returns for other attempts.
    pub fn receive(
        self,
        ttl: Duration,
        current: impl Fn() -> bool,
        accept: impl Fn(&str) -> bool,
    ) -> Option<String> {
        let start = Instant::now();
        while start.elapsed() < ttl && current() {
            let mut socket = match self.listener.accept() {
                Ok((stream, peer)) if peer.ip().is_loopback() => stream,
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                Err(_) => break,
            };
            let Some(query) = read_query(&mut socket, &self.address) else {
                continue;
            };
            let link = format!("{}?{}", self.redirect(), query);
            if !current() || start.elapsed() >= ttl || !accept(&link) {
                continue;
            }
            // Close the one-shot listener before acknowledging the browser.
            drop(self.listener);
            let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\nReturn to Proctoring to finish signing in.");
            return Some(link);
        }
        None
    }
}

fn read_query(socket: &mut TcpStream, address: &str) -> Option<String> {
    let start = Instant::now();
    let mut buf = [0; 16384];
    let mut n = 0;
    socket.set_nonblocking(false).ok()?;
    socket
        .set_write_timeout(Some(Duration::from_secs(1)))
        .ok()?;
    while start.elapsed() < Duration::from_secs(2) {
        socket
            .set_read_timeout(Some(Duration::from_millis(500)))
            .ok()?;
        let read = socket.read(&mut buf[n..]).ok()?;
        if read == 0 {
            break;
        }
        n += read;
        if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
            return parse_query(std::str::from_utf8(&buf[..n]).ok()?, address).map(str::to_owned);
        }
    }
    None
}

fn parse_query<'a>(request: &'a str, address: &str) -> Option<&'a str> {
    let mut lines = request.split_once("\r\n\r\n")?.0.split("\r\n");
    let query = lines
        .next()?
        .strip_prefix("GET /oauth/callback?")?
        .strip_suffix(" HTTP/1.1")?;
    if query.is_empty() || query.contains('#') || !query.bytes().all(|c| c.is_ascii_graphic()) {
        return None;
    }
    let mut hosts = lines.filter_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("host")
            .then(|| value.trim())
    });
    (hosts.next() == Some(address) && hosts.next().is_none()).then_some(query)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_origin_method_and_path_only() {
        let valid = "GET /oauth/callback?state=s&code=c HTTP/1.1\r\nHost: 127.0.0.1:6123\r\n\r\n";
        let parse = |request: &str| parse_query(request, "127.0.0.1:6123").map(str::to_owned);
        assert_eq!(parse(valid).as_deref(), Some("state=s&code=c"));
        for invalid in [
            valid.replace("GET", "POST"),
            valid.replace("callback", "other"),
            valid.replace("6123", "6124"),
            valid.replace("127.0.0.1", "example.org"),
            valid.replace("Host:", "Host: example.org\r\nHost:"),
        ] {
            assert!(parse(&invalid).is_none());
        }
    }

    #[test]
    fn loopback_rejects_unrelated_returns_and_closes_after_success() {
        let listener = Callback::bind().unwrap();
        let address = listener.address.clone();
        let expected = format!("{}?state=one", listener.redirect());
        let worker = std::thread::spawn(move || {
            listener.receive(
                Duration::from_secs(5),
                || true,
                |url| url.ends_with("?state=one"),
            )
        });
        let mut queued = None;
        for state in ["other", "one"] {
            let mut stream = TcpStream::connect(&address).unwrap();
            // Queue a second connection before sending the valid request.
            // A fresh connect after join could reach a different listener
            // that already reused this ephemeral port.
            if state == "one" {
                let pending = TcpStream::connect(&address).unwrap();
                pending
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                queued = Some(pending);
            }
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            write!(
                stream,
                "GET /oauth/callback?state={state} HTTP/1.1\r\nHost: {address}\r\n\r\n"
            )
            .unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).unwrap();
            assert_eq!(reply.starts_with("HTTP/1.1 200"), state == "one");
            assert!(!reply.contains("state="));
        }
        assert_eq!(worker.join().unwrap(), Some(expected));
        use std::io::ErrorKind::{ConnectionAborted, ConnectionReset};
        match queued.unwrap().read(&mut [0]) {
            Ok(0) => {}
            Err(e) if matches!(e.kind(), ConnectionReset | ConnectionAborted) => {}
            other => panic!("queued callback connection remained open: {other:?}"),
        }
    }
}
