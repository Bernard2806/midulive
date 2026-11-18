//! Cliente RTMP/RTMPS mínimo, sólo publicación. Sin dependencias de ffmpeg.

use super::flv::{Amf, MediaPacket, PacketKind, amf_decode_all};
use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const OUT_CHUNK_SIZE: usize = 4096;
const IO_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtmpUrl {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    pub app: String,
    pub tc_url: String,
}

pub fn parse_url(server: &str) -> Result<RtmpUrl> {
    let server = server.trim();
    let (tls, rest) = if let Some(rest) = server.strip_prefix("rtmps://") {
        (true, rest)
    } else if let Some(rest) = server.strip_prefix("rtmp://") {
        (false, rest)
    } else {
        bail!("La URL debe empezar por rtmp:// o rtmps://");
    };
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.is_empty() {
        bail!("Falta el servidor en la URL");
    }
    let default_port = if tls { 443 } else { 1935 };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
            (host.to_string(), port.parse::<u16>().context("Puerto inválido")?)
        }
        _ => (authority.to_string(), default_port),
    };
    let app = path.trim_matches('/').to_string();
    let scheme = if tls { "rtmps" } else { "rtmp" };
    let tc_url = format!("{scheme}://{host}:{port}/{app}");
    Ok(RtmpUrl { tls, host, port, app, tc_url })
}

enum Transport {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Transport {
    fn socket(&self) -> &TcpStream {
        match self {
            Transport::Plain(s) => s,
            Transport::Tls(s) => &s.sock,
        }
    }
}

impl Read for Transport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Transport::Plain(s) => s.read(buf),
            Transport::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Transport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Transport::Plain(s) => s.write(buf),
            Transport::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Transport::Plain(s) => s.flush(),
            Transport::Tls(s) => s.flush(),
        }
    }
}

pub(crate) fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            Arc::new(
                rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth(),
            )
        })
        .clone()
}

// ---------- Lectura de chunks ----------

#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub type_id: u8,
    pub stream_id: u32,
    pub timestamp: u32,
    pub payload: Vec<u8>,
}

#[derive(Default)]
struct ChunkState {
    ts_field: u32,
    timestamp: u32,
    length: usize,
    type_id: u8,
    stream_id: u32,
    buf: Vec<u8>,
}

/// Parser incremental: se le alimentan bytes y devuelve mensajes completos.
pub struct ChunkReader {
    inbuf: Vec<u8>,
    chunk_size: usize,
    states: HashMap<u32, ChunkState>,
}

impl Default for ChunkReader {
    fn default() -> Self {
        Self { inbuf: Vec::new(), chunk_size: 128, states: HashMap::new() }
    }
}

impl ChunkReader {
    pub fn feed(&mut self, bytes: &[u8]) -> io::Result<Vec<Message>> {
        let mut inbuf = std::mem::take(&mut self.inbuf);
        inbuf.extend_from_slice(bytes);
        let mut messages = Vec::new();
        let mut pos = 0;
        while let Some((used, msg)) = self.parse_chunk(&inbuf[pos..])? {
            pos += used;
            if let Some(msg) = msg {
                if msg.type_id == 1 && msg.payload.len() >= 4 {
                    let size =
                        u32::from_be_bytes(msg.payload[..4].try_into().unwrap()) & 0x7FFF_FFFF;
                    self.chunk_size = (size as usize).max(1);
                }
                messages.push(msg);
            }
        }
        inbuf.drain(..pos);
        self.inbuf = inbuf;
        Ok(messages)
    }

