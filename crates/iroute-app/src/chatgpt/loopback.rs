use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use iroute_providers::chatgpt::{Authorization, AuthorizationCode, CALLBACK_PATH, Callback};
use zeroize::Zeroizing;

use crate::execution::RunError;

pub(super) struct Listener(TcpListener);

impl Listener {
    pub fn bind() -> Result<Self, RunError> {
        let listener =
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| listener_failed())?;
        listener
            .set_nonblocking(true)
            .map_err(|_| listener_failed())?;
        Ok(Self(listener))
    }

    pub fn port(&self) -> Result<u16, RunError> {
        Ok(self.0.local_addr().map_err(|_| listener_failed())?.port())
    }

    pub fn wait(self, authorization: &Authorization) -> Result<AuthorizationCode, RunError> {
        let host = format!("127.0.0.1:{}", self.port()?);
        let deadline = Instant::now() + Duration::from_secs(300);
        while Instant::now() < deadline {
            match self.0.accept() {
                Ok((mut socket, peer)) if peer.ip().is_loopback() => {
                    let callback = read_callback(&mut socket, &host, authorization);
                    let (status, text) = match &callback {
                        Callback::Authorized(_) => (
                            "200 OK",
                            "iRoute received the authorization. Return to your terminal to check the result.",
                        ),
                        Callback::Denied => (
                            "200 OK",
                            "ChatGPT authorization was declined. Return to iRoute.",
                        ),
                        Callback::Invalid => (
                            "400 Bad Request",
                            "This is not a valid iRoute authorization callback.",
                        ),
                    };
                    let _ = socket.set_write_timeout(Some(Duration::from_secs(1)));
                    let _ = write!(
                        socket,
                        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                        text.len()
                    );
                    match callback {
                        Callback::Authorized(code) => return Ok(code),
                        Callback::Denied => {
                            return Err(RunError::new(
                                4,
                                "chatgpt_consent_declined",
                                "ChatGPT authorization was declined.",
                            ));
                        }
                        Callback::Invalid => {}
                    }
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(50))
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return Err(listener_failed()),
            }
        }
        Err(RunError::new(
            4,
            "chatgpt_consent_timeout",
            "Browser consent did not complete before the sign-in attempt expired.",
        ))
    }
}

pub(super) fn open(url: &impl AsRef<str>) -> Result<(), RunError> {
    if Command::new("/usr/bin/open")
        .arg(url.as_ref())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
    {
        Ok(())
    } else {
        Err(RunError::io(
            "Could not open the official ChatGPT sign-in in the system browser.",
        ))
    }
}

fn read_callback(socket: &mut TcpStream, host: &str, authorization: &Authorization) -> Callback {
    let mut read = || -> Option<Callback> {
        socket.set_nonblocking(false).ok()?;
        socket.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut bytes = Zeroizing::new(Vec::new());
        let mut chunk = Zeroizing::new([0; 1024]);
        while bytes.len() < 16 * 1024 && Instant::now() < deadline {
            let read = socket.read(chunk.as_mut()).ok()?;
            if read == 0 {
                return None;
            }
            bytes.extend_from_slice(&chunk[..read]);
            if let Some(end) = bytes.windows(4).position(|suffix| suffix == b"\r\n\r\n") {
                let request = std::str::from_utf8(&bytes[..end]).ok()?;
                return Some(parse(request, host, authorization));
            }
        }
        None
    };
    read().unwrap_or(Callback::Invalid)
}

fn parse(request: &str, host: &str, authorization: &Authorization) -> Callback {
    let mut lines = request.split("\r\n");
    let Some(line) = lines.next() else {
        return Callback::Invalid;
    };
    let mut fields = line.split(' ');
    let (Some("GET"), Some(target), Some("HTTP/1.1"), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return Callback::Invalid;
    };
    let mut hosts = lines.filter_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("host").then(|| value.trim())
    });
    match (target.split_once('?'), hosts.next(), hosts.next()) {
        (Some((CALLBACK_PATH, query)), Some(value), None) if value == host => {
            authorization.callback(query)
        }
        _ => Callback::Invalid,
    }
}

fn listener_failed() -> RunError {
    RunError::io("Could not start or complete the local ChatGPT sign-in callback.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_the_registered_loopback_callback() {
        let authorization = Authorization::new(49152, None).unwrap();
        let url = authorization.url("urn:uuid:fixture", false).unwrap();
        let (_, state) = url.query_pairs().find(|(key, _)| key == "state").unwrap();
        let target = format!("{CALLBACK_PATH}?state={state}&code=fixture&client_id=oaiapp_fixture");
        let host = "127.0.0.1:49152";
        let request = format!("GET {target} HTTP/1.1\r\nHost: {host}");
        assert!(matches!(
            parse(&request, host, &authorization),
            Callback::Authorized(_)
        ));
        assert!(matches!(
            parse(&request.replace("GET", "POST"), host, &authorization),
            Callback::Invalid
        ));
        assert!(matches!(
            parse(
                &request.replace(CALLBACK_PATH, "/wrong"),
                host,
                &authorization
            ),
            Callback::Invalid
        ));
        assert!(matches!(
            parse(&format!("{request}\r\nHost: evil"), host, &authorization),
            Callback::Invalid
        ));
        assert!(matches!(
            parse(
                &request.replace(host, "localhost:49152"),
                host,
                &authorization
            ),
            Callback::Invalid
        ));
    }
}
