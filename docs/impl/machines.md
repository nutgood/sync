# Machine accounts and delegation

The SDK implements Draft 0.3 §§4.2, 7.2 and 7.9. A machine is a separate Sync account and signs its own operations. Registration grants no file access.

## Connect an automation client

Check each folder's `update_required` field in `fsync-service status` before
using its reported revision. If true, upgrade the service client in place
and keep the same data directory. A paused folder can have an empty outbox.
If a pending write prevents an online status check, `fsync-service pending`
also reports `update_required` for each write using the last verified policy
on disk. This local check does not contact the server.

Build `fsync-service` with `cargo install --locked --path crates/fsync-client-native --bin fsync-service` from the repository root. It prints JSON to stdout, diagnostics to stderr and returns a nonzero exit status on failure. It uses the native Rust client and a file-backed replica. Run one process at a time per replica.

1. In Drive, open **Account menu → Service accounts → Connect service** on a primary-key device. Copy the setup command and run it in a private directory on the machine that will run the job. The client needs network access to the server for discovery. For a custom service name, append `--name "Invoice exporter"`.
2. Keep `service-data/` private on the service host. It contains signing and decryption keys, a local replica and the outbox. Use a dedicated OS user with private storage, mode 0700 on Unix. Do not commit, upload or share this directory. If you need to export another copy of the request, run `fsync-service --data ./service-data request --out another-request.json`.
3. Bring **only** the public `service-request.json` back to Drive. Select it in the connection screen. Compare the full service account ID with the `account` printed by the trusted host over a separate trusted channel. The signature proves possession of the signing key. The public file's origin and namespace are context checks. Confirm the identity before approving.
4. Choose **Add folder**, navigate to a folder and select **Choose this folder**. Start with **Can view** and a short expiry. A writer can optionally have a separate byte limit and checkpoint permission. Retained history requires explicit consent. Sharing an ordinary folder creates a separate space and version history.
5. Copy the space ID from the service details or use `status`. Each command opens the same replica and checks the grant online. Paths start at the shared folder. Select nested spaces by their own ID.

```sh
export FSYNC_SERVICE_DATA="$PWD/service-data"
fsync-service status
fsync-service --space "$SPACE" list /
fsync-service --space "$SPACE" get /April.txt ./April.txt
fsync-service --space "$SPACE" mkdir /reports
fsync-service --space "$SPACE" put ./summary.txt /reports/summary.txt --media-type text/plain
fsync-service --space "$SPACE" checkpoint
```

Set `SPACE` to a space ID from `status` before the folder commands. Downloads refuse to overwrite an existing file. Uploads require `--replace` to write a new version over an existing path. Keep local inputs until the command succeeds. Inspect `fsync-service pending` after an interrupted or blocked write. Resolve the underlying issue and use `fsync-service retry` or explicitly discard that draft with `fsync-service --space "$SPACE" cancel "$INTENT"`. Use the ID from the pending list.

**Drive-wide access** applies a standing policy on this browser to all owned roots in the Drive namespace, including future roots it discovers while syncing. This can include other app data in that namespace. Use this only for jobs that need that scope. **Stop rule** stops further grants from this browser. Remove current grants individually or revoke the service everywhere. Existing direct grants keep their own permissions. **Renew** extends the rule before it ends. The rule lists each drive where the renewal did not apply: a grant that allows more than the rule or was changed later keeps its own end date, a narrower one is extended with its own rights, a removed one stays removed, and an unfinished one is retried when Drive syncs. Expiry, removal and revocation cannot erase data the service already copied.

To rotate credentials, initialize a new private directory, verify the replacement account, grant the necessary folders, move the job over and revoke the previous account. If you suspect key exposure, revoke first. Lost service keys cannot be recovered from the registration file or the owner's recovery key.

## Try it in Drive

Create a folder, upload two files into it, then use **Service access** in the folder's menu. Choose **Can write**, enable checkpoint signing and grant access. **Inspect folder** reads the immediate directory using a second replica. **Save report** writes a UTF-8 file signed by that replica. **Sign checkpoint** uses its explicit checkpoint permission. Open the report's **Version history** to see the service label and account ID. A reader only gets the inspection action.

**Remove access** removes that folder's grant. **Service accounts** in the account menu revokes a machine across the instance. The browser example runs up to eight independent services in memory in the same worker as Drive. Reloading or signing out drops their private keys. Their signed grants remain until removed, expired or revoked. The example shares a browser trust boundary and is intended to demonstrate the protocol. A real service should run separately with its own protected persistent store.

## Register a service

Use a new `Host` with its own store, transport and clock and no ID-token provider. Give its `Config` the same server and namespace as the owner. On the service, prepare its registration and send only the public signed entry to the owner.

```rust
let service = Sync::open(service_config, service_host).await?;
let request = service.prepare_machine(owner_id).await?;
let bytes = request.as_bytes();
let fingerprint = request.account_id();
```

The account ID covers the signed entry, including the owner ID. Compare it over an authenticated channel before accepting the service. The owner's primary-key device checks the signature and binds the service in its own account chain, then submits the signed machine genesis entry using its own session.

