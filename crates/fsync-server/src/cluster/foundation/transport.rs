//! Best-effort LIVE fanout. A new, memory-only TLS identity is generated
//! for every admission. The only trusted certificates are those announced
//! in the transactional replica directory. No broker, durable queue or
//! external certificate authority is involved.

use super::{
    Admission, AppState, Bytes, Instant, Peer, Pending, SECOND, dropped, io, mpsc, timeout, watch,
};
use crate::store::foundation::MAX_NODES;
use rustls::{
    ClientConfig, RootCertStore, ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName},
    server::WebPkiClientVerifier,
};
use std::{collections::HashMap, net::SocketAddr, sync::Arc};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Semaphore, broadcast},
    task::{AbortHandle, JoinSet},
};
use tokio_rustls::{TlsAcceptor, TlsConnector, client::TlsStream};

const NAME: &str = "sync-replica.invalid";
const MAX_FRAME: usize = 70_000;

pub(super) struct Transport {
    addr: SocketAddr,
    listener: TcpListener,
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

fn failed<E>(_: E) -> io::Error {
    io::Error::other("private LIVE transport unavailable")
}

impl Transport {
    pub(super) async fn bind(addr: SocketAddr) -> io::Result<Self> {
        let listener = TcpListener::bind(addr).await.map_err(failed)?;
        let identity = rcgen::generate_simple_self_signed(vec![NAME.to_owned()]).map_err(failed)?;
        Ok(Self {
            addr,
            listener,
            cert: identity.cert.der().clone(),
            key: PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der()).into(),
        })
    }
    pub(super) fn endpoint(&self) -> (SocketAddr, Vec<u8>) {
        (self.addr, self.cert.to_vec())
    }

    fn server(&self, peers: &[Peer]) -> io::Result<Option<TlsAcceptor>> {
        if peers.is_empty() {
            return Ok(None);
        }
        let mut trust = RootCertStore::empty();
        for peer in peers {
            trust
                .add(CertificateDer::from(peer.certificate.clone()))
                .map_err(failed)?;
        }
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let verifier =
            WebPkiClientVerifier::builder_with_provider(Arc::new(trust), provider.clone())
                .build()
                .map_err(failed)?;
        let config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(failed)?
            .with_client_cert_verifier(verifier)
            .with_single_cert(vec![self.cert.clone()], self.key.clone_key())
            .map_err(failed)?;
        Ok(Some(TlsAcceptor::from(Arc::new(config))))
    }

    fn client(&self, peer: &Peer) -> io::Result<TlsConnector> {
        let mut pinned = RootCertStore::empty();
        pinned
            .add(CertificateDer::from(peer.certificate.clone()))
            .map_err(failed)?;
        let config = ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(failed)?
        .with_root_certificates(pinned)
        .with_client_auth_cert(vec![self.cert.clone()], self.key.clone_key())
        .map_err(failed)?;
        Ok(TlsConnector::from(Arc::new(config)))
    }

    pub(super) async fn run(
        self,
        state: &AppState,
        a: &Admission,
        mut peers: watch::Receiver<Arc<Vec<Peer>>>,
        input: mpsc::Sender<Pending>,
    ) -> io::Result<()> {
        let limit = Arc::new(Semaphore::new(MAX_NODES * 2));
        let mut jobs = JoinSet::new();
        let mut outputs: HashMap<i32, (Peer, AbortHandle)> = HashMap::new();
        loop {
            let members = peers.borrow_and_update().clone();
            let server = self.server(&members)?;
            outputs.retain(|_, (peer, job)| {
                if !members.contains(peer) || job.is_finished() {
                    job.abort();
                    false
                } else {
                    true
                }
            });
            for peer in members.iter() {
                if outputs.contains_key(&peer.id) {
                    continue;
                }
                let tls = self.client(peer)?;
                let handle = jobs.spawn(send(state.clone(), peer.clone(), tls, a.live.subscribe()));
                outputs.insert(peer.id, (peer.clone(), handle));
            }
            loop {
                tokio::select! {
                    biased;
                    result=peers.changed()=>{result.map_err(failed)?;break;}
                    Some(result)=jobs.join_next(), if !jobs.is_empty()=> {
                        if result.is_err_and(|e|e.is_panic()){return Err(failed(()));}
                    }
                    conn=self.listener.accept()=>{
                        let Ok((stream, _)) = conn else {
                            // LIVE is best effort. A transient accept error
                            // must not invalidate the durable session.
                            tracing::warn!("private LIVE accept deferred");
                            tokio::time::sleep(SECOND/10).await;
                            continue;
                        };
                        let Some(tls)=server.clone() else { continue };
                        let Ok(slot)=limit.clone().try_acquire_owned() else {continue};
                        let peers=peers.clone();
                        let input=input.clone();
                        let state=state.clone();
                        jobs.spawn(async move {
                            let _slot=slot;
                            let _=receive(&state,stream,tls,peers,input).await;
                        });
                    }
                }
            }
        }
    }
}

