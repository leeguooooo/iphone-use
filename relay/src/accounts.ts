// Accounts: who the caller is (an OpenID Connect access token) and the
// per-account device directory. See docs/design/accounts.md.
//
// Off unless OIDC_ISSUER is set, so a relay deployed without an identity
// provider keeps working as a plain tunnel relay.

export interface AccountEnv {
  ACCOUNTS?: DurableObjectNamespace;
  OIDC_ISSUER?: string;
  OIDC_APP_CLIENT_ID?: string;
  OIDC_CLI_CLIENT_ID?: string;
  OIDC_AUDIENCES?: string;
  OIDC_TENANT?: string;
  OIDC_SCOPES?: string;
  ACCOUNT_URL?: string;
  ACCOUNT_DELETE_URL?: string;
}

export type AccountConfig = {
  issuer: string;
  appClientId: string;
  cliClientId: string;
  audiences: string[];
  tenant: string | null;
  scopes: string;
  accountUrl: string;
  deleteUrl: string | null;
};

export function accountConfig(env: AccountEnv): AccountConfig | null {
  const issuer = env.OIDC_ISSUER?.trim().replace(/\/+$/, "");
  if (!issuer) return null;
  const appClientId = env.OIDC_APP_CLIENT_ID?.trim() ?? "";
  const cliClientId = env.OIDC_CLI_CLIENT_ID?.trim() ?? "";
  const listed = (env.OIDC_AUDIENCES ?? "").split(",").map((s) => s.trim()).filter(Boolean);
  return {
    issuer,
    appClientId,
    cliClientId,
    audiences: listed.length ? listed : [appClientId, cliClientId].filter(Boolean),
    tenant: env.OIDC_TENANT?.trim() || null,
    scopes: env.OIDC_SCOPES?.trim() || "openid profile email",
    accountUrl: env.ACCOUNT_URL?.trim() || issuer,
    deleteUrl: env.ACCOUNT_DELETE_URL?.trim() || null,
  };
}

// ---------------------------------------------------------------- discovery

type Discovery = {
  authorization_endpoint?: string;
  token_endpoint?: string;
  device_authorization_endpoint?: string;
  revocation_endpoint?: string;
  jwks_uri?: string;
};

type Jwk = { kid?: string; kty: string; alg?: string; use?: string; n?: string; e?: string; crv?: string; x?: string; y?: string };

/// Discovery document and JWKS, cached per isolate.
export class IssuerCache {
  private discovery: { at: number; doc: Discovery } | null = null;
  private jwks: { at: number; keys: Jwk[] } | null = null;
  private lastForced = 0;
  private issuer: string;
  private fetcher: (url: string) => Promise<Response>;

  constructor(issuer: string, fetcher: (url: string) => Promise<Response> = (u) => fetch(u)) {
    this.issuer = issuer;
    this.fetcher = fetcher;
  }

  async discover(now = Date.now()): Promise<Discovery> {
    if (this.discovery && now - this.discovery.at < 3_600_000) return this.discovery.doc;
    const response = await this.fetcher(this.issuer + "/.well-known/openid-configuration");
    if (!response.ok) throw new Error("discovery " + response.status);
    const doc = (await response.json()) as Discovery;
    this.discovery = { at: now, doc };
    return doc;
  }

  /// The key with this kid; refetches once (at most once a minute) when the
  /// kid is unknown, so a rotated signing key is picked up.
  async key(kid: string | undefined, now = Date.now()): Promise<Jwk | null> {
    const pick = (keys: Jwk[]) => (kid ? keys.find((k) => k.kid === kid) : keys.length === 1 ? keys[0] : undefined) ?? null;
    if (this.jwks && now - this.jwks.at < 3_600_000) {
      const found = pick(this.jwks.keys);
      if (found || now - this.lastForced < 60_000) return found;
      this.lastForced = now;
    }
    const doc = await this.discover(now);
    if (!doc.jwks_uri) throw new Error("no jwks_uri");
    const response = await this.fetcher(doc.jwks_uri);
    if (!response.ok) throw new Error("jwks " + response.status);
    const body = (await response.json()) as { keys?: Jwk[] };
    this.jwks = { at: now, keys: body.keys ?? [] };
    return pick(this.jwks.keys);
  }
}