    /// Devuelve bytes consumidos y, si el mensaje quedó completo, el mensaje.
    #[allow(clippy::type_complexity)]
    fn parse_chunk(&mut self, data: &[u8]) -> io::Result<Option<(usize, Option<Message>)>> {
        let Some(&first) = data.first() else { return Ok(None) };
        let fmt = first >> 6;
        let (csid, mut pos) = match first & 0x3F {
            0 => {
                if data.len() < 2 {
                    return Ok(None);
                }
                (64 + data[1] as u32, 2)
            }
            1 => {
                if data.len() < 3 {
                    return Ok(None);
                }
                (64 + data[1] as u32 + ((data[2] as u32) << 8), 3)
            }
            n => (n as u32, 1),
        };
        let header_len = [11usize, 7, 3, 0][fmt as usize];
        if data.len() < pos + header_len {
            return Ok(None);
        }
        let hdr = &data[pos..pos + header_len];
        pos += header_len;

        let prev = self.states.get(&csid);
        let mut ts_field = prev.map(|s| s.ts_field).unwrap_or(0);
        let mut length = prev.map(|s| s.length).unwrap_or(0);
        let mut type_id = prev.map(|s| s.type_id).unwrap_or(0);
        let mut stream_id = prev.map(|s| s.stream_id).unwrap_or(0);
        let prev_ts = prev.map(|s| s.timestamp).unwrap_or(0);
        let buffered = prev.map(|s| s.buf.len()).unwrap_or(0);

        if fmt <= 2 {
            ts_field = u32::from_be_bytes([0, hdr[0], hdr[1], hdr[2]]);
        }
        if fmt <= 1 {
            length = u32::from_be_bytes([0, hdr[3], hdr[4], hdr[5]]) as usize;
            type_id = hdr[6];
        }
        if fmt == 0 {
            stream_id = u32::from_le_bytes([hdr[7], hdr[8], hdr[9], hdr[10]]);
        }
        let mut ts_value = ts_field;
        if ts_field == 0xFF_FFFF {
            if data.len() < pos + 4 {
                return Ok(None);
            }
            ts_value = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap());
            pos += 4;
        }
        if length > 16 * 1024 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "mensaje RTMP demasiado grande"));
        }
        let timestamp = match fmt {
            0 => ts_value,
            1 | 2 => prev_ts.wrapping_add(ts_value),
            _ => prev_ts,
        };
        let remaining = length.saturating_sub(buffered);
        let take = remaining.min(self.chunk_size);
        if data.len() < pos + take {
            return Ok(None);
        }
        let payload = &data[pos..pos + take];
        pos += take;

        let state = self.states.entry(csid).or_default();
        state.ts_field = ts_field;
        state.timestamp = timestamp;
        state.length = length;
        state.type_id = type_id;
        state.stream_id = stream_id;
        state.buf.extend_from_slice(payload);
        if state.buf.len() >= length {
            let payload = std::mem::take(&mut state.buf);
            Ok(Some((pos, Some(Message { type_id, stream_id, timestamp, payload }))))
        } else {
            Ok(Some((pos, None)))
        }
    }
}

/// Serializa un mensaje RTMP en chunks (siempre cabecera tipo 0).
pub fn write_chunks(
    out: &mut Vec<u8>,
    csid: u8,
    type_id: u8,
    stream_id: u32,
    timestamp: u32,
    payload: &[u8],
    chunk_size: usize,
) {
    let extended = timestamp >= 0xFF_FFFF;
    let ts_field = if extended { 0xFF_FFFF } else { timestamp };
    let len = payload.len() as u32;
    out.push(csid & 0x3F);
    out.extend_from_slice(&ts_field.to_be_bytes()[1..]);
    out.extend_from_slice(&len.to_be_bytes()[1..]);
    out.push(type_id);
    out.extend_from_slice(&stream_id.to_le_bytes());
    if extended {
        out.extend_from_slice(&timestamp.to_be_bytes());
    }
    let mut chunks = payload.chunks(chunk_size);
    if let Some(first) = chunks.next() {
        out.extend_from_slice(first);
    }
    for chunk in chunks {
        out.push(0xC0 | (csid & 0x3F));
        if extended {
            out.extend_from_slice(&timestamp.to_be_bytes());
        }
        out.extend_from_slice(chunk);
    }
}

// ---------- Cliente ----------

pub struct RtmpClient {
    io: Transport,
    reader: ChunkReader,
    scratch: Vec<u8>,
    stream_id: u32,
    key: String,
    window: u32,
    bytes_in: u64,
    bytes_acked: u64,
    pub bytes_sent: u64,
}

