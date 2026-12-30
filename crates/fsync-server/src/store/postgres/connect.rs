//! Find the writable primary among several addresses.
//!
//! The driver tries the hosts of a URL and the addresses of a name one after the other,
//! and its connect timeout only covers TCP. One address that never answers can then use
//! up the whole deadline although the primary is next in the list. Here each further
//! address starts after a short pause, while the earlier ones keep their chance.

use futures_util::{StreamExt, stream::FuturesUnordered};
use std::{collections::VecDeque, time::Duration};
use tokio::time::{sleep, timeout};
use tokio_postgres::{
    Client, Socket,
    config::{Host, LoadBalanceHosts},
    tls::MakeTlsConnect,
};

use super::{MakeRustlsConnect, PgConfig, SqlState, StoreError, db_error};

/// Head start of each address over the next one.
const STAGGER: Duration = Duration::from_millis(250);

type Stream = <MakeRustlsConnect as MakeTlsConnect<Socket>>::Stream;
type Wire = tokio_postgres::Connection<Socket, Stream>;

/// No address led to a writable primary in time.
#[derive(Debug, Default)]
pub(crate) struct Unreachable {
    /// At least one server answered that it has no connection left.
    pub full: bool,
    error: Option<tokio_postgres::Error>,
}

impl Unreachable {
    fn note(&mut self, error: tokio_postgres::Error) {
        self.full |= error.code() == Some(&SqlState::TOO_MANY_CONNECTIONS);
        // The answer of a server says more than an address that refuses connections.
        if error.code().is_some() || self.error.as_ref().is_none_or(|e| e.code().is_none()) {
            self.error = Some(error);
        }
    }

    pub fn into_store_error(self) -> StoreError {
        self.error.map_or(StoreError::Interrupted, db_error)
    }
}

/// Connect within `limit`, which includes name resolution, TLS and authentication.
pub(crate) async fn connect(
    (config, tls): &(PgConfig, MakeRustlsConnect),
    limit: Duration,
) -> Result<(Client, Wire), Unreachable> {
    let mut failed = Unreachable::default();
    match timeout(limit, race(config, tls, &mut failed)).await {
        Ok(Some(session)) => Ok(session),
        _ => Err(failed),
    }
}

enum Step {
    Found(Vec<PgConfig>),
    Connected(Box<(Client, Wire)>),
    /// Without an error if the name did not resolve.
    Failed(Option<tokio_postgres::Error>),
}

async fn race(
    config: &PgConfig,
    tls: &MakeRustlsConnect,
    failed: &mut Unreachable,
) -> Option<(Client, Wire)> {
    let mut waiting = hosts(config);
    let mut running = FuturesUnordered::new();
    loop {
        if let Some(next) = waiting.pop_front() {
            running.push(attempt(next, tls.clone()));
        } else if running.is_empty() {
            return None;
        }
        // A failure starts the next address at once.
        tokio::select! {
            biased;
            Some(step) = running.next() => match step {
                Step::Connected(session) => return Some(*session),
                Step::Found(addresses) => {
                    for address in addresses.into_iter().rev() {
                        waiting.push_front(address);
                    }
                }
                Step::Failed(Some(error)) => failed.note(error),
                Step::Failed(None) => {}
            },
            () = sleep(STAGGER), if !waiting.is_empty() => {}
        }
    }
}

/// Resolve a host, or connect once its address is known.
async fn attempt(target: PgConfig, tls: MakeRustlsConnect) -> Step {
    if let ([Host::Tcp(name)], [], [port]) = (
        target.get_hosts(),
        target.get_hostaddrs(),
        target.get_ports(),
    ) {
        let Ok(found) = tokio::net::lookup_host((name.as_str(), *port)).await else {
            return Step::Failed(None);
        };
        let mut addresses: Vec<_> = found
            .map(|address| {
                let mut target = target.clone();
                target.hostaddr(address.ip());
                target
            })
            .collect();
        shuffle(&target, &mut addresses);
        return Step::Found(addresses);
    }
    match target.connect(tls).await {
        Ok(session) => Step::Connected(Box::new(session)),
        Err(error) => Step::Failed(Some(error)),
    }
}

/// One configuration per host, in the order to try them.
fn hosts(config: &PgConfig) -> VecDeque<PgConfig> {
    let (names, ports) = (config.get_hosts(), config.get_ports());
    let mut targets: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(i, host)| {
            let mut target = options(config);
            match host {
                Host::Tcp(name) => target.host(name),
                #[cfg(unix)]
                Host::Unix(path) => target.host_path(path),
            };
            if let Some(address) = config.get_hostaddrs().get(i) {
                target.hostaddr(*address);
            }
            target.port(*ports.get(i).or(ports.first()).unwrap_or(&5432));
            target
        })
        .collect();
    shuffle(config, &mut targets);
    targets.into()
}

