//! The check of an offered folder outlives requests, dialogs and servers. A
//! lock on the private pool holds it up here, like a slow or hung mount.
use super::*;
use fsync_client::{Error, ImportReview, Publication, ReviewCommand, ReviewState, Space};
use fsync_server::{pools::Change, run_write};
use std::{fs, path::PathBuf, time::Duration};

const START: Option<ReviewCommand> = Some(ReviewCommand::Start);
const RESTART: Option<ReviewCommand> = Some(ReviewCommand::Restart);

async fn change(env: &TestEnv, space: &Space, cmd: Change) {
    let st = env.server.server().state().clone();
    let (owner, id) = (space.verified_info().unwrap().owner.0, space.id().0);
    run_write(st.meta.clone(), move |tx| {
        st.pools.change(tx, owner, id, None, &cmd, st.now_ms())
    })
    .await
    .unwrap();
}

async fn operator(env: &TestEnv, space: &Space) -> serde_json::Value {
    let st = env.server.server().state().clone();
    let owner = space.verified_info().unwrap().owner.0;
    let page = run_read(st.meta.clone(), move |tx| {
        st.pools
            .account(tx, st.cfg.spaces, owner, None, st.now_ms())
    })
    .await
    .unwrap();
    serde_json::to_value(page).unwrap()["spaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == space.id().to_hex())
        .unwrap()["import"]
        .clone()
}

async fn until(space: &Space, done: impl Fn(&ImportReview) -> bool) -> ImportReview {
    for _ in 0..600 {
        let review = space.import_review(None).await.unwrap();
        if done(&review) {
            return review;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{:?}", space.import_review(None).await);
}

fn missing<T: std::fmt::Debug>(result: Result<T, Error>) {
    assert!(
        matches!(
            &result,
            Err(Error::Server {
                code: fsync_client::ProtoErrorCode::NotFound,
                ..
            })
        ),
        "{result:?}"
    );
}

pub(super) struct Source {
    pub(super) root: PathBuf,
    lock: PathBuf,
}

impl Source {
    fn hold(&self) -> fs::File {
        let lock = fs::File::open(&self.lock).unwrap();
        lock.lock().unwrap();
        lock
    }
}

pub(super) async fn offered(
    temp: &tempfile::TempDir,
) -> (TestOptions, TestEnv, fsync_e2e::TestDevice, Space, Source) {
    let mut opts = native_options(temp);
    let root = temp.path().join("team");
    fs::create_dir_all(root.join("Reports/@eaDir")).unwrap();
    fs::write(root.join("Reports/May.txt"), "read me").unwrap();
    fs::write(root.join("Reports/@eaDir/thumb"), "thumbnail").unwrap();
    fs::write(root.join(".DS_Store"), "Finder").unwrap();
    fsync_server::pools::prepare_native_source(&root, "local").unwrap();
    let config = opts.config.as_mut().unwrap().storage_file.clone().unwrap();
    let rules = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        format!("{rules}\n[sources.team]\nname='Team files'\npool='library'\nmount='local'\nroot={root:?}\n"),
    )
    .unwrap();
    let env = TestEnv::start(opts.clone()).await;
    let owner = env
        .account(
            &env.person("review@example.org"),
            "Owner",
            DeviceOpts::http_only(),
        )
        .await;
    let space = owner
        .sync
        .create_space_with_confidentiality("Team files", Confidentiality::Plaintext)
        .await
        .unwrap();
    for command in [None, START] {
        assert!(space.import_review(command).await.is_err());
    }
    let attach = Change::Attach {
        source: "team".into(),
        limit: fsync_client::ServerAccess::Off,
    };
    change(&env, &space, attach).await;
    missing(space.import_review(None).await);
    let lock = temp
        .path()
        .join("private/spaces")
        .join(space.id().to_hex())
        .join("publisher.lock");
    (opts, env, owner, space, Source { root, lock })
}

#[test]
fn a_slow_import_review_is_joined_reported_and_approved_without_a_repeat() {
    run_local(async {
        let temp = tempfile::tempdir().unwrap();
        let (_, env, owner, space, source) = offered(&temp).await;
        let plan = space.review_native().await.unwrap();
        assert_eq!((plan.files, plan.folders, plan.bytes), (1, 1, 7));
        let quick = space.import_review(None).await.unwrap();
        assert_eq!(quick.plan.as_ref(), Some(&plan));
        let skipped: Vec<_> = quick
            .skipped
            .iter()
            .map(|s| (s.name.as_str(), s.count))
            .collect();
        assert_eq!(skipped, [(".DS_Store", 1), ("@eaDir", 1)]);

        let lock = source.hold();
        let slow = space.import_review(RESTART).await.unwrap();
        assert_eq!(slow.state, ReviewState::Running);
        assert_ne!(slow.id, quick.id);
        assert!(slow.plan.is_none());
        // A retry or a second window joins the same run.
        for command in [START, RESTART] {
            assert_eq!(space.import_review(command).await.unwrap().id, slow.id);
        }
        // The result of the previous run cannot be approved meanwhile.
        until(&space, |r| r.reason.is_some()).await;
        let seen = operator(&env, &space).await;
        assert_eq!(seen["review"]["state"], "running");
        assert!(!seen.to_string().contains("ticket"));
        env.advance(Duration::from_secs(12));
        drop(lock);
        let ready = until(&space, |r| r.state != ReviewState::Running).await;
        assert_eq!((ready.state, &ready.id), (ReviewState::Ready, &slow.id));
        assert_eq!(ready.plan.as_ref(), Some(&plan));
        assert!(ready.elapsed_ms >= 12_000 && ready.reason.is_none());
        assert_eq!(operator(&env, &space).await["review"]["items"], 2);
        // Opening the dialog again shows the recent result at once.
        assert_eq!(space.import_review(START).await.unwrap().id, slow.id);

        // The files change between the slow review and the approval. That
        // approval is quick, and still no other listing is ever imported.
        fs::write(source.root.join("Reports/May.txt"), "changed").unwrap();
        let mut forged = plan.clone();
        forged.ticket = "0".repeat(64);
        assert!(space.adopt_native(forged).await.is_err());
        assert!(space.machine_members().unwrap().is_empty());
        let lock = source.hold();
        let status = space.adopt_native(plan.clone()).await.unwrap();
        assert_eq!(status.state, Publication::Pending);
        drop(lock);
        let refused = native_scan(&env, &space).await;
        assert_eq!(refused.state, Publication::AwaitingApproval);
        assert!(refused.reason.unwrap().contains("Review"));
        owner.flush().await;
        assert!(space.list("/").await.unwrap().is_empty());
        missing(space.import_review(None).await);

        // A quick check runs again right before the approval.
        let current = space.review_native().await.unwrap();
        assert_ne!(current, plan);
        fs::write(source.root.join("Reports/June.txt"), "new").unwrap();
        assert!(space.adopt_native(current).await.is_err());
        let current = space.review_native().await.unwrap();
        assert_eq!(current.files, 2);
        space.adopt_native(current).await.unwrap();
        published(&env, &space).await;
        owner.flush().await;
        for name in ["May.txt", "June.txt"] {
            let path = format!("/Reports/{name}");
            assert!(space.node(&path).await.unwrap().is_some());
        }
        assert!(space.node("/.DS_Store").await.unwrap().is_none());
        assert!(source.root.join(".DS_Store").exists());
        assert!(operator(&env, &space).await["review"].is_null());
    });
}

#[test]
fn an_import_review_can_be_stopped_withdrawn_and_resumed_after_a_restart() {
    run_local(async {
        let temp = tempfile::tempdir().unwrap();
        let (mut opts, env, owner, space, source) = offered(&temp).await;
        let plan = space.review_native().await.unwrap();
        let lock = source.hold();
        let run = space.import_review(RESTART).await.unwrap();
        let cancel = |id: &str| Some(ReviewCommand::Cancel { id: id.into() });
        missing(space.import_review(cancel(&"0".repeat(32))).await);
        let stopped = space.import_review(cancel(&run.id)).await.unwrap();
        assert_eq!(
            (stopped.state, &stopped.id),
            (ReviewState::Cancelled, &run.id)
        );
        // Neither the late end of that run nor its predecessor is a result.
        drop(lock);
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        let review = space.import_review(None).await.unwrap();
        assert_eq!((review.state, review.plan), (ReviewState::Cancelled, None));
        assert_eq!(space.review_native().await.unwrap(), plan);

        // Someone else can neither see nor stop it.
        let guest = env
            .account(
                &env.person("other@example.org"),
                "Guest",
                DeviceOpts::http_only(),
            )
            .await;
        assert!(guest.sync.space_by_id(space.id()).await.is_err());

        // A withdrawn offer takes its review along.
        let lock = source.hold();
        space.import_review(RESTART).await.unwrap();
        change(
            &env,
            &space,
            Change::Withdraw {
                source: "team".into(),
            },
        )
        .await;
        assert!(space.import_review(None).await.is_err());
        let attach = Change::Attach {
            source: "team".into(),
            limit: fsync_client::ServerAccess::Reader,
        };
        change(&env, &space, attach).await;
        missing(space.import_review(None).await);

        // The server stops during a check. The client starts it again.
        let run = space.import_review(START).await.unwrap();
        assert_eq!(run.state, ReviewState::Running);
        let id = space.id();
        drop((space, guest));
        let stopped = owner.stop().await;
        opts.initial_offset_ms = env.server.clock.offset_ms();
        let server = Rc::try_unwrap(env.server).unwrap_or_else(|_| panic!("server borrowed"));
        let env = TestEnv {
            server: Rc::new(server.restart(opts).await.unwrap()),
        };
        let owner = stopped.start(&env).await;
        let space = owner.sync.space_by_id(id).await.unwrap();
        let review = until(&space, |r| r.state != ReviewState::Running).await;
        assert_eq!(
            (review.state, &review.id),
            (ReviewState::Interrupted, &run.id)
        );
        drop(lock);
        let current = space.review_native().await.unwrap();
        assert_eq!((current.files, current.folders), (1, 1));
        space.adopt_native(current).await.unwrap();
        published(&env, &space).await;
    });
}

#[test]
fn an_import_review_works_with_an_older_server() {
    use fsync_client::HttpResponse;
    use fsync_e2e::{Matcher, Pre, calls};
    run_local(async {
        let temp = tempfile::tempdir().unwrap();
        let (_, env, owner, space, source) = offered(&temp).await;
        for call in [calls::IMPORT_REVIEW, calls::IMPORT_PROGRESS] {
            owner.net.on_request(Matcher::call(call), |_| {
                Some(Pre::Respond(HttpResponse {
                    status: 404,
                    headers: vec![],
                    body: vec![],
                }))
            });
        }
        let review = space.import_review(START).await.unwrap();
        assert_eq!((review.state, review.files), (ReviewState::Ready, 1));
        missing(space.import_review(None).await);
        // The plan request behind it lists the source again every time.
        fs::write(source.root.join("Reports/May.txt"), "changed").unwrap();
        assert!(space.adopt_native(review.plan.unwrap()).await.is_err());
        assert!(space.machine_members().unwrap().is_empty());
        let current = space.review_native().await.unwrap();
        space.adopt_native(current).await.unwrap();
        published(&env, &space).await;
    });
}
