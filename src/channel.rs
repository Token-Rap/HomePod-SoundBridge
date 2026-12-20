use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, ensure};
use chacha20poly1305::{
    ChaCha20Poly1305, KeyInit,
    aead::{Aead, Payload},
};
use hkdf::Hkdf;
use sha2::Sha512;
use zeroize::Zeroizing;

const FRAME: usize = 1024;
const TAG: usize = 16;
const MAX_HEADER: usize = 16 * 1024;
const MAX_BODY: usize = 256 * 1024;
const TIMEOUT: Duration = Duration::from_secs(3);

pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|error| anyhow!("OS random generator: {error}"))?;
    Ok(bytes)
}

pub fn derive(secret: &[u8], salt: &str, info: &str) -> Zeroizing<[u8; 32]> {
    let mut key = Zeroizing::new([0; 32]);
    Hkdf::<Sha512>::new(Some(salt.as_bytes()), secret)
        .expand(info.as_bytes(), key.as_mut())
        .expect("32-byte HKDF output");
    key
}

pub fn nonce(suffix: [u8; 8]) -> [u8; 12] {
    let mut bytes = [0; 12];
    bytes[4..].copy_from_slice(&suffix);
    bytes
}

struct Cipher {
    key: ChaCha20Poly1305,
    counter: u64,
}

impl Cipher {
    fn new(key: &[u8; 32]) -> Self {
        Self {
            key: ChaCha20Poly1305::new(key.into()),
            counter: 0,
        }
    }

    fn next_nonce(&mut self) -> Result<[u8; 12]> {
        let nonce = nonce(self.counter.to_le_bytes());
        self.counter = self.counter.checked_add(1).context("HAP nonce exhausted")?;
        Ok(nonce)
    }

    fn encrypt(&mut self, plaintext: &[u8], output: &mut Vec<u8>) -> Result<()> {
        for chunk in plaintext.chunks(FRAME) {
            let aad = (chunk.len() as u16).to_le_bytes();
            let nonce = self.next_nonce()?;
            let ciphertext = self
                .key
                .encrypt(
                    (&nonce).into(),
                    Payload {
                        msg: chunk,
                        aad: &aad,
                    },
                )
                .map_err(|_| anyhow!("HAP control encryption failed"))?;
            output.extend(aad);
            output.extend(ciphertext);
        }
        Ok(())
    }

    fn decrypt(&mut self, wire: &mut Vec<u8>, plaintext: &mut Vec<u8>) -> Result<()> {
        let mut consumed = 0;
        while let Some(aad) = wire.get(consumed..consumed + 2) {
            let length = u16::from_le_bytes([aad[0], aad[1]]) as usize;
            ensure!((1..=FRAME).contains(&length), "invalid HAP frame size");
            let end = consumed + 2 + length + TAG;
            let Some(msg) = wire.get(consumed + 2..end) else {
                break;
            };
            let nonce = self.next_nonce()?;
            let decoded = self
                .key
                .decrypt((&nonce).into(), Payload { msg, aad })
                .map_err(|_| anyhow!("HAP control authentication failed"))?;
            plaintext.extend(decoded);
            consumed = end;
        }
        wire.drain(..consumed);
        Ok(())
    }
}