fn shuffle(config: &PgConfig, targets: &mut [PgConfig]) {
    if config.get_load_balance_hosts() == LoadBalanceHosts::Random {
        for i in (1..targets.len()).rev() {
            let j = crate::ids::random_u64().unwrap_or(0) % (i as u64 + 1);
            targets.swap(i, j as usize);
        }
    }
}

/// Everything except the addresses. The driver cannot remove a host again.
fn options(config: &PgConfig) -> PgConfig {
    let mut copy = PgConfig::new();
    if let Some(user) = config.get_user() {
        copy.user(user);
    }
    if let Some(password) = config.get_password() {
        copy.password(password);
    }
    if let Some(name) = config.get_dbname() {
        copy.dbname(name);
    }
    if let Some(options) = config.get_options() {
        copy.options(options);
    }
    if let Some(name) = config.get_application_name() {
        copy.application_name(name);
    }
    if let Some(limit) = config.get_connect_timeout() {
        copy.connect_timeout(*limit);
    }
    if let Some(limit) = config.get_tcp_user_timeout() {
        copy.tcp_user_timeout(*limit);
    }
    if let Some(interval) = config.get_keepalives_interval() {
        copy.keepalives_interval(interval);
    }
    if let Some(retries) = config.get_keepalives_retries() {
        copy.keepalives_retries(retries);
    }
    copy.keepalives(config.get_keepalives())
        .keepalives_idle(config.get_keepalives_idle())
        .ssl_mode(config.get_ssl_mode())
        .ssl_negotiation(config.get_ssl_negotiation())
        .target_session_attrs(config.get_target_session_attrs())
        .channel_binding(config.get_channel_binding())
        .load_balance_hosts(config.get_load_balance_hosts());
    copy
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::store::DatabaseConfig;
    use std::time::Instant;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// How a scripted server treats every connection.
    #[derive(Clone, Copy)]
    pub(in crate::store::postgres) enum Reply {
        /// The kernel accepts, but nobody ever answers.
        Silent,
        /// No connection slot is left.
        Full,
        Standby,
        Primary(Duration),
    }

    /// Start a loopback server that knows just enough of the protocol to be found.
    pub(in crate::store::postgres) async fn server(reply: Reply) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut open = Vec::new();
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                if matches!(reply, Reply::Silent) {
                    open.push(stream);
                    continue;
                }
                tokio::spawn(async move {
                    let n = stream.read_u32().await.unwrap() as usize;
                    stream.read_exact(&mut vec![0; n - 4]).await.unwrap();
                    let read_only = match reply {
                        Reply::Full => {
                            let error = message(b'E', b"SFATAL\0VFATAL\0C53300\0Mfull\0\0");
                            stream.write_all(&error).await.unwrap();
                            return;
                        }
                        Reply::Primary(delay) => {
                            sleep(delay).await;
                            &b"off"[..]
                        }
                        _ => b"on",
                    };
                    let ready = message(b'Z', b"I");
                    let name = message(b'S', format!("port\0{port}\0").as_bytes());
                    let start = [message(b'R', &[0; 4]), name, ready.clone()].concat();
                    stream.write_all(&start).await.unwrap();
                    // SHOW transaction_read_only
                    assert_eq!(stream.read_u8().await.unwrap(), b'Q');
                    let n = stream.read_u32().await.unwrap() as usize;
                    stream.read_exact(&mut vec![0; n - 4]).await.unwrap();
                    let column = [b"\0\x01ro\0", &[0; 6][..], &25u32.to_be_bytes(), &[0; 8]];
                    let length = (read_only.len() as u32).to_be_bytes();
                    let answer = [
                        message(b'T', &column.concat()),
                        message(b'D', &[b"\0\x01", &length[..], read_only].concat()),
                        message(b'C', b"SHOW\0"),
                        ready,
                    ];
                    stream.write_all(&answer.concat()).await.unwrap();
                    let _ = stream.read_to_end(&mut Vec::new()).await;
                });
            }
        });
        port
    }

    fn message(kind: u8, body: &[u8]) -> Vec<u8> {
        let length = (body.len() as u32 + 4).to_be_bytes();
        [&[kind], &length[..], body].concat()
    }

    pub(in crate::store::postgres) fn listing(ports: &[u16]) -> DatabaseConfig {
        let hosts: Vec<_> = ports.iter().map(|p| format!("127.0.0.1:{p}")).collect();
        DatabaseConfig {
            url: Some(format!(
                "postgresql://app@{}/sync?sslmode=disable",
                hosts.join(",")
            )),
            ..Default::default()
        }
    }

    async fn find(replies: &[Reply], limit: Duration) -> (Result<usize, Unreachable>, Duration) {
        let mut ports = Vec::new();
        for reply in replies {
            ports.push(server(*reply).await);
        }
        let target = listing(&ports).connection().unwrap();
        let started = Instant::now();
        let found = connect(&target, limit).await.map(|(_, wire)| {
            let chosen: u16 = wire.parameter("port").unwrap().parse().unwrap();
            ports.iter().position(|port| *port == chosen).unwrap()
        });
        (found, started.elapsed())
    }

    #[tokio::test]
    async fn addresses_that_never_answer_do_not_hide_the_primary() {
        let now = Reply::Primary(Duration::ZERO);
        let (found, took) =
            find(&[Reply::Silent, Reply::Silent, now], Duration::from_secs(4)).await;
        assert_eq!(found.unwrap(), 2);
        assert!(took < Duration::from_secs(3), "{took:?}");
        // An answer that rules an address out needs no pause at all.
        let mut replies = [Reply::Standby; 9];
        replies[8] = now;
        let (found, took) = find(&replies, Duration::from_secs(4)).await;
        assert_eq!(found.unwrap(), 8);
        assert!(took < 7 * STAGGER, "{took:?}");
    }

    #[tokio::test]
    async fn a_slow_primary_keeps_its_chance() {
        let slow = Reply::Primary(Duration::from_millis(700));
        for others in [Reply::Standby, Reply::Silent, Reply::Full] {
            let (found, _) = find(&[slow, others], Duration::from_secs(3)).await;
            assert_eq!(found.unwrap(), 0);
        }
    }

    #[tokio::test]
    async fn a_full_server_is_reported_whichever_address_answers_last() {
        for replies in [
            [Reply::Full, Reply::Silent],
            [Reply::Silent, Reply::Full],
            [Reply::Full, Reply::Standby],
        ] {
            let (found, took) = find(&replies, Duration::from_millis(600)).await;
            let failed = found.unwrap_err();
            assert!(failed.full);
            assert!(matches!(failed.into_store_error(), StoreError::Interrupted));
            assert!(took < Duration::from_secs(2), "{took:?}");
        }
        let (found, _) = find(&[Reply::Silent], Duration::from_millis(100)).await;
        assert!(!found.unwrap_err().full);
    }

    #[tokio::test]
    async fn startup_reaches_a_primary_behind_a_silent_address() {
        let primary = Reply::Primary(Duration::ZERO);
        let ports = [server(Reply::Silent).await, server(primary).await];
        let config = listing(&ports);
        // One attempt gets five seconds.
        config
            .wait_for_primary(Duration::from_secs(4))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn names_are_resolved_to_addresses() {
        let port = server(Reply::Primary(Duration::ZERO)).await;
        let mut config = listing(&[port]);
        let url = config.url.as_mut().unwrap();
        *url = url.replace("127.0.0.1", "localhost");
        let target = config.connection().unwrap();
        let found = connect(&target, Duration::from_secs(3)).await;
        assert!(found.is_ok());
    }

    #[test]
    fn every_option_survives_the_split_into_addresses() {
        let one: PgConfig = "host=db.example hostaddr=192.0.2.1 port=5433 user=app password=pw \
            dbname=sync options='-c work_mem=8MB' application_name=x sslmode=require \
            sslnegotiation=direct connect_timeout=7 tcp_user_timeout=8 keepalives=0 \
            keepalives_idle=9 keepalives_interval=10 keepalives_retries=11 \
            target_session_attrs=read-write channel_binding=require load_balance_hosts=random"
            .parse()
            .unwrap();
        assert_eq!(hosts(&one), std::slice::from_ref(&one));

        let many: PgConfig = "postgresql://app@a.example:1,b.example:2,c.example/sync"
            .parse()
            .unwrap();
        let split = hosts(&many);
        assert_eq!(split.len(), 3);
        for (target, expected) in split.iter().zip(many.get_hosts()) {
            assert_eq!(target.get_hosts(), std::slice::from_ref(expected));
        }
        let ports: Vec<_> = split.iter().map(|t| t.get_ports()[0]).collect();
        assert_eq!(ports, [1, 2, 5432]);
    }
}