// ---------------------------------------------------------------- tokens

export type Principal = { account: string; sub: string; aud: string[]; name?: string; email?: string };

export class TokenError extends Error {}

function b64urlBytes(text: string): Uint8Array {
  const base = text.replace(/-/g, "+").replace(/_/g, "/");
  const padded = base + "=".repeat((4 - (base.length % 4)) % 4);
  const binary = atob(padded);
  const out = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) out[i] = binary.charCodeAt(i);
  return out;
}

function b64urlJson(text: string): Record<string, unknown> {
  return JSON.parse(new TextDecoder().decode(b64urlBytes(text)));
}

/// Verifies an access token: signature (RS256 / ES256) against the issuer's
/// JWKS, iss, aud, exp / nbf / iat (60 s leeway), and tid when configured.
export async function verifyToken(token: string, config: AccountConfig, keys: IssuerCache, nowMs = Date.now()): Promise<Principal> {
  const parts = token.split(".");
  if (parts.length !== 3) throw new TokenError("malformed token");
  let header: Record<string, unknown>;
  let claims: Record<string, unknown>;
  try {
    header = b64urlJson(parts[0]);
    claims = b64urlJson(parts[1]);
  } catch {
    throw new TokenError("malformed token");
  }
  const alg = header.alg;
  if (alg !== "RS256" && alg !== "ES256") throw new TokenError("unsupported alg");
  const jwk = await keys.key(typeof header.kid === "string" ? header.kid : undefined, nowMs);
  if (!jwk) throw new TokenError("unknown signing key");
  const signed = new TextEncoder().encode(parts[0] + "." + parts[1]);
  const signature = b64urlBytes(parts[2]);
  let ok = false;
  if (alg === "RS256") {
    if (jwk.kty !== "RSA") throw new TokenError("key type mismatch");
    const key = await crypto.subtle.importKey("jwk", { kty: "RSA", n: jwk.n, e: jwk.e }, { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" }, false, ["verify"]);
    ok = await crypto.subtle.verify("RSASSA-PKCS1-v1_5", key, signature, signed);
  } else {
    if (jwk.kty !== "EC" || jwk.crv !== "P-256") throw new TokenError("key type mismatch");
    const key = await crypto.subtle.importKey("jwk", { kty: "EC", crv: "P-256", x: jwk.x, y: jwk.y }, { name: "ECDSA", namedCurve: "P-256" }, false, ["verify"]);
    ok = await crypto.subtle.verify({ name: "ECDSA", hash: "SHA-256" }, key, signature, signed);
  }
  if (!ok) throw new TokenError("bad signature");
  if (claims.iss !== config.issuer) throw new TokenError("wrong issuer");
  const aud = Array.isArray(claims.aud) ? claims.aud.filter((a): a is string => typeof a === "string") : typeof claims.aud === "string" ? [claims.aud] : [];
  // Providers such as Keycloak put the client in azp and a resource in aud.
  const azp = typeof claims.azp === "string" ? claims.azp : null;
  if (!aud.some((a) => config.audiences.includes(a)) && !(azp && config.audiences.includes(azp))) throw new TokenError("wrong audience");
  const now = nowMs / 1000;
  if (typeof claims.exp !== "number" || claims.exp + 60 < now) throw new TokenError("expired");
  if (typeof claims.nbf === "number" && claims.nbf - 60 > now) throw new TokenError("not yet valid");
  if (typeof claims.iat === "number" && claims.iat - 60 > now) throw new TokenError("issued in the future");
  if (config.tenant && claims.tid !== config.tenant) throw new TokenError("wrong tenant");
  if (typeof claims.sub !== "string" || !claims.sub) throw new TokenError("no subject");
  if (claims.token_use !== undefined && claims.token_use !== "access") throw new TokenError("not an access token");
  return {
    account: await sha256Hex(config.issuer + "\n" + claims.sub),
    sub: claims.sub,
    aud,
    name: typeof claims.name === "string" ? claims.name : undefined,
    email: typeof claims.email === "string" ? claims.email : undefined,
  };
}

async function sha256Hex(text: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
  return [...new Uint8Array(digest)].map((b) => b.toString(16).padStart(2, "0")).join("");
}

// ---------------------------------------------------------------- devices

export const DEVICE_ID = /^[A-Za-z0-9_-]{22,64}$/;
const KINDS = new Set(["iphone", "ipad", "mac", "phone-daemon"]);
export const MAX_DEVICES = 50;
export const MAX_BODY = 8 * 1024;
export const STALE_SECS = 90 * 24 * 3600;
export const MAX_OFFER_SECS = 15 * 60;

export type Device = {
  id: string;
  kind: string;
  name: string;
  model?: string;
  os?: string;
  app_version?: string;
  urls?: { relay?: string; public?: string; lan?: string[] };
  share?: { relay: string; tunnel: string; epk: string; expires_at: number } | null;
  created_at: number;
  updated_at: number;
};

function shortText(value: unknown, max: number, field: string, required = false): string | undefined {
  if (value === undefined || value === null || value === "") {
    if (required) throw new TokenError(field + " required");
    return undefined;
  }
  if (typeof value !== "string" || value.length > max) throw new TokenError(field + " must be a string of at most " + max + " characters");
  return value;
}

function httpURL(value: unknown, field: string): string | undefined {
  if (value === undefined || value === null || value === "") return undefined;
  if (typeof value !== "string" || value.length > 512) throw new TokenError(field + " must be a URL");
  let url: URL;
  try { url = new URL(value); } catch { throw new TokenError(field + " must be a URL"); }
  if (url.protocol !== "https:" && url.protocol !== "http:") throw new TokenError(field + " must be http(s)");
  return value;
}

/// The fields a client may set, checked; throws TokenError (400) on bad input.
export function cleanDevice(id: string, body: Record<string, unknown>, nowSecs: number): Omit<Device, "created_at" | "updated_at"> {
  if (!DEVICE_ID.test(id)) throw new TokenError("bad device id");
  const kind = shortText(body.kind, 16, "kind", true)!;
  if (!KINDS.has(kind)) throw new TokenError("unknown kind");
  const out: Omit<Device, "created_at" | "updated_at"> = { id, kind, name: shortText(body.name, 64, "name", true)! };
  const model = shortText(body.model, 64, "model");
  const os = shortText(body.os, 64, "os");
  const version = shortText(body.app_version, 32, "app_version");
  if (model) out.model = model;
  if (os) out.os = os;
  if (version) out.app_version = version;
  if (body.urls !== undefined && body.urls !== null) {
    if (typeof body.urls !== "object") throw new TokenError("urls must be an object");
    const u = body.urls as Record<string, unknown>;
    const urls: NonNullable<Device["urls"]> = {};
    const relay = httpURL(u.relay, "urls.relay");
    const pub = httpURL(u.public, "urls.public");
    if (relay) urls.relay = relay;
    if (pub) urls.public = pub;
    if (u.lan !== undefined && u.lan !== null) {
      if (!Array.isArray(u.lan) || u.lan.length > 8) throw new TokenError("urls.lan must be at most 8 URLs");
      urls.lan = u.lan.map((v, i) => httpURL(v, "urls.lan[" + i + "]")!).filter(Boolean);
    }
    out.urls = urls;
  }
  if (body.share !== undefined) out.share = cleanShare(body.share, nowSecs);
  return out;
}

function cleanShare(value: unknown, nowSecs: number): Device["share"] {
  if (value === null) return null;
  if (typeof value !== "object") throw new TokenError("share must be an object or null");
  const s = value as Record<string, unknown>;
  const relay = httpURL(s.relay, "share.relay");
  if (!relay) throw new TokenError("share.relay required");
  if (typeof s.tunnel !== "string" || !DEVICE_ID.test(s.tunnel)) throw new TokenError("bad share.tunnel");
  if (typeof s.epk !== "string" || !/^[A-Za-z0-9_-]{40,140}$/.test(s.epk)) throw new TokenError("bad share.epk");
  const expires = s.expires_at;
  if (typeof expires !== "number" || !Number.isFinite(expires) || expires <= nowSecs || expires > nowSecs + MAX_OFFER_SECS + 60) {
    throw new TokenError("share.expires_at must be within 15 minutes");
  }
  return { relay, tunnel: s.tunnel, epk: s.epk, expires_at: Math.floor(expires) };
}

/// What a listing shows: newest first, lapsed offers as null.
export function present(devices: Device[], nowSecs: number): Device[] {
  return devices
    .map((d) => (d.share && d.share.expires_at <= nowSecs ? { ...d, share: null } : d))
    .sort((a, b) => b.updated_at - a.updated_at);
}

// ---------------------------------------------------------------- HTTP

const issuers = new Map<string, IssuerCache>();
function issuerCache(issuer: string): IssuerCache {
  let cache = issuers.get(issuer);
  if (!cache) issuers.set(issuer, (cache = new IssuerCache(issuer)));
  return cache;
}

function json(body: unknown, status = 200, extra: Record<string, string> = {}): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json", "cache-control": "no-store", ...extra },
  });
}

