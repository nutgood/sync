# Sync admin

The Drive executable serves a Svelte console at `/admin/` for its Sync instance. It works with local SQLite, [PostgreSQL 19](postgresql.md) and [FoundationDB](foundationdb.md). Enable access with [OpenID Connect](#operator-sign-in-with-openid-connect), an administrator key, or both. With neither configured the API is disabled. A user login, a service account and a registration link grant no administrative privileges.

## Enable the console

For a [standalone executable](../drive/INSTALL.md#standalone-executable) on loopback, create a private key once and start the server.

```sh
mkdir -p -m 700 secrets
./drive admin-key --out secrets/admin-token
FSYNC_ADMIN_TOKEN_FILE="$PWD/secrets/admin-token" ./drive --no-setup
```

Open <http://127.0.0.1:8080/admin/> and enter the contents of the file. The key generator refuses to overwrite an existing file. The equivalent server option is `--admin-token-file`. The `--no-setup` flag keeps the initial registration link out of the server log. Create one under **Invitations** when needed.

With a reverse proxy, set `DRIVE_PUBLIC_URL` to the public HTTPS origin without a path. Forward the original Host header. Restrict **both** `/admin` and `/admin/*` to trusted networks or an additional authentication layer. Keep authorization headers, request bodies, invitation links and key files out of logs. Only enable `DRIVE_TRUST_PROXY` with a proxy that overwrites the forwarded client address and is the only client that can connect to Drive.

## Private admin hostname

Set `FSYNC_ADMIN_PUBLIC_URL=https://sync-admin.example.ts.net` or Helm `admin.publicUrl` to give operators their own origin. Route this name **only** on the private network, preserve its Host header and use the same Sync service as the backend. This setting creates no public Ingress or DNS entry. Block `/admin` and `/admin/*` on the public proxy as well. Never forward an arbitrary public Host or forwarded-host header to the private route. Clients connecting directly to the backend can choose their own Host header, so restrict the backend port to trusted proxies.

The private name redirects `/` to `/admin/`. The public API origin refuses admin pages, calls and callbacks. Register the private sign-in callback, for example `https://sync-admin.example.ts.net/admin/oidc/callback`. Do not add this host to the trusted browser apps. Keep the backend's public Sync URL unchanged.

## Operator sign-in with OpenID Connect

Register a dedicated web client with the exact callback `https://drive.example.org/admin/oidc/callback`. Use the [provider requirements](oidc.md#connect-a-provider) for discovery, code exchange, PKCE and signed ID tokens. Require MFA and restrict client access at your provider. The admin console has its own session and authorization policy. It can run without Drive sign-in, a Drive account or an invitation.

```sh
export FSYNC_ADMIN_OIDC_ISSUER=https://login.example.org
export FSYNC_ADMIN_OIDC_NAME="Company sign-in"
export FSYNC_ADMIN_OIDC_CLIENT_ID=sync-admin
export FSYNC_ADMIN_OIDC_CLIENT_SECRET_FILE=/run/secrets/admin-oidc
export FSYNC_ADMIN_OIDC_SUBJECTS='["2841972"]'
export FSYNC_ADMIN_OIDC_GROUPS='["sync-operators"]'
./drive --no-setup
```

Use the exact issuer and the opaque `sub` issued to the **admin client**. Subject identifiers may differ across clients. A match on either an allowed subject or an allowed group grants full administrative access. You may omit either list. At least one entry is required. Lists are JSON arrays of distinct, case-sensitive strings. There is no wildcard, email, domain or account-name matching. Only assign groups that ordinary users cannot create, join or rename.

For groups, configure your provider to put a top-level array of strings in the **signed ID token**. The claim and additional scope both default to `groups`. Override them with `FSYNC_ADMIN_OIDC_GROUP_CLAIM` and `FSYNC_ADMIN_OIDC_GROUP_SCOPE`. Set the scope to an empty string if the provider already includes the claim. An absent or malformed array grants no group membership. Omit both settings for a subject-only policy.

For a public client omit the secret file. Use `FSYNC_ADMIN_OIDC_CA_FILE` to supply a private CA. To reuse the configured Drive client, register **both** callbacks for that client, set `FSYNC_ADMIN_OIDC_USE_DRIVE=true` and configure the admin allowlist. Omit all admin issuer, name, client, secret and CA settings in this case. The two sign-in flows still have separate state, browser proofs and callbacks. Neither accepts the other's session or a bearer token pasted from the provider.

Test access in a fresh tab before retiring the operator key. Keep a separate recovery procedure for a provider outage. The [Compose](../deploy/compose/README.md#administrator-sign-in) and [Helm](../charts/sync/README.md#administrator-sign-in) guides show both options.

## Run the server

| View | Tasks |
| --- | --- |
| Overview | Compare encrypted storage by application and user. Review recent operator actions. |
| Users | Find an account by name, email or ID. Filter by namespace or status. Open it to see owned and shared spaces, charged and reserved bytes, limits, devices, active sessions and service accounts. |
| Service accounts | Open a service to see its owner, grant scope, expiry, role, writer limit and checkpoint access. The owner manages signed permissions in [Drive](impl/machines.md#connect-an-automation-client). |
| Namespaces | Inspect metering and manifest status. Follow the user and service counts to the relevant accounts. |
| Invitations | Create a one-use registration link lasting one hour to seven days. Copy the link when it appears. Revoke an unused link if it is lost. The list stores only its label, digest and timing information. |
| Audit log | Review successful operator sign-ins, explicit sign-outs and changes, with timestamps, a session label and the affected account where applicable. Search the loaded events and load earlier entries as needed. |
| Instance | Check readiness, live connections, database and volume usage, sign-in policy, session lifetime and proxy settings. |

Use **Refresh data** for new totals and search results. Individual accounts and visible account rows are read from storage. List order, filter membership and overview totals can be up to ten seconds old on another API replica. Administrative writes invalidate the local cache. During large scans, the console shares an in-progress refresh. First-time searches and full totals can take longer than opening a single account. Shared data counts toward its owner's quota. Unmetered data is included in stored bytes. Lowering a limit may prevent new writes and keeps existing data intact.

**End session** closes one connection's session. A device with a valid sign-in window can reconnect. **End sessions** also clears that window for the account and requires fresh sign-in. Services use independent keys and can reconnect automatically. **Block device** prevents a specific device from reconnecting. **Suspend** stops access for an account and its services. Restoring an account leaves device blocks and signed revocations in place.

If the owner has requested a reset, their account page shows when they will lose access to their data. Suspending the account puts that reset on hold. When you restore access, the owner has at least seven days to cancel from a device with their primary key. Sync sends the new deadline to the verified email address and records it in the audit log.

Server holds cannot retract previously downloaded copies, remove signed devices or recover encrypted keys. Use the account's own device and sharing controls for cryptographic revocation. The console displays operational metadata, including device and service labels. It has no file browser, password recovery or decryption key.

### Inspect one user’s namespaces

Open **Users**, search for a name, email or account ID, then select the account. The **Namespaces** table separates owned spaces from access granted by others. The counts cover active spaces. Select a namespace to filter the user directory to that application. Use **Refresh data** after a new app’s first write.

![One PostgreSQL-backed user with separate storage for Books, Trails and Drive](impl/drive/admin-namespaces.png)

To reproduce this view, [pair a native app with Drive](oidc.md#pair-a-rust-client-with-drive) and write at least one file in the app. A client ID identifies a sign-in client. A namespace groups spaces. Several devices can use the same namespace.

### Check a space or change where it lives

Under **Users**, open the owner and go to **Space storage**. The
namespace groups spaces by application. Select a space by its ID to
check its confidentiality, pool and layout. **Measure usage** inventories
stored objects. **Review move** estimates the transfer before you start it.
Follow the [move procedure](space-storage.md#moving-a-space), including
the external writer checks for a native space.

When [named pools](space-storage.md#named-storage-pools) are configured,
**Storage defaults** chooses settings for future spaces. Selecting a
server-readable home lets the operator read data in a new home. An
existing encrypted home keeps its original protection.

### Inspect access to older filesystem libraries

For a new native, server-readable root you can [offer a mounted folder](space-storage.md#share-a-mounted-folder-with-everyone).
Select a source from the operator's list. Match the space ID with the owner.
The owner reviews the import and decides whether to share it with everyone.
**Server sharing limit** sets the highest role the owner may grant to all users.
Lower it to pause a grant, or raise it to restore a paused grant after confirmation.

An account with access to [filesystem libraries](filesystem.md) also has a **Filesystem libraries** table. It shows each library and its role. The operator sets grants in the server's mapping file and restarts the API. These libraries store plaintext on the host and have their own usage and retention controls. Their files are outside the space storage totals.

### Check database and disk capacity

**Instance** samples the running database and the primary file volume. Check named pools separately. **Refresh data** takes a new sample. The sample time comes from the server and displays in the browser’s time zone.

![Sync admin connected to a writable PostgreSQL 19 primary using TLS](impl/drive/admin-instance.png)

- **PostgreSQL** shows the connected server version, current database size, the sampled session’s write mode and transport, and open, idle and maximum connections in this Drive process. Writable means the endpoint is a primary and the transaction mode permits writes. The check makes no test write. Restricted statistics can leave size or transport unknown. A proxy between Drive and PostgreSQL can change which connection the database sees.
- **FoundationDB** shows the native client API version and a sampled database read version. Check storage and redundancy using the database cluster’s own monitoring.
- **SQLite** shows the loaded library version and logical database size in pages. The WAL, temporary files and filesystem overhead can require additional space.
- **Server activity** shows live sockets, uptime and the [upload budget](upload-limits.md). PostgreSQL and FoundationDB servers also report write attempts, commits, storage errors and conflicts. PostgreSQL reports connection waits and pool timeouts. **API replicas** lists admitted servers and identifies the current maintenance leader. Expand a row for upload, database and realtime details. **Check now** refreshes just this list. Samples from peers are normally published every two seconds. A delayed or missing sample does not prove the peer is down. The maintenance role can move during a failover.

- **File volume** measures the capacity reported by the filesystem and bytes available to the Drive process. Other workloads on the same filesystem can change both figures. Some provisioners report capacity for the entire backing filesystem. Check the PVC limit separately. **Stored across accounts** counts encrypted usage attributed to accounts. Account quotas do not reserve physical disk space.

Capacity and quota labels use binary units. One GiB is 1,073,741,824 bytes. The API returns byte counts.

## Operator access and recovery

Both sign-in methods issue a short-lived session. Refreshing the same tab keeps the current view and checks the session with the server before showing account data. If the server is briefly unavailable, choose **Retry** without signing in again. Another tab or a fresh navigation needs its own login. The [one-use browser handoff](impl/drive.md#refreshing-a-tab) never stores the operator key. Sessions expire after 30 minutes idle or eight hours total. Automatic progress updates do not count as activity. OIDC sessions also end at ID token expiry. Policy and membership are checked during sign-in. Removing someone from a group does not immediately invalidate a session. Sign out explicitly on shared machines. Rotate a key by generating a new file, updating the configuration, and restarting the process. Restarting a standalone process invalidates its operator sessions. In cluster mode, replicas with the same operator policy share tickets in PostgreSQL. Tickets can outlive a rolling restart. Sign out to revoke a ticket on every replica. Apply a policy change to all replicas and retire those with the old policy. A database crash or primary failover clears these disposable tickets. Omit the key file or set `FSYNC_ADMIN_DISABLE_KEY=true` to disable key login. Remove both the key and admin OIDC settings and restart to disable the API.

The audit log distinguishes key sessions and attributes OIDC actions to a stable issuer and subject fingerprint. Verified email addresses are display hints. Audit changes are committed with their corresponding writes and persist in the metadata database. Include it in your [backup](../drive/INSTALL.md#backup-and-restore) and keep a separate secure copy of deployment credentials.

## Integrate with the API

The same-origin JSON endpoints are under `/admin/api`. Send the administrator key once in the `Authorization: Bearer` header of `POST /login`, then use the returned `session` value as the bearer for subsequent requests. Keep credentials out of URLs. A missing or expired session returns HTTP 401. With administration disabled, the API returns HTTP 404.

| Method and path | Operation |
| --- | --- |
| `GET /config` | Read which login methods are enabled. The allowlist and provider credentials are private. |
| `POST /oidc/start` | Send `{}` and keep the returned `state` and `browser` in this tab while visiting `url`. |
| `POST /oidc/finish` | Check the returned state, then send `state`, `browser`, `code` and the callback's `iss` if present. The proof is single use. |
| `GET /summary?refresh=true` | Refresh the directory and return totals, namespaces, recent events and instance settings. |
| `GET /storage` | Sample database statistics and file volume capacity. A missing measurement is null. No paths or connection strings are returned. |
| `GET /users` | Filter by `q`, `kind` (person or machine), `namespace` or `status`. Page with `offset` and `limit` (maximum 100). |
| `GET /users/{id}` | Inspect one account by full hexadecimal ID. |
| `PATCH /users/{id}` | Send a JSON object with `action`. Supported actions are `quota` with `bytes` (null restores the plan), `plan` with `name`, `suspend`, `restore`, `endSessions`, `endSession` with `session`, and `blockDevice` or `allowDevice` with `device`. |
| `GET /users/{id}/storage` | List the owner’s spaces, policy, pool choices, available sources, sharing limits and move status. Pass `next` back as `after` for the next page. |
| `GET /users/{id}/storage/progress` | Return the same page for automatic polling. This does not extend the session’s idle time. |
| `PATCH /users/{id}/storage` | Send `previous` and `next` defaults. Reload and review on a conflict. |
| `POST /users/{id}/storage/{space}` | Send the last observed operation `revision` (null for a new operation) and a `change`. Actions include attach, withdraw and sharing. A review with a null destination measures usage. See the [request handler](../crates/drive/src/admin/placement.rs). |
| `GET /invitations` | List usable registration links without disclosing the secret codes. |
| `POST /invitations` | Provide `label` and an integer `hours` from 1 through 168. The response contains the registration URL once. |
| `DELETE /invitations/{id}` | Withdraw an unused invitation by digest. |
| `GET /audit` | Read up to 50 entries, newest first. Use `before` with the last event ID to continue. |
| `DELETE /session` | Revoke this operator session. |

Unauthenticated `GET /healthz` reports process health. `GET /readyz` checks the database, the default store and admission. It does not cover [named pools](space-storage.md#when-a-pool-is-offline). Both return empty bodies. The executable also provides `./drive healthcheck --connect 127.0.0.1:8080` for container probes. Use the separate [Prometheus listener](monitoring.md) to track transfer rates, pressure and errors over time without giving the collector operator access.
