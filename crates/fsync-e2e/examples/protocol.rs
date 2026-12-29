//! cargo run --quiet --locked -p fsync-e2e --example protocol
//! Append `-- --routes` to list all 40 successful route templates and counts.
//! One disposable server. Count actual HTTP successes and authenticated WebSocket
//! sessions, without retaining request bodies, response bodies or concrete URLs.

use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

use fsync_client::{
    AutoComplete, Delivery, EnrollmentOutcome, Error, Event, Invitation, KeyChoice, PutSource,
    Role, ShareOptions, SignUpOutcome, Space,
};
use fsync_e2e::{
    Action, DeviceOpts, Matcher, Person, TamperHandle, TestDevice, TestEnv,
    calls::{self, Call},
    env::{NAMESPACE, ceremony_answers, confirm_ceremony},
    eventually, run_local,
};
use fsync_proto::{
    codec::from_slice,
    realtime::{Frame, Message},
};
use fsync_tree::ROOT;

type Result<T> = std::result::Result<T, Error>;

#[derive(Default)]
struct Counts {
    successes: BTreeMap<Call, usize>,
    conflicts: usize,
}

#[derive(Clone, Default)]
struct Trace(Rc<RefCell<Counts>>);

impl Trace {
    // Install before Sync::open so discovery is counted too. No rule changes
    // traffic. The gates below control timing, never the server's replies.
    fn observe(&self) -> TamperHandle {
        let net = TamperHandle::default();
        for call in calls::ALL {
            if call == calls::REALTIME {
                continue;
            }
            let trace = self.clone();
            net.on_http(Matcher::call(call), move |_, response| {
                let mut counts = trace.0.borrow_mut();
                if (200..300).contains(&response.status) {
                    *counts.successes.entry(call).or_default() += 1;
                } else if call == calls::KEYRING_APPEND
                    && serde_json::from_slice::<serde_json::Value>(&response.body)
                        .is_ok_and(|v| v["code"] == "head_conflict")
                {
                    counts.conflicts += 1;
                }
                Action::Keep
            });
        }
        let trace = self.clone();
        net.on_rt_in(move |frame| {
            if let Ok(Message {
                frame: Frame::Welcome(_),
                ..
            }) = from_slice(frame)
            {
                let mut counts = trace.0.borrow_mut();
                *counts.successes.entry(calls::REALTIME).or_default() += 1;
            }
            Action::Keep
        });
        net
    }

    async fn device(
        &self,
        env: &TestEnv,
        person: &Person,
        label: &str,
        realtime: bool,
    ) -> TestDevice {
        let options = DeviceOpts {
            run: realtime,
            realtime,
            auto_complete: AutoComplete::Never,
            ..DeviceOpts::default()
        };
        env.open_device(
            person,
            label,
            options,
            Rc::new(tempfile::tempdir().expect("temporary client directory")),
            self.observe(),
        )
        .await
    }

    fn report(&self, routes: bool) {
        let counts = self.0.borrow();
        let successes = &counts.successes;
        if routes {
            // Only print the constant template, never an account, invite or
            // session identifier from a request URL.
            println!("\n     {:<59}  Successes", "Reference call");
            for (index, call) in calls::ALL.iter().enumerate() {
                let count = successes.get(call).copied().unwrap_or_default();
                println!("{:02}   {:<59}  {count:>9}", index + 1, call.to_string());
            }
        }
        println!(
            "\n    {:<27} {:>11}  {:>10}",
            "Reference area", "Calls", "Successes"
        );
        let mut remaining = &calls::ALL[..];
        // Each boundary is the last route of an area in the reference table.
        for (name, last) in [
            ("Discovery", calls::DISCOVERY),
            ("Sessions", calls::SESSION_DELETE),
            ("Accounts and recovery", calls::RESET_CANCEL),
            ("Namespaces and usage", calls::SPACE_USAGE),
            ("Spaces, keyrings and logs", calls::SPACE_DELETE),
            ("Invitations", calls::MY_INVITES),
            ("Storage", calls::CHUNKS_READ),
            ("Realtime", calls::REALTIME),
        ] {
            let end = remaining
                .iter()
                .position(|&c| c == last)
                .expect("reference order")
                + 1;
            let (area, rest) = remaining.split_at(end);
            remaining = rest;
            let covered = area.iter().filter(|c| successes.contains_key(c)).count();
            let total: usize = area.iter().filter_map(|c| successes.get(c)).sum();
            println!(
                "    {name:<27} {covered:>7} / {:<2} {total:>10}",
                area.len()
            );
        }
        assert!(remaining.is_empty());
        for call in calls::ALL {
            assert!(
                successes.contains_key(&call),
                "Missing a successful reply for {call}"
            );
        }
        assert_eq!(successes.len(), 40);
        let sockets = successes[&calls::REALTIME];
        let http = successes.values().sum::<usize>() - sockets;
        println!(
            "\nPASS   40 / 40 distinct calls    ·    {http} HTTP 2xx replies    ·    {sockets} WebSocket WELCOME frames"
        );
    }
}

