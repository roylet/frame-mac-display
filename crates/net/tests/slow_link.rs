//! Three busy screens over a real QUIC connection through a relay that only carries 10 Mbit/s:
//! how old the video is when it arrives, with and without pacing.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use net::pace::Pacer;
use tokio::net::UdpSocket;

const LINK_BPS: f64 = 10e6;
/// What the relay (a router) queues before it drops packets.
const ROUTER_QUEUE: Duration = Duration::from_millis(100);
const QUALITY: u32 = 20_000_000;
const SCREENS: usize = 3;
const FOCUS: usize = 1;
const RUN: Duration = Duration::from_secs(8);
/// Left out of the results: the pacer finding the link's speed.
const SETTLE: Duration = Duration::from_secs(4);

/// Forwards UDP to `host`, its answers (the video) slowed to `LINK_BPS`.
async fn relay(host: SocketAddr) -> SocketAddr {
    let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let back = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    back.connect(host).await.unwrap();
    let addr = front.local_addr().unwrap();
    let (peer_tx, peer_rx) = tokio::sync::watch::channel(None);
    let (f, b) = (front.clone(), back.clone());
    tokio::spawn(async move {
        let mut buf = [0u8; 65536];
        while let Ok((n, from)) = f.recv_from(&mut buf).await {
            let _ = peer_tx.send(Some(from));
            let _ = b.send(&buf[..n]).await;
        }
    });
    let (q_tx, mut q_rx) = tokio::sync::mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    tokio::spawn(async move {
        while let Some((at, p)) = q_rx.recv().await {
            tokio::time::sleep_until(at.into()).await;
            let peer = *peer_rx.borrow();
            if let Some(peer) = peer {
                let _ = front.send_to(&p, peer).await;
            }
        }
    });
    tokio::spawn(async move {
        let mut buf = [0u8; 65536];
        let mut free = Instant::now();
        while let Ok(n) = back.recv(&mut buf).await {
            let now = Instant::now();
            free = free.max(now);
            if free - now > ROUTER_QUEUE {
                continue;
            }
            free += Duration::from_secs_f64(n as f64 * 8.0 / LINK_BPS);
            let _ = q_tx.send((free, buf[..n].to_vec()));
        }
    });
    addr
}

/// Median and 95th percentile age (ms) of the looked-at screen's frames, and how many came.
async fn run(paced: bool) -> (f64, f64, usize) {
    let ep = net::server("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = relay(ep.local_addr().unwrap()).await;
    let t0 = Instant::now();
    let host = tokio::spawn(async move {
        let conn = ep.accept().await.unwrap().await.unwrap();
        let mut pacer = Pacer::new(QUALITY, SCREENS, Instant::now());
        let mut no = 0u32;
        let mut next = [Instant::now(); SCREENS];
        let mut tick = tokio::time::interval(Duration::from_millis(5));
        while t0.elapsed() < RUN {
            tick.tick().await;
            let now = Instant::now();
            pacer.update(now, net::link(&conn));
            for (s, next) in next.iter_mut().enumerate() {
                let share = pacer.share(s, Some(FOCUS));
                let queued = net::link(&conn).queued;
                if now < *next || paced && pacer.hold(s, Some(FOCUS), queued) {
                    continue;
                }
                let every = Duration::from_micros(16_667);
                *next = now
                    + if paced {
                        every.max(share.interval)
                    } else {
                        every
                    };
                let bps = if paced { share.bitrate } else { QUALITY };
                let data = vec![0u8; bps as usize / 8 / 60];
                no += 1;
                let us = t0.elapsed().as_micros() as u64;
                for d in proto::chunk_frame(s as u32, no, false, us, &data, 1150) {
                    let _ = conn.send_datagram(d.into());
                }
            }
        }
        conn
    });
    let conn = net::connect(addr).await.unwrap();
    let mut parts: HashMap<u32, proto::Reassembler> = HashMap::new();
    let mut ages = Vec::new();
    while let Ok(Ok(d)) = tokio::time::timeout_at((t0 + RUN).into(), conn.read_datagram()).await {
        let (h, p) = proto::decode_video(&d).unwrap();
        if let Some(f) = parts.entry(h.display).or_default().push(h, p)
            && h.display == FOCUS as u32
            && t0.elapsed() > SETTLE
        {
            ages.push((t0.elapsed().as_micros() as u64 - f.hdr.capture_us) as f64 / 1e3);
        }
    }
    drop(host.await.unwrap());
    ages.sort_by(f64::total_cmp);
    let at = |q: f64| ages.get((ages.len() as f64 * q) as usize).copied();
    (
        at(0.5).unwrap_or(f64::INFINITY),
        at(0.95).unwrap_or(f64::INFINITY),
        ages.len(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pacing_keeps_video_fresh_on_a_slow_link() {
    let (old, new) = tokio::join!(run(false), run(true));
    eprintln!(
        "without pacing: median {:.0} ms, p95 {:.0} ms, {} frames",
        old.0, old.1, old.2
    );
    eprintln!(
        "with pacing:    median {:.0} ms, p95 {:.0} ms, {} frames",
        new.0, new.1, new.2
    );
    // generous, for busy machines
    assert!(new.0 < 250.0, "median age {:.0} ms", new.0);
    assert!(new.2 > 60, "only {} frames", new.2);
    assert!(new.0 < old.0 / 2.0);
}