```rust
use fsync_client::machine::{MachineGrant, MachineRegistration};

let request = MachineRegistration::from_bytes(bytes)?;
assert_eq!(request.account_id(), expected_id);
let registry = owner.machines();
let service_id = registry.register(&request, "Inventory").await?;
let grant = MachineGrant {
    checkpointer: true,
    byte_limit: Some(64 * 1024 * 1024),
    ..MachineGrant::writer(expires_at_ms)
};
let space_id = folder.delegate_machine(service_id, grant).await?;
owner.flush().await?;
```

The service persists its key pairs and public registration together. Repeat preparation on the same store and registration with the same label after a lost reply. Registering a revoked service through this SDK is rejected. The service holds neither the owner device keys nor a recovery key. Its own session uses its device signature without OIDC. Device enrollment and service creation check for key reuse with the owning account. Revocation and reset terminate sessions only for accounts whose own genesis binds that owner.

```rust
service.flush().await?;
let folder = service.space_by_id(space_id).await?;
let entries = folder.directory().await?.children(fsync_tree::ROOT, None, 100).await?;
```

## Scope and lifetime

- `Node::delegate_machine` promotes an ordinary node to a separate space, with a new version history. `Space::delegate_machine` targets an existing space. Both use a direct member entry and propagate inherited access to mounted descendants. No invitation is issued.
- Grants default to current contents and future changes. Opt into retained history explicitly with `with_history`. A current-only grant rotates the epoch, rewraps current content and needs a checkpoint. Run the owner's sync loop or flush it after the grant.
- Expiry is an absolute Unix timestamp in milliseconds, rounded down to whole seconds. Allow more than one second on the server clock plus time to promote and append. The server checks expiry on requests. An administrator's sync loop or explicit flush then removes expired memberships and rotates keys. Previously obtained plaintext and keys cannot be taken back.
- Readers cannot sign checkpoints. Writers may receive an explicit checkpoint role and a per-writer byte limit. Space owner storage accounting still applies. `Space::machine_members` reports direct and inherited records. `Machines::attribution` looks up labels in verified local chains, including historical registrations.
- `Machines::delegate_namespace` stores a standing policy in the granting replica's store. That replica's sync loop, `flush` or `Machines::maintain` extends it to verified, followed root spaces owned by this account in the configured namespace, including roots discovered later. Existing grants retain their rights. A new installation needs its own policy. `namespace_grants` lists these policies and `stop_namespace` prevents future grants from this replica while preserving existing access.
- To renew a policy before it expires, call `delegate_namespace` again with a later expiry. Current direct grants that allow no more than the new policy are extended without changing their other rights and listed in `Maintenance::renewed`. This includes a root you granted individually. A grant with broader rights keeps its own expiry. After it lapses and this replica has cleaned it up, the policy grants its own rights, so access can pause. If you change a grant after setting the policy, your change stays.
- To renew an expired policy, call `delegate_namespace` again with a future expiry. The granting replica records which signed additions expired while active. A new policy can regrant those roots after expiry, including across a restart. Explicit removal remains effective. When this device cannot distinguish expiration from deliberate removal, grant that root directly with `Space::delegate_machine`.
- Check `Space::machine_members` for the access actually granted. `MachineMember::with_history` is `Some(true)` when a direct grant includes the earlier versions the person granting access could open, `Some(false)` when it starts at a history break and `None` when the folder inherits access. For an inherited grant check the parent. The service command’s `status` output calls this field `history`. A renewal can extend the end date while leaving earlier versions out, even if you include them for new grants. Keys the service already received remain usable.
- `Machines::namespace_coverage` reports how far a policy reaches in each owned root: `Current`, `Kept` with its own earlier expiry, `Ended`, `Pending` or `Unavailable`. Check it after `delegate_namespace` or `maintain` returns an error, since the policy may already be stored and applied in part.
- A direct grant on a mounted folder overrides a wider grant on a parent space until it expires. `Space::machine_access_above` shows that wider grant. After the expiry, an administrator's maintenance pass replaces the folder's record with inherited access and lists it in `Maintenance::inherited`. The service then has exactly the parent grant's role, limit, checkpoint permission and expiry there, which can be more or less than before. If the expired grant included retained history, the service still holds those keys and can keep reading the versions from that time, even if the parent grant has no history. The service cannot open the folder between the expiry and that pass.
- Removing the folder's direct grant, or an ancestor's in between, is never undone this way. The folder stays closed until you grant it again. The device that registered the service has to run the pass, and the server has to support it. Until then the expired record stays in place without giving access, and `Machines::maintain` returns the error.
- An unavailable root does not prevent reconciliation of other roots. `Machines::maintain` attempts the other grants and rotations before reporting a space error. Retry after the affected space is available. Storage failures stop the pass immediately.
- Remove an individual direct grant with `Space::remove_member`. Use `Machines::revoke` to stop all sessions, then rotate the affected spaces that the replica follows and administers. Interrupted cleanup resumes during sync or on a repeated call. Other replicas must clean up spaces unavailable to this one.

## Verification

```sh
cargo test --locked -p fsync-e2e --test e2e machines::
cargo test --locked -p fsync-server --test http_accounts --test http_sessions --test http_spaces
./drive.sh test machines.spec.ts
```
