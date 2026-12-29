//! Disposable host controlled through the test process's stdin. No clock or
//! maintenance endpoint is exposed to the web app or the production server.
use super::*;
use fsync_server::{
    DAY, Dir, KeyRange, MetaStore, OffsetClock, StoreError, run_read, store::tables,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};

async fn position(meta: Arc<dyn MetaStore>) -> (u64, u64, bool) {
    run_read(meta, |tx| {
        let heads = tables::space_head::T.scan(tx, KeyRange::all(), 2, Dir::Asc)?;
        assert_eq!(heads.len(), 1, "expected one home space");
        let head = &heads[0].1;
        let checkpoints = tables::checkpoint::T.scan(tx, KeyRange::all(), 2, Dir::Asc)?;
        assert_eq!(checkpoints.len(), 1);
        let signed = &checkpoints[0].1;
        assert!(!signed.released);
        assert_eq!(signed.seq, head.seq);
        assert_eq!(signed.head, head.head);
        let empty = tables::log::T
            .scan(tx, KeyRange::all(), 1, Dir::Asc)?
            .is_empty();
        Ok::<_, StoreError>((head.seq, head.oldest_seq, empty))
    })
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "interactive fixture for ./drive.sh proof-web"]
async fn checkpoint_host() {
    let mut input = BufReader::new(tokio::io::stdin()).lines();
    assert_eq!(input.next_line().await.unwrap().as_deref(), Some("start"));
    let tmp = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cli = Cli::parse_from(["drive"]);
    cli.url = None;
    cli.trust_proxy = false;
    cli.data = tmp.path().to_owned();
    let mut cfg = config(&cli, listener.local_addr().unwrap()).unwrap();
    cfg.workers.enabled = false; // deterministic, one maintenance pass below
    let origin = cfg.public_url.clone();
    let clock = OffsetClock::new(0);
    let (id, deps) = local_services(&cfg, clock.clone(), Default::default())
        .await
        .unwrap();
    let meta = deps.meta.clone();
    let server = Server::new(cfg, deps).await.unwrap();
    let workers = server.workers();
    let code = id
        .invite(true, server.state().now_ms())
        .await
        .unwrap()
        .unwrap();
    // The image pipeline embeds the same assets as the combined image.
    // Local proof-web runs from drive/ with the freshly built dist.
    let web_dir = EMBEDDED.is_empty().then_some(std::path::Path::new("dist"));
    let web = assets(web_dir, EMBEDDED, Site::Combined { drive: None }).unwrap();
    // Browser automation cannot see every fetch from a SharedWorker.
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    let app = drive_router(&server, id, web, Sites::load(&cli, &origin).unwrap()).layer(
        middleware::from_fn(move |req: axum::extract::Request, next: middleware::Next| {
            let count = count.clone();
            async move {
                if req.method() == axum::http::Method::GET
                    && req.uri().path().ends_with("/checkpoints")
                {
                    count.fetch_add(1, Ordering::Relaxed);
                }
                next.run(req).await
            }
        }),
    );
    let (stop, end) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(server.serve_router(app, listener, async {
        let _ = end.await;
    }));
    println!("PROOF_SETUP {origin}/#setup={code}");

    if input.next_line().await.unwrap().as_deref() == Some("truncate") {
        let (seq, oldest, empty) = position(meta.clone()).await;
        assert!(seq > 0 && oldest == 1 && !empty);
        clock.advance(Duration::from_millis(91 * DAY as u64));
        workers.run_all_once().await.unwrap();
        assert_eq!(position(meta.clone()).await, (seq, seq + 1, true));
        reads.store(0, Ordering::Relaxed);
        println!("PROOF_TRUNCATED {seq}");
        // EOF also shuts down the host if the browser runner goes away.
        while let Some(cmd) = input.next_line().await.unwrap() {
            if cmd == "reads" {
                println!("PROOF_READS {}", reads.load(Ordering::Relaxed));
                continue;
            }
            assert_eq!(cmd, "revision");
            let revision = run_read(meta.clone(), |tx| {
                let heads = tables::space_head::T.scan(tx, KeyRange::all(), 2, Dir::Asc)?;
                assert_eq!(heads.len(), 1);
                Ok::<_, StoreError>(heads[0].1.seq)
            })
            .await
            .unwrap();
            println!("PROOF_REVISION {revision}");
        }
    }
    let _ = stop.send(());
    task.await.unwrap().unwrap();
}