impl RtmpClient {
    /// Conecta, hace el handshake y deja el stream en estado "publicando".
    pub fn connect(server: &str, key: &str, hevc: bool) -> Result<Self> {
        let url = parse_url(server)?;
        let key = key.trim();
        if key.is_empty() {
            bail!("Falta la clave de emisión");
        }
        let addrs: Vec<_> = (url.host.as_str(), url.port)
            .to_socket_addrs()
            .with_context(|| format!("No se pudo resolver {}", url.host))?
            .collect();
        let mut sock = None;
        let mut last_err = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, IO_TIMEOUT) {
                Ok(s) => {
                    sock = Some(s);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let sock = sock.ok_or_else(|| {
            anyhow!(
                "No se pudo conectar a {}:{} ({})",
                url.host,
                url.port,
                last_err.map(|e| e.to_string()).unwrap_or_else(|| "sin direcciones".into())
            )
        })?;
        sock.set_nodelay(true).ok();
        sock.set_read_timeout(Some(IO_TIMEOUT))?;
        sock.set_write_timeout(Some(IO_TIMEOUT))?;

        let io = if url.tls {
            let name = rustls::pki_types::ServerName::try_from(url.host.clone())
                .map_err(|_| anyhow!("Nombre de servidor inválido para TLS"))?;
            let conn = rustls::ClientConnection::new(tls_config(), name)?;
            Transport::Tls(Box::new(rustls::StreamOwned::new(conn, sock)))
        } else {
            Transport::Plain(sock)
        };

        let mut client = RtmpClient {
            io,
            reader: ChunkReader::default(),
            scratch: Vec::with_capacity(64 * 1024),
            stream_id: 0,
            key: key.to_string(),
            window: 2_500_000,
            bytes_in: 0,
            bytes_acked: 0,
            bytes_sent: 0,
        };
        client.handshake().context("Fallo en el handshake RTMP")?;
        client.send_raw(2, 1, 0, 0, &(OUT_CHUNK_SIZE as u32).to_be_bytes())?;

        let mut props = vec![
            ("app".to_string(), Amf::str(&url.app)),
            ("type".to_string(), Amf::str("nonprivate")),
            ("flashVer".to_string(), Amf::str("FMLE/3.0 (compatible; Midulive)")),
            ("tcUrl".to_string(), Amf::str(&url.tc_url)),
        ];
        if hevc {
            props.push(("fourCcList".to_string(), Amf::StrictArray(vec![Amf::str("hvc1")])));
        }
        client.send_command(0, &[Amf::str("connect"), Amf::Number(1.0), Amf::Object(props)])?;
        client.wait_result(1.0).context("El servidor rechazó la conexión")?;

        let key_amf = Amf::str(key);
        client.send_command(0, &[Amf::str("releaseStream"), Amf::Number(2.0), Amf::Null, key_amf.clone()])?;
        client.send_command(0, &[Amf::str("FCPublish"), Amf::Number(3.0), Amf::Null, key_amf.clone()])?;
        client.send_command(0, &[Amf::str("createStream"), Amf::Number(4.0), Amf::Null])?;
        let result = client.wait_result(4.0).context("No se pudo crear el stream")?;
        client.stream_id = result.get(3).and_then(Amf::as_f64).unwrap_or(1.0) as u32;

        let sid = client.stream_id;
        client.send_command(sid, &[Amf::str("publish"), Amf::Number(5.0), Amf::Null, key_amf, Amf::str("live")])?;
        client.wait_publish_start().context("El servidor rechazó la publicación (¿clave incorrecta?)")?;
        Ok(client)
    }

    fn handshake(&mut self) -> Result<()> {
        let mut c0c1 = vec![0u8; 1537];
        c0c1[0] = 3;
        // Bytes pseudoaleatorios: no tienen valor criptográfico en RTMP simple.
        let mut seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9)
            | 1;
        for byte in &mut c0c1[9..] {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            *byte = seed as u8;
        }
        self.io.write_all(&c0c1)?;
        self.io.flush()?;
        let mut s0s1s2 = vec![0u8; 1 + 1536 + 1536];
        self.io.read_exact(&mut s0s1s2)?;
        if s0s1s2[0] != 3 {
            bail!("Versión RTMP no soportada: {}", s0s1s2[0]);
        }
        self.io.write_all(&s0s1s2[1..1537])?;
        self.io.flush()?;
        Ok(())
    }

    fn send_raw(&mut self, csid: u8, type_id: u8, stream_id: u32, ts: u32, payload: &[u8]) -> io::Result<usize> {
        self.scratch.clear();
        write_chunks(&mut self.scratch, csid, type_id, stream_id, ts, payload, OUT_CHUNK_SIZE);
        self.io.write_all(&self.scratch)?;
        self.io.flush()?;
        self.bytes_sent += self.scratch.len() as u64;
        Ok(self.scratch.len())
    }

    fn send_command(&mut self, stream_id: u32, values: &[Amf]) -> io::Result<()> {
        let mut body = Vec::with_capacity(256);
        for v in values {
            v.encode(&mut body);
        }
        self.send_raw(3, 20, stream_id, 0, &body).map(|_| ())
    }

    /// Envía un paquete de audio/vídeo/metadatos. Devuelve los bytes escritos.
    pub fn send(&mut self, pkt: &MediaPacket) -> io::Result<usize> {
        let (csid, type_id) = match pkt.kind {
            PacketKind::Audio => (4, 8),
            PacketKind::Video => (6, 9),
            PacketKind::Script => (5, 18),
        };
        self.send_raw(csid, type_id, self.stream_id, pkt.ts_ms, &pkt.data)
    }