async fn recover_guest(env: &TestEnv, trace: &Trace) -> Result<TestDevice> {
    let guest = env.person("guest@example.org");
    let first = trace.device(env, &guest, "Original", false).await;
    let SignUpOutcome::Created { account_id } = first.sync.sign_up().await? else {
        return Err(Error::NoAccount);
    };
    let saved = first.sync.master_key_ceremony().expect("new recovery key");
    first
        .sync
        .confirm_master_key(&ceremony_answers(&saved))
        .await?;
    first.sync.recovery().start_reset().await?;
    assert!(first.sync.me().await?.reset.is_some());
    first.sync.recovery().cancel_reset().await?;
    assert!(first.sync.me().await?.reset.is_none());
    drop(first);
    let new = trace.device(env, &guest, "Replacement", true).await;
    let recovery = new.sync.recover(&saved.text).await?;
    assert_eq!(recovery.other_devices.len(), 1);
    // An empty removal list means remove all previous devices.
    let current = recovery.complete(&new.sync, Vec::new()).await?;
    assert!(current.text != saved.text);
    new.sync
        .confirm_master_key(&ceremony_answers(&current))
        .await?;
    assert!(new.account() == account_id);
    Ok(new)
}

async fn pair(env: &TestEnv, trace: &Trace, owner: &TestDevice) -> Result<TestDevice> {
    let devices = owner.sync.devices();
    let unknown = trace.device(env, &owner.person, "Unknown", false).await;
    let request = unknown.sync.request_enrollment(KeyChoice::Primary).await?;
    devices.decline(&request.enrollment_id).await?;
    assert_eq!(
        unknown.sync.await_enrollment().await?,
        EnrollmentOutcome::Declined
    );

    let phone = trace.device(env, &owner.person, "Phone", true).await;
    let pending = phone.sync.request_enrollment(KeyChoice::Primary).await?;
    assert!(devices.pending().await?.iter().any(|p| {
        p.enrollment_id == pending.enrollment_id
            && p.code == pending.code
            && p.fingerprint == pending.fingerprint
    }));
    devices
        .approve(&pending.enrollment_id, KeyChoice::Primary)
        .await?;
    assert_eq!(
        phone.sync.await_enrollment().await?,
        EnrollmentOutcome::Approved {
            key: KeyChoice::Primary
        }
    );
    assert!(phone.account() == owner.account());
    Ok(phone)
}

async fn put(space: &Space, path: &str, data: &[u8]) -> Result<()> {
    space
        .put(path, PutSource::Bytes(data.to_vec()), Default::default())
        .await?;
    Ok(())
}

async fn store_offline(owner: &TestDevice, parent: &Space) -> Result<Vec<u8>> {
    let mut bytes = vec![0u8; 1 << 20];
    blake3::Hasher::new()
        .update(b"journey")
        .finalize_xof()
        .fill(&mut bytes);
    let mut events = owner.sync.events();
    let before = owner.net.count(calls::LOG_APPEND);
    owner.net.set_offline(true);
    let mut tx = parent.tx();
    let map = tx
        .put(
            "/map.bin",
            PutSource::Bytes(bytes.clone()),
            Default::default(),
        )
        .await?;
    tx.put(
        "/team/plan.txt",
        PutSource::Bytes(b"Day one".to_vec()),
        Default::default(),
    )
    .await?;
    tx.commit().await?;
    assert!(map.read_all().await? == bytes);
    assert_eq!(owner.sync.status().pending_batches, 1);
    assert!(
        std::iter::from_fn(|| events.try_next())
            .any(|event| matches!(event, Event::StatusChanged(s) if s.pending_bytes > 0))
    );
    owner.net.set_offline(false);
    owner.try_flush().await?;
    assert_eq!(owner.net.count(calls::LOG_APPEND), before + 1);
    assert_eq!(owner.sync.status().pending_bytes, 0);
    assert!(owner.sync.usage().await?.account.used >= bytes.len() as u64);
    Ok(bytes)
}

