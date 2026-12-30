# Sign in with OpenID Connect

Drive can use a single external issuer alongside local accounts or as its only sign-in method. The administrator console has a [separate operator policy](admin.md#operator-sign-in-with-openid-connect) and can use its own issuer, the same provider, or an operator key. Changing the issuer or its subject identifiers creates different identities. An email change alone keeps the same Sync account.

## Pocket ID

Create two confidential clients. Give the Drive client the exact browser callback `https://drive.example.org/drive/oidc/callback`. Give the operator client the callback on the [private admin hostname](admin.md#private-admin-hostname). Restrict that client to the operator group in Pocket ID. Leave local login enabled until you have tested registration and recovery.

For example, use the following environment for the API. Supply the two client secrets as separate, read-only files. The default registration policy requires an invitation for new Drive accounts.

```sh
export FSYNC_OIDC_NAME="Pocket ID"
export FSYNC_OIDC_ISSUER=https://id.example.org
export FSYNC_OIDC_CLIENT_ID=drive-client-id
export FSYNC_OIDC_CLIENT_SECRET_FILE=/run/secrets/drive-client
export FSYNC_ADMIN_PUBLIC_URL=https://sync-admin.example.ts.net
export FSYNC_ADMIN_OIDC_NAME="Pocket ID"
export FSYNC_ADMIN_OIDC_ISSUER=https://id.example.org
export FSYNC_ADMIN_OIDC_CLIENT_ID=operator-client-id
export FSYNC_ADMIN_OIDC_CLIENT_SECRET_FILE=/run/secrets/operator-client
export FSYNC_ADMIN_OIDC_GROUPS='["sync-operators"]'
```

Use [OIDC Data Preview](https://pocket-id.org/docs/guides/clients) to check the signed ID token. The [groups scope](https://pocket-id.org/docs/guides/scopes-and-claims) should include the exact case-sensitive group names. A user who declines that scope cannot obtain group-based access. You can instead set `FSYNC_ADMIN_OIDC_SUBJECTS` to the specific operator subject IDs for this client. Confirm that an ordinary user is denied. Only after testing the recovery path, set `FSYNC_ADMIN_DISABLE_KEY=true` to disable key login and `FSYNC_LOCAL_LOGIN=false` to require the provider for Drive.

## Connect a provider

1. Register a web client for the **authorization code** flow. Enable PKCE with S256, the `openid` and `email` scopes, and signed ID tokens. Register the exact redirect URI `https://drive.example.org/drive/oidc/callback`, replacing the origin with your own. Allow query response mode. Do not register a wildcard redirect.
2. Use the provider's exact issuer identifier, including any realm path. The Drive process must reach the issuer's discovery document, key set and token endpoint. The user's browser must reach its authorization endpoint. Use HTTPS. Plain HTTP is supported only with a loopback issuer and a loopback Drive origin for local development.
3. For a confidential client put its secret in a private, single-line file readable by Drive. Use `client_secret_basic` or a provider that advertises `client_secret_post` alone. For a public client omit the secret file.
4. Configure the Drive service and restart it. For a native installation behind a TLS reverse proxy, the following example keeps the default invitation requirement.

```sh
export DRIVE_PUBLIC_URL=https://drive.example.org
export FSYNC_OIDC_ISSUER=https://id.example.org/realms/team
export FSYNC_OIDC_CLIENT_ID=drive
export FSYNC_OIDC_CLIENT_SECRET_FILE=/run/secrets/oidc-client
export FSYNC_OIDC_NAME="Team sign-in"
export FSYNC_ADMIN_TOKEN_FILE=/run/secrets/admin-token
./drive --data /srv/drive --no-setup
```

Keep query strings for `/drive/oidc/callback` out of access logs. Forward the public Host header, preserve the callback path and use the [HTTPS deployment guidance](../drive/INSTALL.md#https-and-other-devices).

| Setting | Effect |
| --- | --- |
| `FSYNC_OIDC_ISSUER` and `FSYNC_OIDC_CLIENT_ID` | Enable browser sign-in. Both are required. |
| `FSYNC_OIDC_CLIENT_SECRET_FILE` | Optional confidential client secret. Changing the file requires a restart. |
| `FSYNC_OIDC_NAME` | Button label. Defaults to “Single sign-on”. |
| `FSYNC_OIDC_CA_FILE` | Additional PEM certificate authorities for server-to-provider requests. Browsers need to trust the provider separately. |
| `FSYNC_OIDC_REGISTRATION` | `invite` by default. Set `open` only if **everyone who can authenticate to this client** should be allowed to create an account. Local sign-ups still require an invitation. |
| `FSYNC_LOCAL_LOGIN` | Defaults to `true`. Set `false` to disable local registration and password login. Requires an OIDC provider. |
| `FSYNC_OIDC_SYNC_CLIENT_IDS` | Comma-separated list of up to 32 additional trusted application client IDs. Empty by default. Omit the variable when unused. |

## First sign-in

If the server requires an invitation, create a link in **Sync admin → Invitations** and open it in the browser that will use Drive. Choose **Continue with** your provider. For a new account, save the recovery key somewhere outside Drive and complete the two-group check.

- **Personal browser.** On the next sign-in, the provider authenticates you and Drive opens the existing encrypted device automatically.
- **New browser or cleared storage.** Sign in with the same provider, then approve the browser on an existing device or enter the recovery key. The provider cannot replace a lost recovery key.
- **Shared browser.** Select **Require a browser password** before continuing to the provider. Drive will ask you to create a local password after sign-in. To add this protection later, sign out and follow the same steps. To remove it, clear **Keep requiring a browser password** and enter the current password. This password stays in the browser. If you forget it, preserve the profile and recover in a new one. Unsynced edits still require the original password.
- **Upgrading an existing device.** Enter the previous browser password once. Check **Keep requiring a browser password** if you want it on future sign-ins. Drive verifies the encrypted replica before changing how the local key is stored. It keeps the same device, files and unsynced changes.

Automatic unlock trusts this browser profile. Drive wraps the replica key using a non-extractable Web Crypto key stored in IndexedDB. Code running on the Drive origin can use that key. [Web Crypto key storage](https://www.w3.org/TR/WebCryptoAPI/#concepts-key-storage) does not guarantee hardware protection. Keep the browser profile and Drive origin private. Sign out when finished, especially on shared computers. Changing the Drive or Sync origin can require enrolling a new device, so finish syncing and check recovery before a move.

Registration is keyed by the exact issuer and subject. Local accounts and provider identities stay separate, even with matching names. For sharing, enter a local username or the recipient's verified provider email. Drive and Sync admin show the address from a signed ID token even if the provider has not verified it. An **Unverified email** label marks these addresses. If the provider supplies no address, Drive shows a stable SSO identifier. Only a verified email can receive invitations or account notices. After verifying an address at the provider, sign in again to refresh it. The owner still verifies the recipient's account ID before granting keys.

## Drive for Mac

[Drive for Mac](../macOS/README.md) uses the Drive web client and its existing HTTPS callback. Deploy the web app with the Mac return page before connecting a Mac. In a split deployment update the Drive UI origin. The Sync API and provider registration can stay as they are. Keep the provider redirect URI at `https://drive.example.org/drive/oidc/callback`.

The Mac starts sign-in in the system browser and holds the per-attempt binding. For a desktop request the return page offers **Open Drive for Mac**. This action hands the authorization code and state to the app on the same computer. The helper checks the callback and uses its original binding to redeem the code with Sync. The app URL carries no Drive grant. On an older website the handoff is missing. Update the web app and restart sign-in from the Mac.

Use the existing Drive account and approve the Mac in **Devices** or enter the account recovery key. The Mac uses the same `org.fsync.drive` namespace as the browser. You do not need a separate public client or a new `FSYNC_OIDC_SYNC_CLIENT_IDS` entry.

## Native Sync applications

By default Drive accepts its own short-lived browser grants. To let a trusted native application present an ID token directly to the Sync API, register **its own** OIDC client with the same issuer and add that client ID to `FSYNC_OIDC_SYNC_CLIENT_IDS`. For example, set it to `org.example.trails,org.example.library`. Never include the browser client ID or the reserved `drive-web` name. Sync then advertises the issuer at `/.well-known/fsync.json`.

The native client runs its own provider flow and verifies its own state, PKCE and nonce. Provide the ID token and its exact client ID to the Sync SDK. The native host's [ID token source](../crates/fsync-client-native/src/handle.rs) can obtain a fresh token when required. Use an ID token with a single audience equal to that application's client ID. Access tokens and ID tokens for unlisted clients are not accepted as login grants. The protocol still requires device proofs and signed session requests. Invited users must first enroll through Drive. For the same account across apps, configure the provider to issue the same subject to these trusted clients.

Allowlisting an app trusts it for the protocol's ID-token operations, including recovery and enrollment requests. Restrict this list to applications you control or trust. It is separate from application namespaces and the signed permissions on each space. For unattended automation, use a [service account](impl/machines.md#connect-an-automation-client) with limited grants instead.

### Pair a Rust client with Drive

The [native CLI](../crates/fsync-client-native/src/bin/fsync.rs) can run a browser sign-in for a public client. The following example uses the application namespace `org.example.trails` and a client ID of `trails-cli`.

1. Register `trails-cli` with your provider as a **public native application** using the authorization code flow, PKCE with S256, and the `openid` and `email` scopes. Use the redirect URI `http://127.0.0.1:41921/fsync/oidc/callback`. The browser and CLI must run on the same machine. Keep your Drive web client’s credentials on the server.
2. Add `trails-cli` to the server’s `FSYNC_OIDC_SYNC_CLIENT_IDS` and restart Drive. Sign in through the provider in Drive and finish setting up the account.
3. From the repository root, build the CLI. Replace both HTTPS addresses below with the server origin and the issuer you registered. Keep the local directory private. It contains the replica and device keys. Use a separate directory for each account and app.

```sh
cargo build --release --locked -p fsync-client-native --features oidc --bin fsync
umask 077
mkdir -p "$HOME/.local/share/trails"
trails_sync() {
  ./target/release/fsync --instance https://drive.example.org \
    --oidc-issuer https://id.example.org/realms/team --oidc-port 41921 \
    --client-id trails-cli --namespace org.example.trails --label Trails \
    --data-dir "$HOME/.local/share/trails" "$@"
}
trails_sync enroll --own-key
```

Open the printed URL in your browser within five minutes. Return to the terminal for the code and fingerprint. In Drive, open **Devices**, check the client ID and namespace and compare both values. Approve only when they match. `--own-key` gives the client a new, recoverable key for its own data. It cannot use that key to open existing Drive files. A holder of the primary key can recover the app key.

If a client requests the primary key, choose **App’s own data** to keep access separate. Selecting **Full account access** and confirming the primary key grants access across apps, including device management. A namespace identifies the application. The account keys determine which encrypted data the device can read. Decline requests you did not start. An app built with the [browser SDK](impl/transfers.md) always requests the primary key and learns which one you chose. If it needs full account access, remove it under **Devices** and pair it again to change your choice.

After approval, use the same shell and replica directory to transfer a file.

```sh
printf '%s\n' 'Meet at the trailhead at nine.' > route.txt
trails_sync put route.txt /route.txt
trails_sync ls
trails_sync get /route.txt downloaded-route.txt
cmp route.txt downloaded-route.txt
```

In **Sync admin → Users**, open the account. The namespace table now lists Drive and Trails separately. Follow a namespace link to see other users of the same app.

The [loopback login adapter](../crates/fsync-client-native/src/oidc.rs) binds only to IPv4 loopback during sign-in. Omit `--oidc-port` when your provider supports a dynamically selected [loopback port](https://www.rfc-editor.org/rfc/rfc8252.html#section-7.3). A fresh device login uses PKCE, state and a nonce. The client keeps the ID token in memory. Later commands try the enrolled device proof first. When the server requires a fresh login, the CLI prints a new private sign-in URL. Protect terminal output and avoid logging provider redirects.

## Operation and troubleshooting

- **Instance** in the console shows the configured issuer and registration policy. The provider is contacted on demand. Successful discovery and signing keys are cached for five minutes. A sign-in with an unknown signing key refreshes them early, at most once a minute. During a provider outage, enabled local sign-in and administrator access remain available. New provider sign-ins have to wait. A native application with an unexpired ID token can still renew its session with the last known signing keys, for up to six hours after they were fetched. Without a usable key, Sync asks clients to retry and does not reject the token. The log shows why the provider’s keys could not be refreshed.
- Start and finish provider login in the same tab within five minutes. Restarting Drive cancels pending sign-ins. Reauthentication with open edits and sign-in for a shared invitation use a separate window. Allow pop-ups for this host.
- Drive exchanges the browser's authorization code on the server. It checks the original tab binding, state, nonce, issuer, signature, audience, authorized party, token times and any supplied access token hash. The browser gets a 15-minute Drive grant in memory. The server retains its digest and account metadata. It does not save provider access or refresh tokens. See [OpenID Connect Core](https://openid.net/specs/openid-connect-core-1_0.html#IDTokenValidation) and [OAuth security best practices](https://www.rfc-editor.org/rfc/rfc9700.html#section-2.1).
- **Use another account** asks the provider to sign in again (`prompt=login`), including after **Back to sign in** or pasting a setup link. Drive also asks again after a refusal or when the provider returns a different account from the one saved on the device. This continues until sign-in succeeds. Cancelling an attempt does not bring the refused account back. This also works in a split deployment whose Sync API is older than the app.
- Signing out of Drive locks that replica. Your provider may keep its own login session. Existing unlocked devices can renew Sync sessions using a device proof for up to 30 days. To remove access immediately, **suspend the account in Sync admin** in addition to disabling it at the provider. A service account uses separate keys.
- With `FSYNC_LOCAL_LOGIN=false`, existing local users cannot sign in again. Test provider sign-in and recovery before changing that setting. Keep the operator key available independently.
- The [browser tests](../drive/tests/oidc.spec.ts) use a loopback provider with disposable credentials. Run `./drive.sh test tests/oidc.spec.ts` to exercise enrollment, recovery, reconnection, native application policy and rejection cases.