pub struct Message {
    line: String,
    headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl Message {
    #[cfg(test)]
    pub fn mock_method(&self) -> &str {
        self.line
            .split_ascii_whitespace()
            .next()
            .unwrap_or_default()
    }

    fn parse(bytes: &mut Vec<u8>) -> Result<Option<Self>> {
        let Some(header_end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") else {
            ensure!(
                bytes.len() <= MAX_HEADER,
                "AirPlay response headers exceed limit"
            );
            return Ok(None);
        };
        ensure!(
            header_end <= MAX_HEADER,
            "AirPlay response headers exceed limit"
        );
        let mut lines = std::str::from_utf8(&bytes[..header_end])?.split("\r\n");
        let line = lines
            .next()
            .context("missing AirPlay message line")?
            .to_owned();
        let mut headers = BTreeMap::new();
        for header in lines {
            let (name, value) = header.split_once(':').context("invalid AirPlay header")?;
            ensure!(
                headers
                    .insert(name.to_ascii_lowercase(), value.trim().to_owned())
                    .is_none(),
                "duplicate AirPlay header"
            );
        }
        let length = headers
            .get("content-length")
            .map(|value| value.parse::<usize>())
            .transpose()?
            .unwrap_or(0);
        ensure!(length <= MAX_BODY, "AirPlay response body exceeds limit");
        let position = header_end + 4;
        let Some(body) = bytes.get(position..position + length) else {
            return Ok(None);
        };
        let body = body.to_vec();
        bytes.drain(..position + length);
        Ok(Some(Self {
            line,
            headers,
            body,
        }))
    }

    pub fn status(&self) -> Result<u16> {
        let (protocol, rest) = self
            .line
            .split_once(' ')
            .context("invalid AirPlay status line")?;
        ensure!(
            matches!(protocol, "RTSP/1.0" | "HTTP/1.1" | "HTTP/1.0"),
            "invalid AirPlay protocol"
        );
        Ok(rest
            .split_ascii_whitespace()
            .next()
            .context("missing AirPlay status")?
            .parse()?)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

pub struct Channel {
    stream: TcpStream,
    inbound: Vec<u8>,
    wire: Vec<u8>,
    ciphers: Option<(Cipher, Cipher)>,
    sequence: u32,
    pub session_id: u32,
    instance: String,
}

impl Channel {
    pub fn connect(address: SocketAddr) -> Result<Self> {
        let stream =
            TcpStream::connect_timeout(&address, TIMEOUT).context("connect to AirPlay receiver")?;
        Self::from_stream(stream)
    }

    pub(crate) fn from_stream(stream: TcpStream) -> Result<Self> {
        stream.set_nonblocking(false)?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        stream.set_nodelay(true)?;
        Ok(Self {
            stream,
            inbound: Vec::new(),
            wire: Vec::new(),
            ciphers: None,
            sequence: 0,
            session_id: u32::from_le_bytes(random()?),
            instance: hex::encode_upper(random::<8>()?),
        })
    }

    #[cfg(test)]
    pub fn mock_receive(&mut self) -> Result<Message> {
        self.receive(TIMEOUT)?
            .context("mock AirPlay request timeout")
    }

    #[cfg(test)]
    pub fn mock_request(&mut self, method: &str, path: Option<&str>) -> Result<Message> {
        let request = self.mock_receive()?;
        let mut fields = request.line.split_ascii_whitespace();
        ensure!(
            fields.next() == Some(method),
            "expected {method}, got {}",
            request.line
        );
        if let Some(path) = path {
            ensure!(
                fields.next() == Some(path),
                "expected {path}, got {}",
                request.line
            );
        }
        Ok(request)
    }

    #[cfg(test)]
    pub fn mock_reply(&mut self, request: &Message, body: &[u8]) -> Result<()> {
        self.mock_reply_status(request, 200, "OK", body)
    }

    #[cfg(test)]
    pub fn mock_reply_status(
        &mut self,
        request: &Message,
        status: u16,
        reason: &str,
        body: &[u8],
    ) -> Result<()> {
        let protocol = request
            .line
            .split_ascii_whitespace()
            .nth(2)
            .context("missing request protocol")?;
        let mut reply = format!(
            "{protocol} {status} {reason}\r\nContent-Length: {}\r\n",
            body.len()
        );
        if let Some(cseq) = request.header("cseq") {
            reply.push_str(&format!("CSeq: {cseq}\r\n"));
        }
        reply.push_str("\r\n");
        let mut reply = reply.into_bytes();
        reply.extend_from_slice(body);
        self.send(&reply)
    }

    pub fn local_ip(&self) -> Result<IpAddr> {
        Ok(self.stream.local_addr()?.ip())
    }

    pub fn secure(&mut self, write: &[u8; 32], read: &[u8; 32]) {
        self.ciphers = Some((Cipher::new(write), Cipher::new(read)));
    }

    pub fn request(
        &mut self,
        method: &str,
        path: Option<&str>,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<Message> {
        self.exchange_with_timeout("RTSP/1.0", method, path, headers, body, TIMEOUT)
    }

    pub fn request_with_timeout(
        &mut self,
        method: &str,
        path: Option<&str>,
        headers: &[(&str, &str)],
        body: &[u8],
        timeout: Duration,
    ) -> Result<Message> {
        self.exchange_with_timeout("RTSP/1.0", method, path, headers, body, timeout)
    }

    pub fn send_rtsp_request(
        &mut self,
        method: &str,
        path: Option<&str>,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<String> {
        let uri = format!("rtsp://{}/{}", self.local_ip()?, self.session_id);
        let target = path.unwrap_or(&uri);
        let seq = self.sequence.to_string();
        self.sequence = self.sequence.wrapping_add(1);
        let mut request = format!(
            "{method} {target} RTSP/1.0\r\nUser-Agent: AirPlay/690.7.1\r\nConnection: keep-alive\r\nContent-Length: {}\r\nCSeq: {seq}\r\nDACP-ID: {}\r\nClient-Instance: {}\r\nActive-Remote: {}\r\n",
            body.len(),
            self.instance,
            self.instance,
            self.session_id
        );
        for (key, value) in headers {
            ensure!(
                !value.contains(['\r', '\n']),
                "invalid outgoing AirPlay header"
            );
            request.push_str(&format!("{key}: {value}\r\n"));
        }
        request.push_str("\r\n");
        let mut request = request.into_bytes();
        request.extend_from_slice(body);
        self.send(&request)
            .with_context(|| format!("send {method} {target}"))?;
        Ok(seq)
    }

    pub fn receive_rtsp_reply(
        &mut self,
        expected_cseq: &str,
        timeout: Duration,
    ) -> Result<Option<Message>> {
        let Some(response) = self.receive(timeout)? else {
            return Ok(None);
        };
        ensure!(
            response
                .header("cseq")
                .is_none_or(|value| value == expected_cseq),
            "unexpected AirPlay CSeq"
        );
        Ok(Some(response))
    }

    pub fn pair(&mut self, path: &str, hkp: &str, body: &[u8]) -> Result<Message> {
        self.exchange_with_timeout(
            "HTTP/1.1",
            "POST",
            Some(path),
            &[
                ("X-Apple-HKP", hkp),
                ("Content-Type", "application/octet-stream"),
            ],
            body,
            TIMEOUT,
        )
    }

    fn exchange_with_timeout(
        &mut self,
        protocol: &str,
        method: &str,
        path: Option<&str>,
        headers: &[(&str, &str)],
        body: &[u8],
        timeout: Duration,
    ) -> Result<Message> {
        let uri = format!("rtsp://{}/{}", self.local_ip()?, self.session_id);
        let target = path.unwrap_or(&uri);
        let rtsp = protocol == "RTSP/1.0";
        let seq = if rtsp {
            self.send_rtsp_request(method, path, headers, body)?
        } else {
            let mut request = format!(
                "{method} {target} {protocol}\r\nUser-Agent: AirPlay/690.7.1\r\nConnection: keep-alive\r\nContent-Length: {}\r\nHost: {}\r\n",
                body.len(),
                self.stream.peer_addr()?
            );
            for (key, value) in headers {
                ensure!(
                    !value.contains(['\r', '\n']),
                    "invalid outgoing AirPlay header"
                );
                request.push_str(&format!("{key}: {value}\r\n"));
            }
            request.push_str("\r\n");
            let mut request = request.into_bytes();
            request.extend_from_slice(body);
            self.send(&request)
                .with_context(|| format!("send {method} {target}"))?;
            String::new()
        };
        let response = self
            .receive(timeout)
            .with_context(|| format!("receive {method} {target}"))?
            .ok_or_else(|| {
                io::Error::new(
                    ErrorKind::TimedOut,
                    format!("timeout awaiting {method} {target}"),
                )
            })?;
        if rtsp {
            ensure!(
                response.header("cseq").is_none_or(|value| value == seq),
                "unexpected AirPlay CSeq"
            );
        }
        Ok(response)
    }

    pub fn respond_to_event(&mut self, timeout: Duration) -> Result<()> {
        if let Some(message) = self.receive(timeout)? {
            let protocol = message
                .line
                .split_ascii_whitespace()
                .nth(2)
                .context("invalid AirPlay event")?;
            ensure!(
                matches!(protocol, "RTSP/1.0" | "HTTP/1.1" | "HTTP/1.0"),
                "invalid AirPlay event protocol"
            );
            let mut reply =
                format!("{protocol} 200 OK\r\nContent-Length: 0\r\nAudio-Latency: 0\r\n");
            for (key, header) in [("cseq", "CSeq"), ("server", "Server")] {
                if let Some(value) = message
                    .header(key)
                    .filter(|value| !value.contains(['\r', '\n']))
                {
                    reply.push_str(&format!("{header}: {value}\r\n"));
                }
            }
            reply.push_str("\r\n");
            self.send(reply.as_bytes())?;
        }
        Ok(())
    }

    fn send(&mut self, bytes: &[u8]) -> Result<()> {
        if let Some((write, _)) = &mut self.ciphers {
            let mut output = Vec::new();
            write.encrypt(bytes, &mut output)?;
            self.stream.write_all(&output)?;
        } else {
            self.stream.write_all(bytes)?;
        }
        Ok(())
    }

    fn receive(&mut self, timeout: Duration) -> Result<Option<Message>> {
        let deadline = Instant::now() + timeout;
        let mut read_buf = [0; 4096];
        loop {
            if let Some(message) = Message::parse(&mut self.inbound)? {
                return Ok(Some(message));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            self.stream.set_read_timeout(Some(remaining))?;
            match self.stream.read(&mut read_buf) {
                Ok(0) => {
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "AirPlay peer closed its connection",
                    )
                    .into());
                }
                Ok(count) => {
                    if let Some((_, read)) = &mut self.ciphers {
                        self.wire.extend_from_slice(&read_buf[..count]);
                        read.decrypt(&mut self.wire, &mut self.inbound)?;
                    } else {
                        self.inbound.extend_from_slice(&read_buf[..count]);
                    }
                }
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    return Ok(None);
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }
}

pub fn success(response: Message, operation: &str) -> Result<Message> {
    let status = response.status()?;
    ensure!(
        (200..300).contains(&status),
        "{operation} returned AirPlay status {status}"
    );
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragmented_hap_records_and_authentication() -> Result<()> {
        let mut output = Vec::new();
        let content = vec![51; 2 * FRAME + 9];
        Cipher::new(&[13; 32]).encrypt(&content, &mut output)?;
        let mut incoming = Vec::new();
        let mut plain = Vec::new();
        let mut read = Cipher::new(&[13; 32]);
        for chunk in output.chunks(61) {
            incoming.extend(chunk);
            read.decrypt(&mut incoming, &mut plain)?;
        }
        assert!(incoming.is_empty());
        assert_eq!(plain, content);
        output[9] ^= 1;
        assert!(
            Cipher::new(&[13; 32])
                .decrypt(&mut output, &mut Vec::new())
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn response_parser_preserves_following_message_and_bounds_body() -> Result<()> {
        let mut input = b"RTSP/1.0 200 OK\r\nContent-Length: 3\r\n\r\na".to_vec();
        assert!(Message::parse(&mut input)?.is_none());
        input.extend(b"bcRTSP/1.0 204 OK\r\n\r\n");
        assert_eq!(Message::parse(&mut input)?.unwrap().body, b"abc");
        assert_eq!(Message::parse(&mut input)?.unwrap().status()?, 204);
        let mut oversized = b"RTSP/1.0 200 OK\r\nContent-Length: 9999999\r\n\r\n".to_vec();
        assert!(Message::parse(&mut oversized).is_err());
        Ok(())
    }

    #[test]
    fn delayed_rtsp_cseq_reply_recovers_without_desync() -> Result<()> {
        use std::net::{Ipv4Addr, TcpListener};

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let addr = listener.local_addr()?;
        let server = std::thread::spawn(move || -> Result<()> {
            let (stream, _) = listener.accept()?;
            let mut peer = Channel::from_stream(stream)?;
            let req = peer.mock_request("POST", Some("/feedback"))?;
            // Delay longer than the first receive slice to simulate transient Wi-Fi pause.
            std::thread::sleep(Duration::from_millis(180));
            peer.mock_reply(&req, &[])?;
            Ok(())
        });

        let mut client = Channel::connect(addr)?;
        let cseq = client.send_rtsp_request("POST", Some("/feedback"), &[], &[])?;
        // First short slice returns None without breaking CSeq or sending a duplicate request.
        assert!(
            client
                .receive_rtsp_reply(&cseq, Duration::from_millis(50))?
                .is_none()
        );
        // Second slice receives the delayed matching CSeq reply cleanly.
        let reply = client
            .receive_rtsp_reply(&cseq, Duration::from_secs(2))?
            .context("delayed feedback reply did not arrive")?;
        assert_eq!(reply.status()?, 200);
        assert_eq!(reply.header("cseq"), Some(cseq.as_str()));
        server.join().unwrap()?;
        Ok(())
    }
}