// The SDK requests a short lease after three real head conflicts. Let the phone
// finish a write while each optimistic promotion is still in flight.
async fn promote(
    owner: &TestDevice,
    parent: &Space,
    phone: &TestDevice,
    remote: &Space,
    guest: &Person,
) -> Result<Invitation> {
    let mut gate = owner.net.hold(Matcher::call(calls::KEYRING_APPEND));
    let writes = async {
        for i in 1..=3 {
            gate.arrived().await;
            put(remote, &format!("/private-{i}.txt"), b"Keep private").await?;
            phone.try_flush().await?;
            assert!(remote.pending().await?.is_empty());
            let next = owner.net.hold(Matcher::call(calls::KEYRING_APPEND));
            gate.release();
            gate = next;
        }
        gate.arrived().await;
        assert!(owner.net.count(calls::LEASE) > 0);
        gate.release();
        Ok(())
    };
    let share = parent.share(
        "/team",
        ShareOptions {
            to_email: guest.email.clone(),
            role: Role::Writer,
            with_history: false,
            delivery: Delivery::Instance,
            expires_in_ms: None,
        },
    );
    let (invite, ()) = tokio::try_join!(share, writes)?;
    assert!(invite.space_id != parent.id());
    Ok(invite)
}

async fn collaborate(
    env: &TestEnv,
    owner: &TestDevice,
    guest: &TestDevice,
    phone: &TestDevice,
    invite: Invitation,
) -> Result<()> {
    let sid = invite.space_id;
    let id = invite.invite_id;
    let delivered = env.server.mailer.take();
    assert!(
        delivered
            .iter()
            .any(|m| m.to == guest.person.email && m.text.contains(&id.to_hex()))
    );
    let invitations = guest.sync.invitations().await?;
    assert!(invitations.iter().any(|i| i.invite_id == id));
    assert_eq!(
        guest.sync.inspect_invite(&invite.link).await?.role,
        Role::Writer
    );
    assert!(guest.sync.accept_invite(&invite.link, None).await? == sid);
    let shared = owner.sync.space_by_id(sid).await?;
    let requests = shared.invites().await?;
    assert!(
        requests
            .iter()
            .any(|i| i.invite_id == id && i.status == "accepted" && !i.with_history)
    );
    assert!(shared.invite_recipient(id).await? == guest.account());
    // Create real history inside the new share, after promotion and before approval.
    put(&shared, "/plan.txt", b"Day two").await?;
    owner.try_flush().await?;
    let plan = shared.node("/plan.txt").await?.ok_or(Error::NotFound)?;
    assert_eq!(plan.versions().await?.len(), 2);
    shared.complete_invite_for(id, guest.account()).await?;
    let (guest_copy, copy) =
        eventually(&[owner, guest], "guest opens current contents", || async {
            let s = guest.sync.space_by_id(sid).await.ok()?;
            let n = s.node("/plan.txt").await.ok()??;
            (n.read_all().await.ok()? == b"Day two").then_some((s, n))
        })
        .await;
    assert_eq!(copy.versions().await?.len(), 1);
    assert!(guest_copy.node("/private-1.txt").await?.is_none());
    println!(
        "5   Sharing      Approved the guest’s invitation. Only the current version is visible"
    );

    let on_phone = eventually(&[phone], "phone opens the shared folder", || async {
        phone.sync.space_by_id(sid).await.ok()
    })
    .await;
    eventually(&[], "encrypted live cursor reaches phone", || async {
        if on_phone
            .presence(ROOT)
            .ok()?
            .iter()
            .any(|p| p.data == b"cursor 7")
        {
            return Some(());
        }
        guest_copy
            .set_presence(ROOT, Some(b"cursor 7".to_vec()))
            .await
            .ok()?;
        None
    })
    .await;
    guest_copy.set_presence(ROOT, None).await?;
    put(&guest_copy, "/reply.txt", b"See you there").await?;
    guest.try_flush().await?;
    owner.try_flush().await?;
    let reply = shared.node("/reply.txt").await?.ok_or(Error::NotFound)?;
    assert!(reply.read_all().await? == b"See you there");
    let usage = shared.usage().await?;
    assert!(
        usage
            .writers
            .iter()
            .any(|w| w.account_id == guest.account() && w.bytes > 0)
    );
    println!("6   Realtime     Phone received the live cursor, owner read the guest’s signed file");
    let snapshot = shared.checkpoint_now().await?;
    let snapshots = shared.checkpoints().await?;
    assert!(
        snapshots.iter().any(|c| c.seq == snapshot.seq
            && c.keyring_n == snapshot.keyring_n
            && c.objections == 0)
    );
    println!(
        "7   Checkpoint   Listed the new checkpoint at log position {} and verified writer usage",
        snapshot.seq
    );
    Ok(())
}

