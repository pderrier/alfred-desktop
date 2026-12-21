//! Loopback HTTP listener for the SIWC browser callback.
//!
//! Binds `127.0.0.1` on an OS-chosen port BEFORE the browser opens (docs:
//! "Start the listener before opening the browser"), accepts requests until
//! one hits `/auth/callback` (anything else gets a 404), and lets the caller
//! answer that request once the sign-in outcome is known.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};

const MAX_REQUEST_HEAD_BYTES: usize = 16 * 1024;

pub struct CallbackListener {
    listener: TcpListener,
    port: u16,
}

/// The browser request that reached the callback path, still open so the
/// caller can answer with the final outcome.
pub struct CallbackRequest {
    pub target: String,
    stream: TcpStream,
}

impl CallbackListener {
    pub fn bind() -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .map_err(|e| anyhow!("chatgpt_callback_listener_failed:{e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| anyhow!("chatgpt_callback_listener_failed:{e}"))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|e| anyhow!("chatgpt_callback_listener_failed:{e}"))?;
        Ok(Self { listener, port })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Wait for the callback request until `deadline`, polling `cancelled`.
    pub fn wait(&self, deadline: Instant, cancelled: &dyn Fn() -> bool) -> Result<CallbackRequest> {
        loop {
            if cancelled() {
                return Err(anyhow!("chatgpt_signin_cancelled:a newer sign-in attempt replaced this one"));
            }
            if Instant::now() >= deadline {
                return Err(anyhow!("chatgpt_signin_timeout:the browser sign-in was not completed in time"));
            }
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if let Some(request) = read_request(stream) {
                        if super::oauth::parse_callback_target(&request.target).is_some() {
                            return Ok(request);
                        }
                        request.respond(404, "Not found", "");
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => return Err(anyhow!("chatgpt_callback_listener_failed:{e}")),
            }
        }
    }
}

/// Read the request line of a GET; `None` for anything unusable.
fn read_request(stream: TcpStream) -> Option<CallbackRequest> {
    stream.set_nonblocking(false).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).ok()?;
    // Drain the headers (bounded) so the browser sees a clean response.
    let mut consumed = request_line.len();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(n) => {
                consumed += n;
                if line == "\r\n" || line == "\n" || consumed > MAX_REQUEST_HEAD_BYTES {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let mut parts = request_line.split_whitespace();
    let (method, target) = (parts.next()?, parts.next()?);
    let request = CallbackRequest { target: target.to_string(), stream };
    if method != "GET" {
        request.respond(405, "Method not allowed", "");
        return None;
    }
    Some(request)
}

impl CallbackRequest {
    /// Answer the browser and close the connection.
    pub fn respond(mut self, status: u16, reason: &str, html_body: &str) {
        let response = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{html_body}",
            html_body.len()
        );
        let _ = self.stream.write_all(response.as_bytes());
        let _ = self.stream.flush();
    }

    /// Answer with Alfred's small result page (French, tutoiement).
    pub fn respond_page(self, success: bool, message: &str) {
        let title = if success { "Connexion réussie" } else { "Connexion interrompue" };
        let body = format!(
            "<!doctype html><html lang=\"fr\"><head><meta charset=\"utf-8\"><title>Alfred — {title}</title></head>\
             <body style=\"font-family:system-ui,sans-serif;background:#111;color:#eee;display:flex;align-items:center;justify-content:center;height:100vh;margin:0\">\
             <div style=\"max-width:28rem;text-align:center\"><h1 style=\"font-size:1.3rem\">{title}</h1><p>{}</p></div></body></html>",
            html_escape(message)
        );
        self.respond(200, "OK", &body);
    }
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn get(port: u16, target: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(s, "GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn ignores_other_paths_and_returns_the_callback_request() {
        let listener = CallbackListener::bind().unwrap();
        let port = listener.port();
        assert_ne!(port, 0);
        let client = std::thread::spawn(move || {
            let not_found = get(port, "/favicon.ico");
            let page = get(port, "/auth/callback?code=abc&state=xyz");
            (not_found, page)
        });
        let req = listener.wait(Instant::now() + Duration::from_secs(10), &|| false).unwrap();
        assert_eq!(req.target, "/auth/callback?code=abc&state=xyz");
        req.respond_page(true, "Tu peux <revenir> dans Alfred.");
        let (not_found, page) = client.join().unwrap();
        assert!(not_found.starts_with("HTTP/1.1 404"));
        assert!(page.starts_with("HTTP/1.1 200"));
        assert!(page.contains("Connexion réussie"));
        assert!(page.contains("Tu peux &lt;revenir&gt; dans Alfred."));
    }

    #[test]
    fn times_out_and_honours_cancellation() {
        let listener = CallbackListener::bind().unwrap();
        let err = listener.wait(Instant::now() + Duration::from_millis(150), &|| false).err().unwrap();
        assert!(err.to_string().starts_with("chatgpt_signin_timeout:"));
        let err = listener.wait(Instant::now() + Duration::from_secs(10), &|| true).err().unwrap();
        assert!(err.to_string().starts_with("chatgpt_signin_cancelled:"));
    }
}
