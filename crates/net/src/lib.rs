//! QUIC transport shared by the Mac host (server) and the Frame client.
//!
//! - One bidirectional stream carries control messages (`proto::ClientMsg` / `proto::HostMsg`),
//!   each framed as a u32 little-endian length + postcard bytes.
//! - Video travels in unreliable datagrams (`proto::chunk_frame` / `proto::Reassembler`).
//!
//! Security: the host uses a self-signed certificate. The client does not verify it yet; it
//! only connects on the local network. Pairing with a PIN and certificate pinning (milestone 4)
//! replace this.

// rustls marks the ring provider deprecated (no post-quantum key exchange); fine on a LAN for
// now, and it avoids aws-lc-rs's C build on the Frame.
#![allow(deprecated)]

pub mod pace;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use proto::{decode, encode};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};

pub const ALPN: &[u8] = b"frame-display/1";
/// Room for the datagram header inside a typical 1350-byte QUIC datagram.
pub const VIDEO_PAYLOAD: usize = 1150;

/// Room for a few large keyframes; `pace` keeps it far emptier than this.
const SEND_BUFFER: usize = 4 << 20;

/// The link's state, for `pace::Pacer`.
pub fn link(conn: &quinn::Connection) -> pace::Link {
    let p = conn.stats().path;
    pace::Link {
        queued: SEND_BUFFER.saturating_sub(conn.datagram_send_buffer_space()),
        rtt: p.rtt,
        min_rtt: p.min_rtt,
        sent: p.sent_packets,
        lost: p.lost_packets,
    }
}

fn transport() -> quinn::TransportConfig {
    let mut t = quinn::TransportConfig::default();
    t.keep_alive_interval(Some(Duration::from_millis(500)));
    t.max_idle_timeout(Some(Duration::from_secs(8).try_into().unwrap()));
    t.datagram_receive_buffer_size(Some(16 << 20));
    t.datagram_send_buffer_size(SEND_BUFFER);
    t
}

/// Host side: listen for the Frame.
pub fn server(bind: SocketAddr) -> Result<quinn::Endpoint> {
    let cert = rcgen::generate_simple_self_signed(vec!["frame-display".into()])?;
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(cert.signing_key.serialize_der().into());
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .with_no_client_auth()
    .with_single_cert(vec![cert.cert.der().clone()], key)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    cfg.transport_config(Arc::new(transport()));
    Ok(quinn::Endpoint::server(cfg, bind)?)
}

/// Client side: connect to the host.
pub async fn connect(addr: SocketAddr) -> Result<quinn::Connection> {
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(AcceptAny))
    .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut cfg = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    cfg.transport_config(Arc::new(transport()));
    let bind: SocketAddr = if addr.is_ipv6() {
        "[::]:0".parse()?
    } else {
        "0.0.0.0:0".parse()?
    };
    let mut ep = quinn::Endpoint::client(bind)?;
    ep.set_default_client_config(cfg);
    let conn = ep
        .connect(addr, "frame-display")?
        .await
        .with_context(|| format!("connect to {addr}"))?;
    Ok(conn)
}

/// Largest payload that fits in one datagram on this connection.
pub fn video_payload(conn: &quinn::Connection) -> usize {
    conn.max_datagram_size()
        .map(|m| m.saturating_sub(40).min(VIDEO_PAYLOAD))
        .unwrap_or(VIDEO_PAYLOAD)
        .max(256)
}

pub async fn send_msg<T: serde::Serialize>(s: &mut quinn::SendStream, msg: &T) -> Result<()> {
    let b = encode(msg)?;
    s.write_all(&(b.len() as u32).to_le_bytes()).await?;
    s.write_all(&b).await?;
    Ok(())
}

pub async fn recv_msg<T: for<'a> serde::Deserialize<'a>>(r: &mut quinn::RecvStream) -> Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await?;
    let n = u32::from_le_bytes(len) as usize;
    if n > 1 << 20 {
        bail!("control message too large ({n} bytes)");
    }
    let mut b = vec![0; n];
    r.read_exact(&mut b).await?;
    decode(&b)
}

#[derive(Debug)]
struct AcceptAny;

impl rustls::client::danger::ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn control_and_video_roundtrip() {
        let ep = server("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = ep.local_addr().unwrap();
        let host = tokio::spawn(async move {
            let conn = ep.accept().await.unwrap().await.unwrap();
            let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
            let hello: proto::ClientMsg = recv_msg(&mut rx).await.unwrap();
            assert!(matches!(hello, proto::ClientMsg::Hello { .. }));
            send_msg(
                &mut tx,
                &proto::HostMsg::Welcome {
                    version: proto::PROTOCOL_VERSION,
                    host_name: "mac".into(),
                },
            )
            .await
            .unwrap();
            let data: Vec<u8> = (0..20_000u32).map(|i| (i * 7) as u8).collect();
            for d in proto::chunk_frame(0, 1, true, 0, &data, video_payload(&conn)) {
                conn.send_datagram(d.into()).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        });
        let conn = connect(addr).await.unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        send_msg(
            &mut tx,
            &proto::ClientMsg::Hello {
                version: 1,
                device_name: "frame".into(),
                decoders: vec![proto::Codec::Hevc],
            },
        )
        .await
        .unwrap();
        let w: proto::HostMsg = recv_msg(&mut rx).await.unwrap();
        assert!(matches!(w, proto::HostMsg::Welcome { .. }));
        let mut r = proto::Reassembler::default();
        let frame = loop {
            let d = conn.read_datagram().await.unwrap();
            let (h, p) = proto::decode_video(&d).unwrap();
            if let Some(f) = r.push(h, p) {
                break f;
            }
        };
        assert_eq!(frame.data.len(), 20_000);
        host.await.unwrap();
    }
}