async fn demo(routes: bool) -> Result<()> {
    println!("Sync    /    Draft 0.3    /    Wire API");
    println!("Temporary loopback server    ·    two accounts    ·    independent native clients\n");
    let env = TestEnv::default_env().await;
    let trace = Trace::default();
    let owner = trace
        .device(&env, &env.person("owner@example.org"), "Desk", false)
        .await;
    assert!(matches!(
        owner.sync.sign_up().await?,
        SignUpOutcome::Created { .. }
    ));
    confirm_ceremony(&owner.sync).await;
    owner.sync.me().await?;
    owner.sync.sign_out().await?;
    assert!(owner.sync.me().await?.account_id == owner.account());
    let guest = recover_guest(&env, &trace).await?;
    println!(
        "1   Accounts     Reopened a session, cancelled a reset and recovered the guest account"
    );
    let phone = pair(&env, &trace, &owner).await?;
    println!(
        "2   Devices      Declined one request, matched and approved the phone’s code and fingerprint"
    );

    owner.sync.namespace_info(NAMESPACE).await?;
    let parent = owner.sync.create_space("Journey").await?;
    // The encrypted space name has its own batch, outside the transaction.
    owner.try_flush().await?;
    let bytes = store_offline(&owner, &parent).await?;
    phone.try_flush().await?;
    let remote = phone.sync.space_by_id(parent.id()).await?;
    let copy = remote.node("/map.bin").await?.ok_or(Error::NotFound)?;
    let pin = copy.pin(true).await?.ok_or(Error::NotFound)?;
    assert_eq!(pin.state, fsync_client::PinState::Ready);
    let reads = phone.net.count(calls::CHUNKS_READ);
    phone.net.set_offline(true);
    let range = copy.read(Some((1024, 5120))).read_to_end().await?;
    assert_eq!(range, bytes[1024..5120]);
    assert!(copy.read_all().await? == bytes);
    assert_eq!(phone.net.count(calls::CHUNKS_READ), reads);
    phone.net.set_offline(false);
    copy.pin(false).await?;
    println!(
        "3   Storage      Two offline files became one signed batch. Phone pinned the 1 MiB map"
    );
    println!(
        "    Offline      Phone verified a 4 KiB range and the full map without fetching chunks"
    );

    let invite = promote(&owner, &parent, &phone, &remote, &guest.person).await?;
    assert_eq!(trace.0.borrow().conflicts, 3);
    println!(
        "4   Promotion    Three concurrent writes triggered a lease to isolate the team folder"
    );
    collaborate(&env, &owner, &guest, &phone, invite).await?;
    let scratch = owner.sync.create_space("Scratch").await?;
    owner.try_flush().await?;
    scratch.delete().await?;
    let listed = owner.sync.spaces().await?;
    assert!(listed.iter().all(|s| s.space_id != scratch.id()));
    println!(
        "8   Cleanup      Deleted the scratch space and confirmed it disappeared from the list"
    );
    trace.report(routes);
    Ok(())
}

fn main() {
    // The opt-in harness logger includes raw protocol details. Keep this demo redacted.
    if fsync_e2e::net::trace() {
        eprintln!("Unset FSYNC_E2E_TRACE before running the protocol demo.");
        std::process::exit(2);
    }
    let mut args = std::env::args_os().skip(1);
    let help = "Usage: protocol [--routes]\nShow completed operations and optionally every route with its success count.";
    let routes = match (args.next(), args.next()) {
        (None, None) => false,
        (Some(flag), None) if flag == "--routes" => true,
        (Some(flag), None) if flag == "-h" || flag == "--help" => {
            println!("{help}");
            return;
        }
        _ => {
            eprintln!("{help}");
            std::process::exit(2);
        }
    };
    run_local(async { demo(routes).await.expect("protocol demo failed") });
}

#[test]
fn reference_and_guide_match_the_observed_route_table() {
    fn routes(markdown: &str) -> Vec<&str> {
        markdown
            .lines()
            .filter_map(|line| {
                let (call, _) = line.strip_prefix("| `")?.split_once("` |")?;
                let (method, path) = call.split_once(' ')?;
                (matches!(method, "GET" | "PUT" | "POST" | "DELETE") && path.starts_with('/'))
                    .then_some(call)
            })
            .collect()
    }
    let draft = include_str!("../../../PROTOCOL.md");
    let section = draft
        .split_once("## Every call")
        .unwrap()
        .1
        .split_once("## Where the data types are")
        .unwrap()
        .0;
    let guide = include_str!("../../../docs/impl/api-coverage.md");
    let templates = calls::ALL.map(|call| call.to_string());
    assert_eq!(routes(guide), templates);
    // The demo covers the 40 draft calls. The protocol also lists the
    // negotiated small-write extension next to the regular log append.
    let mut protocol = templates.to_vec();
    let append = calls::ALL
        .iter()
        .position(|&c| c == calls::LOG_APPEND)
        .unwrap();
    protocol.insert(append + 1, calls::COMMIT.to_string());
    assert_eq!(routes(section), protocol);
}
