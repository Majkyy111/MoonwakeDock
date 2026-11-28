use axum::{extract::connect_info::Connected, serve::IncomingStream};
use dock_agents::secret::{protect, unprotect};
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{ring::default_provider, verify_tls12_signature, verify_tls13_signature, CryptoProvider},
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    ClientConfig, DigitallySignedStruct, ServerConfig, SignatureScheme,
};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    net::SocketAddr,
    path::Path,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const HANDSHAKE: u8 = 0x16;
const HANDSHAKE_WAIT: Duration = Duration::from_secs(10);
const ANSWER_BYTES: u64 = 16 << 20;
const PLAIN_REFUSED: &[u8] = b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nMoonwakeDock answers other PCs over https only.\n";

static OWN: OnceLock<String> = OnceLock::new();

pub trait Wire: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Wire for T {}

fn unusable(why: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_string())
}

pub fn fingerprint(certificate: &[u8]) -> String {
    let hex: String = Sha256::digest(certificate).iter().map(|byte| format!("{byte:02X}")).collect();
    hex.as_bytes().chunks(4).map(|group| std::str::from_utf8(group).unwrap_or_default()).collect::<Vec<_>>().join(" ")
}

fn same(one: &str, other: &str) -> bool {
    let digits = |text: &str| text.chars().filter(char::is_ascii_hexdigit).map(|digit| digit.to_ascii_uppercase()).collect::<String>();
    digits(one).len() == 64 && digits(one) == digits(other)
}

pub fn own_fingerprint() -> Option<&'static str> {
    OWN.get().map(String::as_str)
}

pub fn identity(data_dir: &Path) -> io::Result<Arc<ServerConfig>> {
    let (certificate_file, key_file) = (data_dir.join("tls-cert.der"), data_dir.join("tls-key.bin"));
    let saved = fs::read(&certificate_file).ok().zip(fs::read(&key_file).ok().and_then(|sealed| unprotect(&sealed).ok()));
    let (certificate, key) = match saved {
        Some(pair) => pair,
        None => {
            let made = rcgen::generate_simple_self_signed(vec!["moonwakedock".to_owned()]).map_err(io::Error::other)?;
            let pair = (made.cert.der().to_vec(), made.signing_key.serialize_der());
            fs::write(&key_file, protect(&pair.1)?)?;
            fs::write(&certificate_file, &pair.0)?;
            pair
        }
    };
    let _ = OWN.set(fingerprint(&certificate));
    let config = ServerConfig::builder_with_provider(Arc::new(default_provider())).with_safe_default_protocol_versions().map_err(unusable)?.with_no_client_auth();
    config.with_single_cert(vec![CertificateDer::from(certificate)], PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key))).map(Arc::new).map_err(unusable)
}

pub struct Listener {
    ready: mpsc::Receiver<(Box<dyn Wire>, SocketAddr)>,
    address: SocketAddr,
}

#[derive(Clone, Copy)]
pub struct Peer(pub SocketAddr);

impl Connected<IncomingStream<'_, Listener>> for Peer {
    fn connect_info(stream: IncomingStream<'_, Listener>) -> Self {
        Self(*stream.remote_addr())
    }
}

async fn accepted(stream: TcpStream, remote: SocketAddr, acceptor: TlsAcceptor) -> io::Result<Box<dyn Wire>> {
    let mut first = [0u8; 1];
    if stream.peek(&mut first).await? == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    if first[0] == HANDSHAKE {
        return Ok(Box::new(acceptor.accept(stream).await?));
    }
    if remote.ip().to_canonical().is_loopback() {
        return Ok(Box::new(stream));
    }
    let mut stream = stream;
    let _ = stream.write_all(PLAIN_REFUSED).await;
    Err(unusable("plain http from another PC"))
}

impl Listener {
    pub fn new(listener: TcpListener, config: Arc<ServerConfig>) -> io::Result<Self> {
        let address = listener.local_addr()?;
        let (found, ready) = mpsc::channel(64);
        tokio::spawn(async move {
            loop {
                let Ok((stream, remote)) = listener.accept().await else {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                let (found, acceptor) = (found.clone(), TlsAcceptor::from(config.clone()));
                tokio::spawn(async move {
                    if let Ok(Ok(wire)) = tokio::time::timeout(HANDSHAKE_WAIT, accepted(stream, remote, acceptor)).await {
                        let _ = found.send((wire, remote)).await;
                    }
                });
            }
        });
        Ok(Self { ready, address })
    }
}

impl axum::serve::Listener for Listener {
    type Io = Box<dyn Wire>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.ready.recv().await {
            Some(connection) => connection,
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.address)
    }
}

