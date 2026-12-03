# Accounts: same-account devices without scanning

Status: design for #452 follow-up (branch feat/account-devices). Self-hosting is a first-class case.

## Goal

A person signs in once on each device (iPhone app, Mac daemon). Then:

1. **Phone ↔ phone screen sharing** needs no QR code: the viewer sees the sharing phone in a
   "my devices" list and taps it. Consent (approve in the app + the system broadcast sheet) and
   the 4-digit check code stay exactly as they are.
2. **App ↔ Mac** needs no pairing QR: the app lists the Macs signed in to the same account and
   connects; the daemon accepts the account's token instead of a pairing code.

Signing in is optional. The QR flows stay and work without an account.

## Parties

| Party | What it is | Default deployment | Self-hosted |
| --- | --- | --- | --- |
| Identity provider (IdP) | any OpenID Connect provider with authorization code + PKCE (app) and RFC 8628 device code (Mac CLI) | account.leeguoo.com (cloudflare-sso), tenant `tenant-iphone-use` | your own cloudflare-sso, Keycloak, Authentik, Zitadel… |
| Relay | `relay/` Cloudflare Worker: tunnels + the account device directory | iphone-use-relay.leeguoo.com | `wrangler deploy` with your own vars |
| App | Phone Use Remote | — | set the relay address in Settings |
| Daemon | iphone-use on a Mac (or on a phone) | — | `iphone-use login --relay <url>` |

Everything a client needs to know about the IdP comes from the relay, so a self-hosted setup is
configured in one place: the relay's vars.

## Relay configuration (vars)

| Var | Meaning |
| --- | --- |
| `OIDC_ISSUER` | issuer URL, e.g. `https://account.leeguoo.com`. Unset: accounts are off (routes below answer 404 `accounts_disabled`). |
| `OIDC_APP_CLIENT_ID` | client id the iPhone app uses (code + PKCE, redirect `iphoneuse://oauth/callback`) |
| `OIDC_CLI_CLIENT_ID` | client id the daemon uses (device code grant + refresh_token) |
| `OIDC_AUDIENCES` | optional, comma separated; accepted `aud` values. Default: the two client ids above. |
| `OIDC_TENANT` | optional; when set the token's `tid` claim must equal it (cloudflare-sso puts both clients in one tenant so `sub` is the same person on both). |
| `OIDC_SCOPES` | optional, default `openid profile email` |
| `ACCOUNT_DELETE_URL` | optional; an endpoint the app calls with `DELETE` + the access token to delete the account at the IdP (cloudflare-sso: `<issuer>/api/account`). Unset: the app links to the IdP's account page instead. |
| `ACCOUNT_URL` | optional; web page to manage the account. Default: the issuer. |

The relay fetches `<issuer>/.well-known/openid-configuration` and its `jwks_uri` (cached 1 h; an
unknown `kid` forces one refetch, at most once a minute).

## Relay HTTP API

### `GET /.well-known/iphone-use`

Public. What clients need to sign in.

	{ "version": 1,
	  "accounts": { "issuer": "...", "app_client_id": "...", "cli_client_id": "...",
	                "scopes": "openid profile email",
	                "authorization_endpoint": "...", "token_endpoint": "...",
	                "device_authorization_endpoint": "...", "revocation_endpoint": "...|null",
	                "account_url": "...", "account_delete_url": "...|null" } }

`accounts` is `null` when `OIDC_ISSUER` is unset. Endpoints are copied from the IdP's discovery
document so clients make one request.

### Authentication of `/v1/*`

`Authorization: Bearer <access token>` from the IdP. The relay checks: signature (RS256 or ES256)
against JWKS by `kid`; `iss` equals `OIDC_ISSUER`; `aud` (string or array) intersects the accepted
audiences; `exp` in the future (60 s leeway); `nbf`/`iat` not in the future; `tid` when `OIDC_TENANT`
is set. The account is `sha256(iss + "\n" + sub)` (hex) — one Durable Object (`ACCOUNTS`
namespace) per account. Errors: `401 {"error":"invalid_token","error_description":...}`.

