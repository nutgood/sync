# Sync admin

The Drive executable serves a Svelte console at `/admin/` for its Sync instance. It works with both local SQLite and [PostgreSQL 19](postgresql.md). Access is disabled until you configure an administrator key. A user login, a service account and a registration link grant no administrative privileges.

## Enable the console

For a [standalone executable](../drive/INSTALL.md#standalone-executable) on loopback, create a private key once and start the server.

```sh
mkdir -p -m 700 secrets
./drive admin-key --out secrets/admin-token
FSYNC_ADMIN_TOKEN_FILE="$PWD/secrets/admin-token" ./drive --no-setup
```

Open <http://127.0.0.1:8080/admin/> and enter the contents of the file. The key generator refuses to overwrite an existing file. The equivalent server option is `--admin-token-file`. The `--no-setup` flag keeps the initial registration link out of the server log. Create one under **Invitations** when needed.

With a reverse proxy, set `DRIVE_PUBLIC_URL` to the public HTTPS origin without a path. Forward the original Host header. Restrict **both** `/admin` and `/admin/*` to trusted networks or an additional authentication layer. Keep authorization headers, request bodies, invitation links and key files out of logs. Only enable `DRIVE_TRUST_PROXY` with a proxy that overwrites the forwarded client address and is the only client that can connect to Drive.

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

Use **Refresh data** for a new snapshot. Ordinary directory queries reuse a snapshot for up to ten seconds. Administrative writes invalidate it. Shared data counts toward its owner's quota. Unmetered data is included in stored bytes. Lowering a limit may prevent new writes and keeps existing data intact.

**End session** closes one connection's session. A device with a valid sign-in window can reconnect. **End sessions** also clears that window for the account and requires fresh sign-in. Services use independent keys and can reconnect automatically. **Block device** prevents a specific device from reconnecting. **Suspend** stops access for an account and its services. Restoring an account leaves device blocks and signed revocations in place.

Server holds cannot retract previously downloaded copies, remove signed devices or recover encrypted keys. Use the account's own device and sharing controls for cryptographic revocation. The console displays operational metadata, including device and service labels. It has no file browser, password recovery or decryption key.

### Inspect one user’s namespaces

Open **Users**, search for a name, email or account ID, then select the account. The **Namespaces** table separates owned spaces from access granted by others. The counts cover active spaces. Select a namespace to filter the user directory to that application. Use **Refresh data** after a new app’s first write.

![One PostgreSQL-backed user with separate storage for Books, Trails and Drive](impl/drive/admin-namespaces.png)

To reproduce this view, [pair a native app with Drive](oidc.md#pair-a-rust-client-with-drive) and write at least one file in the app. A client ID identifies a sign-in client. A namespace groups spaces. Several devices can use the same namespace.

### Check database and disk capacity

**Instance** samples the running database and the filesystem containing encrypted files. **Refresh data** takes a new sample. The sample time comes from the server and displays in the browser’s time zone.

![Sync admin connected to a writable PostgreSQL 19 primary using TLS](impl/drive/admin-instance.png)

- **PostgreSQL** shows the connected server version, current database size, the sampled session’s write mode and transport, and open, idle and maximum connections in this Drive process. Writable means the endpoint is a primary and the transaction mode permits writes. The check makes no test write. Restricted statistics can leave size or transport unknown. A proxy between Drive and PostgreSQL can change which connection the database sees.
- **SQLite** shows the loaded library version and logical database size in pages. The WAL, temporary files and filesystem overhead can require additional space.
- **File volume** measures the capacity reported by the filesystem and bytes available to the Drive process. Other workloads on the same filesystem can change both figures. Some provisioners report capacity for the entire backing filesystem. Check the PVC limit separately. **Stored across accounts** counts encrypted usage attributed to accounts. Account quotas do not reserve physical disk space.

Capacity and quota labels use binary units. One GiB is 1,073,741,824 bytes. The API returns byte counts.

## Operator access and recovery

The console exchanges its operator key for a random session kept in memory in the current tab. Closing or reloading the document requires another sign-in. Sessions expire after 30 minutes idle or eight hours total. Sign out explicitly on shared machines. Rotate a key by generating a new file, updating the configuration, and restarting the process. Restarting invalidates every operator session. Removing the setting and restarting disables the operator API.

This is a single shared operator credential. The audit log distinguishes sessions. For per-operator attribution, use an identity-aware proxy with its own access records. Audit changes are committed with their corresponding writes and persist in the metadata database. Include it in your [backup](../drive/INSTALL.md#backup-and-restore) and keep a separate secure copy of deployment credentials.

## Integrate with the API

The same-origin JSON endpoints are under `/admin/api`. Send the administrator key once in the `Authorization: Bearer` header of `POST /login`, then use the returned `session` value as the bearer for subsequent requests. Keep credentials out of URLs. A missing or expired session returns HTTP 401. With administration disabled, the API returns HTTP 404.

| Method and path | Operation |
| --- | --- |
| `GET /summary?refresh=true` | Refresh the directory and return totals, namespaces, recent events and instance settings. |
| `GET /storage` | Sample database statistics and file volume capacity. A missing measurement is null. No paths or connection strings are returned. |
| `GET /users` | Filter by `q`, `kind` (person or machine), `namespace` or `status`. Page with `offset` and `limit` (maximum 100). |
| `GET /users/{id}` | Inspect one account by full hexadecimal ID. |
| `PATCH /users/{id}` | Send a JSON object with `action`. Supported actions are `quota` with `bytes` (null restores the plan), `plan` with `name`, `suspend`, `restore`, `endSessions`, `endSession` with `session`, and `blockDevice` or `allowDevice` with `device`. |
| `GET /invitations` | List usable registration links without disclosing the secret codes. |
| `POST /invitations` | Provide `label` and an integer `hours` from 1 through 168. The response contains the registration URL once. |
| `DELETE /invitations/{id}` | Withdraw an unused invitation by digest. |
| `GET /audit` | Read up to 50 entries, newest first. Use `before` with the last event ID to continue. |
| `DELETE /session` | Revoke this operator session. |

For monitoring, unauthenticated `GET /healthz` reports process health. `GET /readyz` checks for the object directory and an accessible metadata store. Both return empty bodies. The executable also provides `./drive healthcheck --connect 127.0.0.1:8080` for container probes.
