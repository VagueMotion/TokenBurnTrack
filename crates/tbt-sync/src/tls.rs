use std::fmt;
use std::io::{Read, Write};
use std::sync::Arc;

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, OtherError,
    RootCertStore, SignatureScheme, StreamOwned,
};
use sha2::{Digest, Sha256};
use ureq::http::Uri;
use ureq::http::uri::Authority;
use ureq::unversioned::transport::{
    Buffers, ConnectProxyConnector, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout,
    RustlsConnector, TcpConnector, Transport, TransportAdapter,
};

#[derive(Debug, thiserror::Error)]
#[error("untrusted certificate {0}")]
struct Untrusted(String);

pub(crate) fn untrusted(e: &ureq::Error) -> Option<String> {
    let ureq::Error::Io(e) = e else {
        return None;
    };
    match e.get_ref()?.downcast_ref()? {
        rustls::Error::InvalidCertificate(CertificateError::Other(OtherError(e))) => {
            e.downcast_ref().map(|Untrusted(f)| f.clone())
        }
        _ => None,
    }
}

fn fingerprint(certificate: &[u8]) -> String {
    let pairs: Vec<String> = Sha256::digest(certificate)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect();
    pairs.join(":")
}

pub(crate) fn connector(base: &str, trusted: Option<&str>) -> impl Connector {
    let server = base
        .parse::<Uri>()
        .ok()
        .and_then(|u| u.authority().cloned());
    ().chain(ConnectProxyConnector::default())
        .chain(TcpConnector::default())
        .chain(ServerConnector {
            server,
            config: client_config(trusted),
        })
        .chain(RustlsConnector::default())
}

fn client_config(trusted: Option<&str>) -> Arc<ClientConfig> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let public = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .build()
        .expect("root certificates");
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("default TLS versions")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Verifier {
            public,
            trusted: trusted.map(str::to_owned),
        }))
        .with_no_client_auth();
    Arc::new(config)
}

#[derive(Debug)]
struct Verifier {
    public: Arc<WebPkiServerVerifier>,
    trusted: Option<String>,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.public
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
            .or_else(|_| {
                let found = fingerprint(end_entity);
                match self.trusted.as_ref() == Some(&found) {
                    true => Ok(ServerCertVerified::assertion()),
                    false => {
                        let error = OtherError(Arc::new(Untrusted(found)));
                        Err(CertificateError::Other(error).into())
                    }
                }
            })
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.public.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.public.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.public.supported_verify_schemes()
    }
}

#[derive(Debug)]
struct ServerConnector {
    server: Option<Authority>,
    config: Arc<ClientConfig>,
}

impl<In: Transport> Connector<In> for ServerConnector {
    type Out = Either<In, TlsTransport>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        let Some(transport) = chained else {
            return Ok(None);
        };
        let is_server = details.uri.authority() == self.server.as_ref();
        if !details.needs_tls() || transport.is_tls() || !is_server {
            return Ok(Some(Either::A(transport)));
        }
        let host = details.uri.host().unwrap_or_default();
        let name = ServerName::try_from(host.trim_matches(['[', ']']))
            .map_err(|_| ureq::Error::Tls("invalid server name"))?
            .to_owned();
        let mut conn = ClientConnection::new(self.config.clone(), name)?;
        let mut sock = TransportAdapter::new(transport.boxed(), details.current_time.clone());
        sock.set_timeout(details.timeout);
        conn.complete_io(&mut sock)?;
        Ok(Some(Either::B(TlsTransport {
            buffers: LazyBuffers::new(
                details.config.input_buffer_size(),
                details.config.output_buffer_size(),
            ),
            stream: StreamOwned::new(conn, sock),
        })))
    }
}

struct TlsTransport {
    buffers: LazyBuffers,
    stream: StreamOwned<ClientConnection, TransportAdapter>,
}

impl fmt::Debug for TlsTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsTransport").finish_non_exhaustive()
    }
}

impl Transport for TlsTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.stream.sock.set_timeout(timeout);
        self.stream.write_all(&self.buffers.output()[..amount])?;
        self.stream.flush()?;
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.stream.sock.set_timeout(timeout);
        let amount = self.stream.read(self.buffers.input_append_buf())?;
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }

    fn is_open(&mut self) -> bool {
        self.stream.sock.get_mut().is_open()
    }

    fn is_tls(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    use rustls::{ServerConfig, ServerConnection};
    use ureq::unversioned::resolver::DefaultResolver;
    use ureq::{Agent, Proxy};

    use super::*;

    fn error_through(proxy_scheme: &str) -> (ureq::Error, String) {
        let made = rcgen::generate_simple_self_signed(["proxy.test".to_owned()]).unwrap();
        let known = fingerprint(made.cert.der());
        let key = made.signing_key.serialize_der().try_into().unwrap();
        let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![made.cert.der().clone()], key)
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = format!("{proxy_scheme}://{}", listener.local_addr().unwrap());
        let tunnel = proxy_scheme == "http";
        std::thread::spawn(move || {
            let mut stream = BufReader::new(listener.accept().unwrap().0);
            if tunnel {
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    stream.read_line(&mut head).unwrap();
                }
                let answer = b"HTTP/1.1 200 OK\r\n\r\n";
                stream.get_mut().write_all(answer).unwrap();
            }
            let mut conn = ServerConnection::new(Arc::new(config)).unwrap();
            let _ = conn.complete_io(stream.get_mut());
        });
        let base = "https://127.0.0.1:1";
        let config = Agent::config_builder()
            .proxy(Some(Proxy::new(&proxy).unwrap()))
            .build();
        let agent = Agent::with_parts(config, connector(base, None), DefaultResolver::default());
        (agent.get(base).call().unwrap_err(), known)
    }

    #[test]
    fn a_proxy_certificate_is_never_offered() {
        let (error, server) = error_through("http");
        assert_eq!(untrusted(&error), Some(server));
        let (error, _) = error_through("https");
        assert_eq!(untrusted(&error), None);
        assert!(error.to_string().contains("invalid peer certificate"));
    }

    #[test]
    fn fingerprints_are_uppercase_pairs() {
        assert_eq!(
            fingerprint(b""),
            "E3:B0:C4:42:98:FC:1C:14:9A:FB:F4:C8:99:6F:B9:24:\
             27:AE:41:E4:64:9B:93:4C:A4:95:99:1B:78:52:B8:55"
        );
    }
}