### Device records

	{ "id": "<22-64 chars [A-Za-z0-9_-], chosen by the device, stable per install>",
	  "kind": "iphone" | "ipad" | "mac" | "phone-daemon",
	  "name": "Leo's iPhone",               // <= 64 chars, user-editable
	  "model": "iPhone14,5",                // optional, <= 64
	  "os": "iOS 27.0",                     // optional, <= 64
	  "app_version": "0.31.0",              // optional, <= 32
	  "urls": {                              // optional; how to reach a daemon
	    "relay": "https://relay/p/<tunnel>", // through the relay tunnel
	    "public": "https://...",             // the user's own tunnel / public URL
	    "lan": ["http://192.168.0.5:44321"]  // tried first by apps on the same network
	  },
	  "share": {                              // optional; a screen-share offer (iPhone)
	    "relay": "https://relay", "tunnel": "<share tunnel id>",
	    "epk": "<base64url P-256 x963 public key of the sharer's ephemeral key>",
	    "expires_at": 1764800000              // unix seconds, <= now + 15 min
	  },
	  "updated_at": 1764790000,              // set by the relay
	  "created_at": 1764700000 }             // set by the relay

Limits: body <= 8 KiB, at most 50 devices per account, `lan` at most 8 entries, every URL
http(s) and <= 512 chars. Devices not updated for 90 days are dropped by a daily sweep (a Durable Object alarm).

| Route | Does |
| --- | --- |
| `GET /v1/devices` | `{ "devices": [...] }`, newest `updated_at` first; expired `share` offers are returned as `null`. |
| `PUT /v1/devices/<id>` | create or replace this device (body = record without `updated_at`/`created_at`); answers the stored record. |
| `PATCH /v1/devices/<id>` | merge top-level fields (e.g. `{"share": null}`, `{"name": "..."}`); 404 if unknown. |
| `DELETE /v1/devices/<id>` | remove one device (sign out on that device, or "remove" from another). |
| `DELETE /v1/devices` | remove all (account deletion). |

The directory is not secret-bearing: no keys that decrypt anything, no tokens. Daemon access still
needs the daemon's own check (below); a share still needs ECDH + consent.

## Phone ↔ phone sharing without a QR code

The sharer A (signed in) taps "Let my devices view":

1. A makes the share record as today (tunnel id, tunnel key), but instead of a random 32-byte
   secret it makes an **ephemeral P-256 key pair** eA. The record keeps eA's private key; `secret`
   stays empty until a viewer arrives.
2. A writes `share: {relay, tunnel, epk: eA.pub, expires_at: now+15 min}` to its own device record.
3. The viewer B (same account) sees the offer in `GET /v1/devices`, makes its own ephemeral eB and
   derives `secret = HKDF-SHA256(ikm: ECDH(eB, eA.pub), salt: tunnel id, info: "iphone-use/share/account/v1" || eA.pub || eB.pub, 32 bytes)`.
   From here B is exactly a QR viewer with invite `(relay, tunnel, secret, A's name)`.
4. B's `POST /share/join` carries `x-share-epk: <eB.pub base64url>`. A derives the same secret,
   **locks it in** (stores it in the record, forgets eA) and verifies the request as usual. A later
   request with a different `x-share-epk` fails verification (401). A clears `share` in the
   directory once locked.
5. The check code is `matchCode` over that secret, as today. A relay (or anyone controlling the
   directory) that swaps either public key ends up with different secrets on A and B, so the codes
   differ and nothing decrypts. Same-account is not consent: A still approves and still starts the
   broadcast from the system sheet.

## App ↔ Mac without pairing

Daemon side (`iphone-use login --account`; plain `iphone-use login` keeps making the one-time browser link that `install.sh` relies on):