    fn read_messages_blocking(&mut self) -> Result<Vec<Message>> {
        let mut buf = [0u8; 4096];
        let n = match self.io.read(&mut buf) {
            Ok(0) => bail!("El servidor cerró la conexión"),
            Ok(n) => n,
            // Mensajes claros para los dos casos habituales de clave o servidor incorrectos.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => bail!("El servidor cerró la conexión"),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                bail!("El servidor no respondió a tiempo")
            }
            Err(e) => return Err(e.into()),
        };
        self.bytes_in += n as u64;
        let messages = self.reader.feed(&buf[..n])?;
        Ok(messages)
    }

    fn handle_control(&mut self, msg: &Message) -> Result<Option<Vec<Amf>>> {
        match msg.type_id {
            5 if msg.payload.len() >= 4 => {
                self.window = u32::from_be_bytes(msg.payload[..4].try_into().unwrap()).max(1);
            }
            6 => {
                let window = self.window.to_be_bytes();
                self.send_raw(2, 5, 0, 0, &window)?;
            }
            4 if msg.payload.len() >= 6 && msg.payload[..2] == [0, 6] => {
                // Ping → Pong.
                let mut pong = vec![0, 7];
                pong.extend_from_slice(&msg.payload[2..6]);
                self.send_raw(2, 4, 0, 0, &pong)?;
            }
            20 => return Ok(Some(amf_decode_all(&msg.payload))),
            17 if !msg.payload.is_empty() => return Ok(Some(amf_decode_all(&msg.payload[1..]))),
            _ => {}
        }
        if self.bytes_in - self.bytes_acked >= self.window as u64 {
            self.bytes_acked = self.bytes_in;
            let ack = (self.bytes_in as u32).to_be_bytes();
            self.send_raw(2, 3, 0, 0, &ack)?;
        }
        Ok(None)
    }

    fn wait_result(&mut self, txn: f64) -> Result<Vec<Amf>> {
        loop {
            for msg in self.read_messages_blocking()? {
                let Some(cmd) = self.handle_control(&msg)? else { continue };
                let name = cmd.first().and_then(Amf::as_str).unwrap_or("");
                let id = cmd.get(1).and_then(Amf::as_f64).unwrap_or(-1.0);
                if id == txn && name == "_result" {
                    return Ok(cmd);
                }
                if name == "_error" && id == txn {
                    bail!("{}", describe_status(&cmd));
                }
                check_fatal_status(&cmd)?;
            }
        }
    }

    fn wait_publish_start(&mut self) -> Result<()> {
        loop {
            for msg in self.read_messages_blocking()? {
                let Some(cmd) = self.handle_control(&msg)? else { continue };
                check_fatal_status(&cmd)?;
                if status_code(&cmd).is_some_and(|c| c == "NetStream.Publish.Start") {
                    return Ok(());
                }
            }
        }
    }

    /// Drena sin bloquear lo que envíe el servidor (acks, pings, errores).
    pub fn poll_incoming(&mut self) -> Result<()> {
        self.io.socket().set_nonblocking(true)?;
        let mut buf = [0u8; 4096];
        let mut pending = Vec::new();
        let mut result = Ok(());
        loop {
            match self.io.read(&mut buf) {
                Ok(0) => {
                    result = Err(anyhow!("El servidor cerró la conexión"));
                    break;
                }
                Ok(n) => {
                    self.bytes_in += n as u64;
                    match self.reader.feed(&buf[..n]) {
                        Ok(msgs) => pending.extend(msgs),
                        Err(e) => {
                            result = Err(e.into());
                            break;
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    result = Err(e.into());
                    break;
                }
            }
        }
        self.io.socket().set_nonblocking(false)?;
        result?;
        for msg in pending {
            if let Some(cmd) = self.handle_control(&msg)? {
                check_fatal_status(&cmd)?;
            }
        }
        Ok(())
    }

    /// Cierre ordenado (mejor esfuerzo).
    pub fn close(mut self) {
        let key = Amf::str(&self.key.clone());
        let sid = self.stream_id;
        let _ = self.io.socket().set_write_timeout(Some(Duration::from_secs(2)));
        let _ = self.send_command(sid, &[Amf::str("FCUnpublish"), Amf::Number(6.0), Amf::Null, key]);
        let _ = self.send_command(sid, &[Amf::str("deleteStream"), Amf::Number(7.0), Amf::Null, Amf::Number(sid as f64)]);
        if let Transport::Tls(tls) = &mut self.io {
            tls.conn.send_close_notify();
            let _ = tls.flush();
        }
        let _ = self.io.socket().shutdown(std::net::Shutdown::Both);
    }
}

fn status_info(cmd: &[Amf]) -> Option<&Amf> {
    let name = cmd.first().and_then(Amf::as_str)?;
    if name != "onStatus" && name != "_error" {
        return None;
    }
    cmd.iter().skip(2).find(|v| matches!(v, Amf::Object(_) | Amf::EcmaArray(_)))
}

fn status_code(cmd: &[Amf]) -> Option<&str> {
    status_info(cmd)?.get("code")?.as_str()
}

fn describe_status(cmd: &[Amf]) -> String {
    let info = status_info(cmd);
    let code = info.and_then(|i| i.get("code")).and_then(Amf::as_str).unwrap_or("error");
    let desc = info.and_then(|i| i.get("description")).and_then(Amf::as_str).unwrap_or("");
    if desc.is_empty() { code.to_string() } else { format!("{code}: {desc}") }
}

fn check_fatal_status(cmd: &[Amf]) -> Result<()> {
    let name = cmd.first().and_then(Amf::as_str).unwrap_or("");
    if name == "close" {
        bail!("El servidor cerró el stream");
    }
    let Some(info) = status_info(cmd) else { return Ok(()) };
    let level = info.get("level").and_then(Amf::as_str).unwrap_or("");
    let code = info.get("code").and_then(Amf::as_str).unwrap_or("");
    let fatal = level == "error"
        || ["BadName", "Failed", "Rejected", "Denied", "Closed", "InvalidApp"]
            .iter()
            .any(|needle| code.contains(needle));
    if fatal {
        bail!("{}", describe_status(cmd));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_urls() {
        let u = parse_url("rtmps://a.rtmps.youtube.com:443/live2").unwrap();
        assert_eq!((u.tls, u.host.as_str(), u.port, u.app.as_str()), (true, "a.rtmps.youtube.com", 443, "live2"));
        let u = parse_url("rtmp://live.twitch.tv/app/").unwrap();
        assert_eq!((u.tls, u.port, u.app.as_str()), (false, 1935, "app"));
        assert_eq!(u.tc_url, "rtmp://live.twitch.tv:1935/app");
        let u = parse_url("rtmp://127.0.0.1:1936/live/extra").unwrap();
        assert_eq!(u.app, "live/extra");
        assert!(parse_url("http://example.com/x").is_err());
        assert!(parse_url("rtmp:///app").is_err());
    }

    fn roundtrip(ts: u32, len: usize, out_chunk: usize, feed_step: usize) {
        let payload: Vec<u8> = (0..len).map(|i| (i * 7) as u8).collect();
        let mut wire = Vec::new();
        // El emisor anuncia su tamaño de chunk y luego envía el mensaje.
        write_chunks(&mut wire, 2, 1, 0, 0, &(out_chunk as u32).to_be_bytes(), 128);
        write_chunks(&mut wire, 6, 9, 1, ts, &payload, out_chunk);
        let mut reader = ChunkReader::default();
        let mut got = Vec::new();
        for piece in wire.chunks(feed_step) {
            got.extend(reader.feed(piece).unwrap());
        }
        assert_eq!(got.len(), 2);
        assert_eq!(got[1], Message { type_id: 9, stream_id: 1, timestamp: ts, payload });
    }

    #[test]
    fn chunk_roundtrip() {
        roundtrip(40, 10_000, 4096, 1);
        roundtrip(40, 10_000, 4096, 777);
        roundtrip(0, 0, 4096, 5);
        roundtrip(5, 4096, 4096, 4096);
    }

    #[test]
    fn chunk_roundtrip_extended_timestamp() {
        // > 4,6 horas de emisión: timestamps extendidos en todos los chunks.
        roundtrip(0x0100_0000 + 123, 9_000, 4096, 13);
        roundtrip(0xFF_FFFF, 300, 128, 3);
    }

    #[test]
    fn detects_fatal_status() {
        let cmd = vec![
            Amf::str("onStatus"),
            Amf::Number(0.0),
            Amf::Null,
            Amf::Object(vec![
                ("level".into(), Amf::str("error")),
                ("code".into(), Amf::str("NetStream.Publish.BadName")),
                ("description".into(), Amf::str("bad key")),
            ]),
        ];
        let err = check_fatal_status(&cmd).unwrap_err().to_string();
        assert!(err.contains("BadName") && err.contains("bad key"));
        let ok = vec![
            Amf::str("onStatus"),
            Amf::Number(0.0),
            Amf::Null,
            Amf::Object(vec![
                ("level".into(), Amf::str("status")),
                ("code".into(), Amf::str("NetStream.Publish.Start")),
            ]),
        ];
        assert!(check_fatal_status(&ok).is_ok());
        assert_eq!(status_code(&ok), Some("NetStream.Publish.Start"));
    }
}
