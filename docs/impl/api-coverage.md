# Draft 0.3 API coverage

The [API reference](../../PROTOCOL.md#every-call)
lists **39 HTTP calls and one WebSocket upgrade**. The [protocol demo][protocol]
requires a successful response for every one of those 40 routes in a single run.
Section 13 describes a separate client API. Many of its operations share the
same wire calls or run entirely on the device.

## Reproduce the result

To try the same 40 calls in your browser, open the [Sync playground](playground.md#try-the-api). Choose **API explorer**, then **Core API** and **Run all 40**. Pick a chapter to see which requests changed the database.

From the workspace root, run the following commands.

```sh
cargo run --quiet --locked -p fsync-e2e --example protocol -- --routes
cargo test --locked -p fsync-e2e --example protocol
cargo test --locked -p fsync-e2e --lib --test e2e -- --test-threads=5
```

1. The demo starts [TestEnv](../../crates/fsync-e2e/src/env.rs) on loopback
   with temporary storage, a test identity issuer and an in-memory mailbox.
   Leave `FSYNC_E2E_TRACE` unset to keep raw protocol data out of the output.
   The demo recovers a guest account, pairs a phone, syncs two offline files in one
   batch and shares a folder. The phone pins a 1 MiB map, disconnects,
   verifies a 4 KiB range and the whole file without new chunk requests,
   then reconnects and unpins it. Three intervening phone writes force the owner
   to take a lease. The guest sees only the latest revision, sends a live
   cursor and writes a reply. The owner checks usage, signs a checkpoint and
   deletes a separate scratch space. It counts HTTP 2xx replies and WebSocket `WELCOME`
   frames. A route counts once toward **40/40**, regardless of retries. The
   successes column counts all successful replies, so totals can vary. The
   expected conflicts never count as successes. The optional `--routes`
   flag lists each method and path template with its count. It omits
   actual account, session, space, invitation and enrollment identifiers.
2. The second command checks the [route table][calls] against both this guide
   and the draft, without starting a server.
3. The final command runs the independent integration scenarios below, plus
   tests for offline recovery, conflicts, tampering, retention and more.
   [Scenario declarations][coverage] alone check only the union of expected
   calls. The scenarios also inspect the clients’ recorded requests.

## Every reference call

The client column names functions in the [HTTP client][api] except for
[opening a session][session] and the [WebSocket handshake][rtclient].
Server links point to the Rust handlers. The last column names one
[real-server test][tests] for each route.

| Call | Client | Server | Integration test |
| --- | --- | --- | --- |
| `GET /.well-known/fsync.json` | `fetch_discovery` | [`discovery::document`][discovery] | [`signup_first_device`][accounts] |
| `POST /v1/sessions` | `SessionManager::open` | [`sessions::create`][sessions] | [`session_lifecycle`][accounts] |
| `POST /v1/sessions/{session_id}/prove` | `SessionManager::open` | [`sessions::prove`][sessions] | [`session_lifecycle`][accounts] |
| `DELETE /v1/sessions/current` | `session_delete` | [`sessions::delete_current`][sessions] | [`session_lifecycle`][accounts] |
| `POST /v1/accounts` | `account_create` | [`accounts::create`][accountsv] | [`signup_first_device`][accounts] |
| `GET /v1/me` | `me` | [`accounts::me`][accountsv] | [`signup_first_device`][accounts] |
| `GET /v1/accounts/{account_id}/chain` | `chain_get` | [`accounts::chain_get`][accountsv] | [`second_device_primary`][accounts] |
| `POST /v1/accounts/{account_id}/chain` | `chain_append` | [`accounts::chain_append`][accountsv] | [`device_revoke_rotation`][membership] |
| `POST /v1/enrollments` | `enrollment_create` | [`enrollments::create`][enrollments] | [`second_device_primary`][accounts] |
| `GET /v1/enrollments` | `enrollments_list` | [`enrollments::list`][enrollments] | [`second_device_primary`][accounts] |
| `GET /v1/enrollments/{enrollment_id}` | `enrollment_get` | [`enrollments::poll`][enrollments] | [`second_device_primary`][accounts] |
| `DELETE /v1/enrollments/{enrollment_id}` | `enrollment_delete` | [`enrollments::decline`][enrollments] | [`second_device_own_and_decline`][accounts] |
| `POST /v1/recovery/master-blob` | `recovery_master_blob` | [`accounts::recovery_blob`][accountsv] | [`recovery_with_master_key`][accounts] |
| `PUT /v1/me/master-blob` | `master_blob_put` | [`accounts::put_blob`][accountsv] | [`recovery_with_master_key`][accounts] |
| `POST /v1/me/reset` | `reset_start` | [`accounts::reset_start`][accountsv] | [`reset_cancel_and_effect`][accounts] |
| `DELETE /v1/me/reset` | `reset_cancel` | [`accounts::reset_cancel`][accountsv] | [`reset_cancel_and_effect`][accounts] |
| `GET /v1/namespaces/{namespace}` | `namespace` | [`namespaces::namespace`][namespaces] | [`namespaces_and_usage_dedup`][spaces] |
| `GET /v1/me/usage` | `usage` | [`namespaces::me_usage`][namespaces] | [`namespaces_and_usage_dedup`][spaces] |
| `GET /v1/spaces/{space_id}/usage` | `space_usage` | [`namespaces::space_usage`][namespaces] | [`invite_without_history_new_account`][sharing] |
| `POST /v1/spaces` | `space_create` | [`spaces::create`][spacessrv] | [`create_and_find_space`][spaces] |
| `GET /v1/spaces` | `spaces_page`, `space_listing` | [`spaces::list`][spacessrv] | [`create_and_find_space`][spaces], [`partial_listing_preserves_cursors_and_requires_authorization`][http-spaces] |
| `GET /v1/spaces/{space_id}` | `space_get` | [`spaces::get_one`][spacessrv] | [`create_and_find_space`][spaces] |
| `GET /v1/spaces/{space_id}/keyring` | `keyring_get` | [`keyring::read`][keyring] | [`create_and_find_space`][spaces] |
| `POST /v1/keyring` | `keyring_append` | [`keyring::append`][keyring] | [`promotion_with_lease`][membership] |
| `GET /v1/spaces/{space_id}/log` | `log_get` | [`log::read`][log] | [`long_poll_mode`][realtime] |
| `POST /v1/spaces/{space_id}/log` | `log_append` | [`log::append`][log] | [`put_read_roundtrip`][spaces] |
| `POST /v1/spaces/{space_id}/lease` | `lease` | [`log::lease`][log] | [`promotion_with_lease`][membership] |
| `GET /v1/spaces/{space_id}/checkpoints` | `checkpoints` | [`log::checkpoints`][log] | [`checkpoint_truncate_bootstrap`][checkpoints] |
| `DELETE /v1/spaces/{space_id}` | `space_delete` | [`spaces::delete`][spacessrv] | [`delete_space`][versions] |
| `POST /v1/spaces/{space_id}/invites/{invite_id}/send` | `invite_send` | [`invites::send`][invites] | [`invite_self_delivered_and_instance`][sharing] |
| `GET /v1/invites/{invite_id}` | `invite_public` | [`invites::get_public`][invites] | [`invite_self_delivered_and_instance`][sharing] |
| `POST /v1/invites/{invite_id}/accept` | `invite_accept` | [`invites::accept`][invites] | [`invite_self_delivered_and_instance`][sharing] |
| `GET /v1/spaces/{space_id}/invites` | `invites_admin` | [`invites::list_space`][invites] | [`invite_self_delivered_and_instance`][sharing] |
| `GET /v1/me/invites` | `my_invites` | [`invites::list_mine`][invites] | [`invite_self_delivered_and_instance`][sharing] |
| `POST /v1/spaces/{space_id}/reservations` | `reserve` | [`storage::reservations`][storage] | [`put_read_roundtrip`][spaces] |
| `POST /v1/spaces/{space_id}/chunks/have` | `chunks_have` | [`storage::have`][storage] | [`namespaces_and_usage_dedup`][spaces] |
| `PUT /v1/spaces/{space_id}/chunks` | `chunks_put` | [`storage::upload`][storage] | [`put_read_roundtrip`][spaces] |
| `POST /v1/spaces/{space_id}/manifests/{manifest_id}/edges` | `edges` | [`storage::edges`][storage] | [`put_read_roundtrip`][spaces] |
| `POST /v1/spaces/{space_id}/chunks/read` | `chunks_read` | [`storage::read`][storage] | [`put_read_roundtrip`][spaces] |
| `GET /v1/realtime` | `RtConn::handshake` | [`realtime::upgrade`][rtsrv] | [`realtime_raw_protocol`][realtime] |

## Optional storage extensions

The optional [conditional commit](../../PROTOCOL.md#post-v1spacesspace_idcommit)
lets the SDK send a signed change and small files in one request. It still
uses the same space log as the 40 draft calls. See the [write budgets](small-writes.md)
and the [recovery tests](../../crates/fsync-e2e/tests/e2e/compact.rs).

The [small file transfer extensions](../../PROTOCOL.md#optional-small-file-transfers)
are negotiated separately from the 40 draft calls. The SDK automatically groups
eligible uploads and overlapping small downloads. A single reader starts
immediately. Ranges, interactive previews and large file streams keep
their own schedule. If a group fails in transit, the SDK retries eligible
reads individually with fresh authorization and at most four in flight.
The [storage tests](../../crates/fsync-server/tests/storage_http.rs) check
authorization and bounds. The [two-device test](../../crates/fsync-e2e/tests/e2e/storage.rs)
verifies every byte in both confidentiality modes, including an offline reread.
The [client tests](../../crates/fsync-client/src/objects/read_batch/tests.rs)
cover cancellation, malformed replies, isolation and fallback.

## Shared objects across audiences

[Shared references](../../PROTOCOL.md#optional-shared-object-references)
add 17 session endpoints behind operator flags. Enrollment, relationship
indexes, current read grants, per-audience proofs and partial media reads
are separate from the 40 draft calls. The
[application guide](references.md) covers disclosure and local recovery.
Run the [HTTP cases](../../crates/fsync-server/tests/http_references.rs)
and [cross-database cases](../../scripts/test-references.py) independently.

## Client API in §13

Start with the [public Rust handles][sdk]. The [Svelte Drive walkthrough][drive]
uses the [browser worker][worker] for a subset of the SDK. To run a Rust example,
substitute its name for `protocol` and remove `-- --routes` in the first command above.

| Draft capability | Rust implementation | Demonstration or test |
| --- | --- | --- |
| §13.1 Open and find a space | `Sync::open(config, host)`, `space`, `create_space`, `space_by_id` | [`create_and_find_space`][spaces] |
| Write files, metadata and read ranges | `Space::put`, `Node::meta().set`, `Node::read(Some((start, end)))` | [`put_read_roundtrip`][spaces], [`application`][application] |
| Versions and conflicts | `Node::versions`, `at`, `restore`, `conflicts` | [`concurrent_writes_conflict` and `versions_at_restore`][versions] |
| Indexed views and subscriptions | [`Space::define_view`, `View::subscribe`, `publish`][views] | [`application`][application], [local, published and stale views][viewtests] |
| Rich text, presence and tags | [`Space::doc`, `Document::edit_at`, `tag`, `restore`][docsdk], [`Space::set_presence`][live] | [`documents`][documents], [merge tests][doctests], [live tests][livetest] |
| Atomic writes and durable offline queuing | `Space::tx` and `Tx::commit` stage one nonempty transaction as one signed batch via the [outbox][outbox] | [`protocol`][protocol], [`offline_queue_restart_and_lost_ack`][spaces] |
| Invitations and links | [`Space::share`, `complete_invite_for`][inviteclient], `Node::share_link`, `Sync::open_link` | [`protocol`][protocol], [link and role tests][sharing], [browser sharing][drive-sharing] |
| Offline copies and status | [`Space::pin`, `Node::pin`][pins], `Sync::status`, [`Event::StatusChanged`][events] via `Sync::events` | [`protocol`][protocol], [cold restart and promotion tests][pintests] |
| §13.2 Local reads and stable identity | `Space::node_by_id`, `Node::id`, local manifests and on-demand [chunk reads][objects] | [`put_read_roundtrip`][spaces], [offline selections][pintests] |
| Optional typed metadata | [`Space::define_metadata`, `Node::typed_meta`][metadata] with per-application versions | [`application`][application], [migration and validation tests][typedtests] |
| §13.3 Pair, revoke and recover | `request_enrollment`, `await_enrollment`, `devices().approve`, `revoke`, `recover`, `recovery().replace_master_key` | [`protocol`][protocol], [account tests][accounts], [`device_revoke_rotation`][membership] |
| §13.4 Reducers and cursor log | [`Space::register_type`, `log().append`, `read`, `open`, `stream`][streams] | [`application`][application], [`sqlite`][sqlite], [replay tests][streamtest] |
| Content-addressed objects | [`Space::blobs().put` and `get`][blobs] | [`application`][application], [log expiry and blob tests][streamtest] |
| Crypto and key primitives | [Suite 1 library][crypto], [wire types and validators][proto] | [known-answer tests][vectors], [protocol tampering tests][tamper] |

[Machine accounts and delegation][machines] use existing account, chain and
keyring routes. The [service tests][machinetests] cover scoped access, expiry,
attribution, revocation and namespace rules. The [Drive developer tools][tools]
demonstrate the signed log, a reducer and immutable blobs.

## Scope and limitations

- **Route coverage** checks successful wire traffic in the single-node SQLite
  and local-files profile. It does not certify every input, error, transport
  or deployment. Realtime uses WebSocket. WebTransport and hosted storage
  are outside this demo. There is no production security audit.
- **Identities and sharing** use a test issuer and captured mail in this demo.
  Drive uses local accounts and self-delivered invitations. Its links are
  read-only and may unlock retained history. A named invitation can withhold
  history. The recipient preview omits this choice. See [Drive sharing][sharing-guide].
- **Recovery** issues a new master key. A confirmed key cannot be redisplayed.
  Revocation rotates spaces directly where the account has permission. Other
  admins process the account key change. See [client decisions SI-17 and SI-18][decisions].
- **Offline use** requires enough device storage. Pinned copies have a [budget][offline].
  A fresh Drive login needs the server. [Live presence][live-guide] is ephemeral.
  [Documents][doc-guide] have size limits. Earlier named versions can become
  [device-local archives][history] when sharing.
- **Queries and logs** have different verification and retention options.
  [Published views][views-guide] can sample results or verify the full root.
  The [raw log][stream-guide] has a checkpoint floor. Use a named stream for
  state that must survive log pruning.
- **Portability** covers the Rust core, native host and browser Wasm adapter.
  UniFFI and napi bindings are outside scope. The cryptography crate exposes
  primitives for other clients. Drive does not expose unlocked key material
  to developer tools.

[protocol]: ../../crates/fsync-e2e/examples/protocol.rs
[application]: ../../crates/fsync-e2e/examples/application.rs
[documents]: ../../crates/fsync-e2e/examples/documents.rs
[sqlite]: ../../crates/fsync-e2e/examples/sqlite.rs
[calls]: ../../crates/fsync-e2e/src/calls.rs
[coverage]: ../../crates/fsync-e2e/src/coverage.rs
[api]: ../../crates/fsync-client/src/api/mod.rs
[session]: ../../crates/fsync-client/src/session.rs
[rtclient]: ../../crates/fsync-client/src/api/realtime.rs
[discovery]: ../../crates/fsync-server/src/http/discovery.rs
[sessions]: ../../crates/fsync-server/src/http/sessions.rs
[accountsv]: ../../crates/fsync-server/src/http/accounts.rs
[enrollments]: ../../crates/fsync-server/src/http/enrollments.rs
[namespaces]: ../../crates/fsync-server/src/http/namespaces.rs
[spacessrv]: ../../crates/fsync-server/src/http/spaces.rs
[http-spaces]: ../../crates/fsync-server/tests/http_spaces.rs
[keyring]: ../../crates/fsync-server/src/http/keyring.rs
[log]: ../../crates/fsync-server/src/http/log.rs
[invites]: ../../crates/fsync-server/src/http/invites.rs
[storage]: ../../crates/fsync-server/src/http/storage.rs
[rtsrv]: ../../crates/fsync-server/src/http/realtime.rs
[tests]: ../../crates/fsync-e2e/tests/e2e/
[accounts]: ../../crates/fsync-e2e/tests/e2e/accounts.rs
[spaces]: ../../crates/fsync-e2e/tests/e2e/spaces.rs
[sharing]: ../../crates/fsync-e2e/tests/e2e/sharing.rs
[membership]: ../../crates/fsync-e2e/tests/e2e/membership.rs
[versions]: ../../crates/fsync-e2e/tests/e2e/versions.rs
[checkpoints]: ../../crates/fsync-e2e/tests/e2e/checkpoints.rs
[realtime]: ../../crates/fsync-e2e/tests/e2e/realtime.rs
[viewtests]: ../../crates/fsync-e2e/tests/e2e/views.rs
[doctests]: ../../crates/fsync-e2e/tests/e2e/documents.rs
[livetest]: ../../crates/fsync-e2e/tests/e2e/live.rs
[pintests]: ../../crates/fsync-e2e/tests/e2e/pins.rs
[typedtests]: ../../crates/fsync-e2e/tests/e2e/typed_metadata.rs
[streamtest]: ../../crates/fsync-e2e/tests/e2e/streams.rs
[machinetests]: ../../crates/fsync-e2e/tests/e2e/machines.rs
[tamper]: ../../crates/fsync-e2e/tests/e2e/tamper.rs
[sdk]: ../../crates/fsync-client/src/lib.rs
[worker]: ../../crates/fsync-web/src/drive.rs
[inviteclient]: ../../crates/fsync-client/src/invites.rs
[views]: ../../crates/fsync-client/src/views/mod.rs
[docsdk]: ../../crates/fsync-client/src/document/mod.rs
[live]: ../../crates/fsync-client/src/live.rs
[outbox]: ../../crates/fsync-client/src/outbox.rs
[pins]: ../../crates/fsync-client/src/pins.rs
[events]: ../../crates/fsync-client/src/events.rs
[objects]: ../../crates/fsync-client/src/objects/
[metadata]: ../../crates/fsync-client/src/metadata/mod.rs
[streams]: ../../crates/fsync-client/src/streams.rs
[blobs]: ../../crates/fsync-client/src/blobs.rs
[crypto]: ../../crates/fsync-crypto/src/lib.rs
[proto]: ../../crates/fsync-proto/src/lib.rs
[vectors]: ../../crates/fsync-crypto/src/testvectors.rs
[drive]: ../../README.md#try-it-end-to-end
[drive-sharing]: ../../drive/tests/sharing.spec.ts
[machines]: machines.md
[tools]: developer-tools.md
[sharing-guide]: drive.md#sharing-and-deletion
[decisions]: decisions/client.md
[offline]: offline.md
[doc-guide]: documents.md#limits-and-checks
[live-guide]: live.md
[history]: document-checkpoints.md
[views-guide]: views.md
[stream-guide]: streams.md