async fn receive(
    state: &AppState,
    stream: TcpStream,
    tls: TlsAcceptor,
    mut peers: watch::Receiver<Arc<Vec<Peer>>>,
    input: mpsc::Sender<Pending>,
) -> io::Result<()> {
    let mut stream = timeout(SECOND * 3, tls.accept(stream))
        .await
        .map_err(failed)??;
    let cert = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|v| v.first())
        .ok_or_else(|| failed(()))?
        .clone();
    let id = peers
        .borrow()
        .iter()
        .find(|p| p.certificate == cert.as_ref())
        .ok_or_else(|| failed(()))?
        .id;
    loop {
        // Revoke idle sockets too. wait_for completes only on retirement,
        // so changes to unrelated peers cannot discard a partial length.
        let len = tokio::select! {
            biased;
            _ = peers.wait_for(|set| !set.iter().any(|p| p.id == id && p.certificate == cert.as_ref())) => return Err(failed(())),
            result = stream.read_u32() => result? as usize,
        };
        if !(28..=MAX_FRAME).contains(&len) {
            return Err(failed(()));
        }
        let at = Instant::now();
        let mut frame = vec![0; len];
        timeout(SECOND, stream.read_exact(&mut frame))
            .await
            .map_err(failed)??;
        if !frame.starts_with(&id.to_be_bytes())
            || !peers
                .borrow()
                .iter()
                .any(|p| p.id == id && p.certificate == cert.as_ref())
        {
            return Err(failed(()));
        }
        if input.try_send((at, Bytes::from(frame))).is_err() {
            dropped(state, 1);
        }
    }
}

async fn connect(peer: &Peer, tls: &TlsConnector) -> io::Result<TlsStream<TcpStream>> {
    let stream = TcpStream::connect(peer.addr).await?;
    stream.set_nodelay(true)?;
    let tls = tls
        .connect(ServerName::try_from(NAME).map_err(failed)?, stream)
        .await?;
    if tls
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|v| v.first())
        .map(AsRef::as_ref)
        != Some(peer.certificate.as_slice())
    {
        return Err(failed(()));
    }
    Ok(tls)
}

async fn send(state: AppState, peer: Peer, tls: TlsConnector, mut rx: broadcast::Receiver<Bytes>) {
    let mut connection = None;
    loop {
        let frame = match rx.recv().await {
            Ok(frame) => frame,
            Err(broadcast::error::RecvError::Lagged(n)) => {
                dropped(&state, n);
                continue;
            }
            Err(_) => return,
        };
        let write = async {
            let socket = match &mut connection {
                Some(stream) => stream,
                None => connection.insert(connect(&peer, &tls).await?),
            };
            socket.write_u32(frame.len() as u32).await?;
            socket.write_all(&frame).await?;
            socket.flush().await
        };
        if !matches!(timeout(SECOND, write).await, Ok(Ok(()))) {
            connection = None;
            dropped(&state, 1);
            tokio::time::sleep(SECOND / 4).await;
        }
    }
}