1. `iphone-use login --account [--relay <url>]` (default relay `https://iphone-use-relay.leeguoo.com`, or
   `IPHONE_USE_RELAY_URL`) fetches `/.well-known/iphone-use`, runs the device code grant with
   `cli_client_id`, prints `verification_uri_complete` + the user code (and a terminal QR), polls the
   token endpoint, and writes `<state dir>/account.json` (0600): `{relay, issuer, client_id,
   app_client_id, sub, name/email, refresh_token, device_id}`. It does **not** refresh afterwards:
   the running daemon is the only process that refreshes (cloudflare-sso revokes the whole session
   when a rotated refresh token is reused).
2. The running daemon notices `account.json` (startup + file mtime poll), refreshes the access
   token when needed, keeps the relay tunnel up (signing in turns the relay on unless
   `IPHONE_USE_RELAY_URL=off`), and `PUT /v1/devices/<device_id>` with `kind: "mac"`, its name
   (ComputerName), and `urls` = `{relay: public_url, public: IPHONE_USE_PUBLIC_URL?, lan: lan_urls}`
   every 10 min and when addresses change.
3. `iphone-use logout` deletes the device record (using a fresh access token from the daemon, or
   the refresh token if the daemon is down), revokes the refresh token, removes `account.json`.
   `iphone-use account` prints who is signed in and the device id.

App → daemon: `POST /pair` JSON `{"account_token": "<app access token>"}`. The daemon accepts it
when the JWT verifies (same rules as the relay, issuer from `account.json`, JWKS fetched from the
issuer) **and** `aud` contains `app_client_id` **and** `sub` equals the signed-in `sub` (and `tid`
matches the daemon's own token's `tid` if present). The answer is the same as a redeemed pairing
code: session cookie + `device_token` + `lan_urls` + `lan_key`. Failures count against the
existing auth limiter. A daemon that is not signed in answers `401 {"error":"account_not_signed_in"}`.

The app lists `kind: mac|phone-daemon` devices from the directory, picks the address like a
scanned pairing link (LAN first via `/pair/probe`, then `public`, then `relay`), sends
`account_token`, and stores the result as a normal paired connection.

**What the relay can do.** For a Mac reached through the relay, TLS ends at the relay, so the
relay operator sees the app's access token on its way to `POST /pair` (and, as before, the
session cookie and device token on every later request). Whoever runs the relay can therefore pair
with a signed-in Mac; this is the same trust the relay already had for daemons reached through it.
Self-host the relay to remove that party. Phone-to-phone shares do not have this property (ECDH).
Signing in turns the daemon's relay tunnel on unless `IPHONE_USE_RELAY_URL=off`. The app sends the
account token only to HTTPS addresses (relay or public), never to a LAN `http://` address.

Accepted tokens (relay and daemon): `aud` contains the client, or `azp` equals it (providers that
put a resource in `aud`, such as Keycloak); `token_use`, when present, must be `access`. Tested
end to end with cloudflare-sso only.

## App sign-in

- `ASWebAuthenticationSession` to `authorization_endpoint` with PKCE (S256), redirect
  `iphoneuse://oauth/callback`, `prefersEphemeralWebBrowserSession = false`. The IdP's hosted page
  offers Sign in with Apple alongside other methods.
- Tokens live in the app's Keychain (not the share keychain group: the broadcast extension never
  sees or refreshes them). Only the app refreshes.
- Settings › Account: signed-in name/email, this device's name (editable), devices list with
  "remove", sign out (deletes this device's record, revokes the refresh token), delete account
  (`DELETE ACCOUNT_DELETE_URL`, then `DELETE /v1/devices`, then local sign-out).

## Self-hosting checklist

1. Run an OIDC provider. Register two public clients:
   - app: grant `authorization_code` + PKCE + `refresh_token`, redirect `iphoneuse://oauth/callback`;
   - cli: grant `urn:ietf:params:oauth:grant-type:device_code` + `refresh_token`.
   Put both in one tenant/realm so `sub` is the same person on both.
2. Deploy `relay/` with `OIDC_ISSUER`, `OIDC_APP_CLIENT_ID`, `OIDC_CLI_CLIENT_ID` (+ optional vars).
3. App: Settings › Account › Server → your relay URL. Mac: `iphone-use login --relay <url>`.