function oauthError(status: number, error: string, description: string): Response {
  return json({ error, error_description: description }, status, status === 401 ? { "www-authenticate": 'Bearer error="' + error + '"' } : {});
}

/// Requests for "/.well-known/iphone-use" and "/v1/…"; null for anything else.
export async function handleAccounts(request: Request, env: AccountEnv): Promise<Response | null> {
  const url = new URL(request.url);
  if (url.pathname === "/.well-known/iphone-use") {
    const config = accountConfig(env);
    if (!config) return json({ version: 1, accounts: null }, 200, { "access-control-allow-origin": "*" });
    let doc: Discovery;
    try {
      doc = await issuerCache(config.issuer).discover();
    } catch (err) {
      return json({ error: "issuer_unreachable", error_description: String(err) }, 502);
    }
    return json({
      version: 1,
      accounts: {
        issuer: config.issuer,
        app_client_id: config.appClientId,
        cli_client_id: config.cliClientId,
        scopes: config.scopes,
        authorization_endpoint: doc.authorization_endpoint ?? null,
        token_endpoint: doc.token_endpoint ?? null,
        device_authorization_endpoint: doc.device_authorization_endpoint ?? null,
        revocation_endpoint: doc.revocation_endpoint ?? null,
        account_url: config.accountUrl,
        account_delete_url: config.deleteUrl,
      },
    }, 200, { "access-control-allow-origin": "*", "cache-control": "public, max-age=300" });
  }
  if (url.pathname !== "/v1/devices" && !url.pathname.startsWith("/v1/devices/")) return null;
  const config = accountConfig(env);
  if (!config || !env.ACCOUNTS) return json({ error: "accounts_disabled" }, 404);
  const auth = request.headers.get("authorization") ?? "";
  const token = auth.match(/^Bearer\s+(\S+)$/i)?.[1];
  if (!token) return oauthError(401, "invalid_token", "bearer token required");
  let principal: Principal;
  try {
    principal = await verifyToken(token, config, issuerCache(config.issuer));
  } catch (err) {
    if (err instanceof TokenError) return oauthError(401, "invalid_token", err.message);
    return oauthError(503, "temporarily_unavailable", "cannot check the token: " + String(err));
  }
  const forward = new Request("https://account/" + url.pathname.slice(1), {
    method: request.method,
    headers: { "content-type": "application/json" },
    body: request.method === "GET" || request.method === "DELETE" ? undefined : request.body,
  });
  return env.ACCOUNTS.get(env.ACCOUNTS.idFromName(principal.account)).fetch(forward);
}