#[derive(Debug)]
struct Pinned {
    wanted: Option<String>,
    provider: CryptoProvider,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(&self, certificate: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, rustls::Error> {
        match &self.wanted {
            Some(wanted) if !same(wanted, &fingerprint(certificate)) => Err(rustls::Error::General("this PC's certificate changed: compare its fingerprint and add it again".into())),
            _ => Ok(ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(&self, message: &[u8], certificate: &CertificateDer<'_>, signed: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, certificate, signed, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], certificate: &CertificateDer<'_>, signed: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, certificate, signed, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

pub fn address(url: &str) -> io::Result<(bool, String)> {
    let (secure, rest) = match (url.strip_prefix("https://"), url.strip_prefix("http://")) {
        (Some(rest), _) => (true, rest),
        (_, Some(rest)) => (false, rest),
        _ => return Err(unusable("the address starts with https://")),
    };
    let host = rest.trim_end_matches('/');
    let name = host.split(':').next().unwrap_or_default();
    if name.is_empty() || host.contains(['/', '[', ' ']) {
        return Err(unusable("the address looks like https://192.168.1.4:8870"));
    }
    if !secure && !matches!(name, "127.0.0.1" | "localhost") {
        return Err(unusable("other PCs are reached over https only"));
    }
    Ok((secure, if host.contains(':') { host.to_owned() } else { format!("{host}:{}", if secure { 443 } else { 80 }) }))
}

pub enum Pin<'a> {
    Any,
    Exactly(Option<&'a str>),
}

pub async fn connect(url: &str, pin: Pin<'_>) -> io::Result<(Box<dyn Wire>, Option<String>)> {
    let (secure, address) = address(url)?;
    if !secure {
        return Ok((Box::new(TcpStream::connect(&address).await?), None));
    }
    let wanted = match pin {
        Pin::Any => None,
        Pin::Exactly(Some(wanted)) => Some(wanted.to_owned()),
        Pin::Exactly(None) => return Err(unusable("this PC has no fingerprint yet: add it again")),
    };
    let provider = default_provider();
    let config = ClientConfig::builder_with_provider(Arc::new(provider.clone())).with_safe_default_protocol_versions().map_err(unusable)?;
    let config = config.dangerous().with_custom_certificate_verifier(Arc::new(Pinned { wanted, provider })).with_no_client_auth();
    let name = ServerName::try_from(address.rsplit_once(':').map_or(address.as_str(), |(name, _)| name).to_owned()).map_err(unusable)?;
    let stream = TlsConnector::from(Arc::new(config)).connect(name, TcpStream::connect(&address).await?).await.map_err(|error| io::Error::new(error.kind(), error.to_string().replace("unexpected error: ", "")))?;
    let seen = stream.get_ref().1.peer_certificates().and_then(|chain| chain.first()).map(|certificate| fingerprint(certificate));
    Ok((Box::new(stream), seen))
}

pub async fn probe(url: &str, wait: Duration) -> io::Result<Option<String>> {
    tokio::time::timeout(wait, connect(url, Pin::Any)).await.map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?.map(|(_, seen)| seen)
}

pub struct Asked<'a> {
    pub url: &'a str,
    pub token: &'a str,
    pub fingerprint: Option<&'a str>,
    pub method: &'a str,
    pub path: &'a str,
    pub content: Option<(&'a str, &'a [u8])>,
}

pub struct Answer {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

fn answer(raw: &[u8]) -> io::Result<Answer> {
    let end = raw.windows(4).position(|part| part == b"\r\n\r\n").ok_or_else(|| unusable("no answer"))?;
    let head = String::from_utf8_lossy(&raw[..end]);
    let status = head.split_whitespace().nth(1).and_then(|code| code.parse().ok()).ok_or_else(|| unusable("no status"))?;
    let header = |wanted: &str| head.lines().skip(1).filter_map(|line| line.split_once(':')).find(|(name, _)| name.eq_ignore_ascii_case(wanted)).map(|(_, value)| value.trim().to_owned());
    if header("transfer-encoding").is_some_and(|coding| coding.eq_ignore_ascii_case("chunked")) {
        return Err(unusable("a streamed answer cannot be passed on"));
    }
    Ok(Answer { status, content_type: header("content-type"), body: raw[end + 4..].to_vec() })
}

pub async fn request(asked: Asked<'_>, wait: Duration) -> io::Result<Answer> {
    let exchange = async {
        let (mut stream, _) = connect(asked.url, Pin::Exactly(asked.fingerprint)).await?;
        let (kind, body) = asked.content.unwrap_or(("application/json", b""));
        let host = address(asked.url)?.1;
        let head = format!("{} {} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", asked.method, asked.path, asked.token, body.len());
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(body).await?;
        let mut raw = Vec::new();
        let read = stream.take(ANSWER_BYTES).read_to_end(&mut raw).await;
        if raw.is_empty() {
            read?;
        }
        answer(&raw)
    };
    tokio::time::timeout(wait, exchange).await.map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Router};

    #[test]
    fn addresses_allow_plain_http_only_on_this_pc() {
        assert_eq!(address("https://192.168.1.4:8870/").unwrap(), (true, "192.168.1.4:8870".to_owned()));
        assert_eq!(address("https://minipc").unwrap(), (true, "minipc:443".to_owned()));
        assert_eq!(address("http://127.0.0.1:8871").unwrap(), (false, "127.0.0.1:8871".to_owned()));
        assert_eq!(address("http://localhost").unwrap(), (false, "localhost:80".to_owned()));
        for bad in ["http://192.168.1.4:8870", "192.168.1.4:8870", "https://", "https://a/b", "https://[::1]:1", "ftp://a"] {
            assert!(address(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn answers_are_split_by_bytes() {
        let read = answer(b"HTTP/1.1 201 Created\r\ncontent-type: image/png\r\ncontent-length: 3\r\n\r\n\x89P\r").unwrap();
        assert_eq!((read.status, read.content_type.as_deref(), read.body.as_slice()), (201, Some("image/png"), &b"\x89P\r"[..]));
        assert!(answer(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n").is_err());
        assert!(answer(b"nonsense").is_err());
    }

    #[tokio::test]
    async fn the_same_port_serves_tls_to_a_pinned_client_and_plain_http_to_this_pc() {
        let data = tempfile::tempdir().unwrap();
        let config = identity(data.path()).unwrap();
        let own = own_fingerprint().unwrap().to_owned();
        assert_eq!(own.len(), 79);
        let sealed = fs::read(data.path().join("tls-key.bin")).unwrap();
        let key = unprotect(&sealed).unwrap();
        assert!(!sealed.windows(key.len()).any(|part| part == key));
        identity(data.path()).unwrap();
        assert_eq!(fingerprint(&fs::read(data.path().join("tls-cert.der")).unwrap()), own);

        let listener = Listener::new(TcpListener::bind("127.0.0.1:0").await.unwrap(), config).unwrap();
        let port = listener.address.port();
        let router = Router::new().route("/echo", post(|peer: axum::extract::ConnectInfo<Peer>, body: String| async move { format!("{}:{body}", peer.0 .0.ip()) }));
        tokio::spawn(async move { axum::serve(listener, router.into_make_service_with_connect_info::<Peer>()).await });

        let (secure, plain) = (format!("https://127.0.0.1:{port}"), format!("http://127.0.0.1:{port}"));
        let wait = Duration::from_secs(5);
        assert_eq!(probe(&secure, wait).await.unwrap().as_deref(), Some(own.as_str()));
        assert_eq!(probe(&plain, wait).await.unwrap(), None);
        let ask = |url, fingerprint| request(Asked { url, token: "t", fingerprint, method: "POST", path: "/echo", content: Some(("text/plain", "žluť".as_bytes())) }, wait);
        let compact = own.to_lowercase().replace(' ', "");
        for (url, pinned) in [(&secure, Some(own.as_str())), (&secure, Some(compact.as_str())), (&plain, None)] {
            let read = ask(url, pinned).await.unwrap();
            assert_eq!((read.status, String::from_utf8(read.body).unwrap()), (200, "127.0.0.1:žluť".to_owned()));
        }
        let other = fingerprint(b"another certificate");
        assert!(ask(&secure, Some(&other)).await.err().unwrap().to_string().contains("certificate changed"));
        assert!(ask(&secure, None).await.err().unwrap().to_string().contains("no fingerprint"));
    }
}
