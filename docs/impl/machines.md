# Machine accounts and delegation

The SDK implements Draft 0.3 §§4.2, 7.2 and 7.9. A machine is a separate Sync account and signs its own operations. Registration grants no file access.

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
- To renew an expired policy, call `delegate_namespace` again with a future expiry. The granting replica records which signed additions expired while active. A new policy can regrant those roots after expiry, including across a restart. Explicit removal remains effective. When this device cannot distinguish expiration from deliberate removal, grant that root directly with `Space::delegate_machine`.
- An unavailable root does not prevent reconciliation of other roots. `Machines::maintain` attempts the other grants and rotations before reporting a space error. Retry after the affected space is available. Storage failures stop the pass immediately.
- Remove an individual direct grant with `Space::remove_member`. Use `Machines::revoke` to stop all sessions, then rotate the affected spaces that the replica follows and administers. Interrupted cleanup resumes during sync or on a repeated call. Other replicas must clean up spaces unavailable to this one.

## Verification

```sh
cargo test --locked -p fsync-e2e --test e2e machines::
cargo test --locked -p fsync-server --test http_accounts --test http_sessions --test http_spaces
./drive.sh test machines.spec.ts
```