/// One per account: its devices, in Durable Object storage ("d:<id>").
export class Account implements DurableObject {
  private state: DurableObjectState;

  constructor(state: DurableObjectState, _env: unknown) {
    this.state = state;
  }

  async fetch(request: Request): Promise<Response> {
    const path = new URL(request.url).pathname;
    const now = Math.floor(Date.now() / 1000);
    const id = path.startsWith("/v1/devices/") ? decodeURIComponent(path.slice("/v1/devices/".length)) : null;
    try {
      if (id === null) {
        if (request.method === "GET") return json({ devices: present(await this.all(), now) });
        if (request.method === "DELETE") {
          await this.state.storage.deleteAll();
          return json({ ok: true });
        }
        return json({ error: "method_not_allowed" }, 405);
      }
      if (!DEVICE_ID.test(id)) return json({ error: "invalid_request", error_description: "bad device id" }, 400);
      const existing = await this.state.storage.get<Device>("d:" + id);
      if (request.method === "GET") return existing ? json(present([existing], now)[0]) : json({ error: "not_found" }, 404);
      if (request.method === "DELETE") {
        await this.state.storage.delete("d:" + id);
        return json({ ok: true });
      }
      if (request.method !== "PUT" && request.method !== "PATCH") return json({ error: "method_not_allowed" }, 405);
      if (request.method === "PATCH" && !existing) return json({ error: "not_found" }, 404);
      const text = await request.text();
      if (text.length > MAX_BODY) return json({ error: "invalid_request", error_description: "body too large" }, 413);
      let body: Record<string, unknown>;
      try { body = JSON.parse(text); } catch { return json({ error: "invalid_request", error_description: "body must be JSON" }, 400); }
      if (!body || typeof body !== "object" || Array.isArray(body)) return json({ error: "invalid_request", error_description: "body must be an object" }, 400);
      const merged = request.method === "PATCH" ? { ...existing, ...body } : body;
      const clean = cleanDevice(id, merged as Record<string, unknown>, now);
      if (!existing) {
        const devices = await this.all();
        const stale = devices.filter((d) => d.updated_at < now - STALE_SECS).map((d) => "d:" + d.id);
        if (stale.length) await this.state.storage.delete(stale);
        if (devices.length - stale.length >= MAX_DEVICES) return json({ error: "too_many_devices" }, 409);
      }
      const device: Device = { ...clean, created_at: existing?.created_at ?? now, updated_at: now };
      await this.state.storage.put("d:" + id, device);
      // Daily sweep of devices nobody has seen for STALE_SECS (see alarm()).
      if ((await this.state.storage.getAlarm()) === null) await this.state.storage.setAlarm(Date.now() + 86_400_000);
      return json(present([device], now)[0]);
    } catch (err) {
      if (err instanceof TokenError) return json({ error: "invalid_request", error_description: err.message }, 400);
      throw err;
    }
  }

  /// Drops devices not seen for STALE_SECS; runs daily while any remain.
  async alarm(): Promise<void> {
    const now = Math.floor(Date.now() / 1000);
    const devices = await this.all();
    const stale = devices.filter((d) => d.updated_at < now - STALE_SECS).map((d) => "d:" + d.id);
    if (stale.length) await this.state.storage.delete(stale);
    if (devices.length > stale.length) await this.state.storage.setAlarm(Date.now() + 86_400_000);
  }

  private async all(): Promise<Device[]> {
    const map = await this.state.storage.list<Device>({ prefix: "d:" });
    return [...map.values()];
  }
}
