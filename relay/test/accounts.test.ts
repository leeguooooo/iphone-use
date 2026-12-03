import { test } from "node:test";
import assert from "node:assert/strict";
import { accountConfig, cleanDevice, IssuerCache, present, verifyToken, TokenError, Account } from "../src/accounts.ts";

const issuer = "https://id.example";
const config = accountConfig({ OIDC_ISSUER: issuer + "/", OIDC_APP_CLIENT_ID: "app", OIDC_CLI_CLIENT_ID: "cli", OIDC_TENANT: "t1" })!;

const enc = (o: unknown) => Buffer.from(typeof o === "string" ? o : JSON.stringify(o)).toString("base64url");

async function keys() {
  const rsa = await crypto.subtle.generateKey({ name: "RSASSA-PKCS1-v1_5", modulusLength: 2048, publicExponent: new Uint8Array([1, 0, 1]), hash: "SHA-256" }, true, ["sign", "verify"]);
  const ec = await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, true, ["sign", "verify"]);
  const rsaJwk = { ...(await crypto.subtle.exportKey("jwk", rsa.publicKey)), kid: "r1" };
  const ecJwk = { ...(await crypto.subtle.exportKey("jwk", ec.publicKey)), kid: "e1" };
  return { rsa, ec, jwks: [rsaJwk, ecJwk] };
}

async function sign(k: Awaited<ReturnType<typeof keys>>, claims: Record<string, unknown>, alg = "RS256", kid = alg === "RS256" ? "r1" : "e1") {
  const head = enc({ alg, kid, typ: "JWT" }) + "." + enc(claims);
  const data = new TextEncoder().encode(head);
  const sig = alg === "RS256"
    ? await crypto.subtle.sign("RSASSA-PKCS1-v1_5", k.rsa.privateKey, data)
    : await crypto.subtle.sign({ name: "ECDSA", hash: "SHA-256" }, k.ec.privateKey, data);
  return head + "." + Buffer.from(sig).toString("base64url");
}

function cacheFor(jwks: unknown[], calls = { n: 0 }) {
  return new IssuerCache(issuer, async (url) => {
    calls.n++;
    if (url.endsWith("/.well-known/openid-configuration")) return Response.json({ jwks_uri: issuer + "/jwks.json" });
    return Response.json({ keys: jwks });
  });
}

const now = 1_800_000_000;
const good = { iss: issuer, aud: "app", sub: "u1", tid: "t1", exp: now + 300, iat: now, token_use: "access" };

test("config defaults audiences to both clients and trims the issuer", () => {
  assert.equal(config.issuer, issuer);
  assert.deepEqual(config.audiences, ["app", "cli"]);
  assert.equal(accountConfig({}), null);
});

test("accepts RS256 and ES256 tokens and derives a stable account id", async () => {
  const k = await keys();
  const cache = cacheFor(k.jwks);
  const a = await verifyToken(await sign(k, good), config, cache, now * 1000);
  const b = await verifyToken(await sign(k, { ...good, aud: ["x", "cli"] }, "ES256"), config, cache, now * 1000);
  assert.equal(a.sub, "u1");
  assert.equal(a.account, b.account);
  assert.match(a.account, /^[0-9a-f]{64}$/);
});

test("rejects wrong issuer, audience, tenant, expiry, signature and token type", async () => {
  const k = await keys();
  const cache = cacheFor(k.jwks);
  const bad = async (claims: Record<string, unknown>, why: RegExp) =>
    assert.rejects(verifyToken(await sign(k, claims), config, cache, now * 1000), (e: Error) => e instanceof TokenError && why.test(e.message));
  await bad({ ...good, iss: "https://evil" }, /issuer/);
  await bad({ ...good, aud: "other" }, /audience/);
  await bad({ ...good, aud: "account", azp: "someone-else" }, /audience/);
  assert.equal((await verifyToken(await sign(k, { ...good, aud: "account", azp: "app" }), config, cache, now * 1000)).sub, "u1");
  await bad({ ...good, tid: "t2" }, /tenant/);
  await bad({ ...good, exp: now - 61 }, /expired/);
  await bad({ ...good, nbf: now + 120 }, /not yet/);
  await bad({ ...good, token_use: "id" }, /access/);
  const token = await sign(k, good);
  const tampered = token.split(".");
  tampered[1] = enc({ ...good, sub: "u2" });
  await assert.rejects(verifyToken(tampered.join("."), config, cache, now * 1000), /bad signature/);
  await assert.rejects(verifyToken(await sign(k, good, "RS256", "nope"), config, cache, now * 1000), /unknown signing key/);
  await assert.rejects(verifyToken("a.b", config, cache, now * 1000), /malformed/);
});

test("an unknown kid refetches the keys at most once a minute", async () => {
  const k = await keys();
  const calls = { n: 0 };
  const cache = cacheFor(k.jwks, calls);
  await verifyToken(await sign(k, good), config, cache, now * 1000);
  const after = calls.n;
  await assert.rejects(verifyToken(await sign(k, good, "RS256", "new"), config, cache, now * 1000 + 1000));
  assert.equal(calls.n, after + 1);
  await assert.rejects(verifyToken(await sign(k, good, "RS256", "new"), config, cache, now * 1000 + 2000));
  assert.equal(calls.n, after + 1);
});

test("device records are validated", () => {
  const id = "abcdefghijklmnopqrstuvwx";
  const d = cleanDevice(id, { kind: "mac", name: "Mac", urls: { relay: "https://r/p/x", lan: ["http://192.168.0.2:44321"] }, extra: 1 }, now);
  assert.deepEqual(d, { id, kind: "mac", name: "Mac", urls: { relay: "https://r/p/x", lan: ["http://192.168.0.2:44321"] } });
  assert.throws(() => cleanDevice("short", { kind: "mac", name: "x" }, now), /device id/);
  assert.throws(() => cleanDevice(id, { kind: "toaster", name: "x" }, now), /kind/);
  assert.throws(() => cleanDevice(id, { kind: "mac" }, now), /name/);
  assert.throws(() => cleanDevice(id, { kind: "mac", name: "x", urls: { relay: "ftp://x" } }, now), /http/);
  const epk = "B" + "a".repeat(86);
  const offer = { relay: "https://r", tunnel: id, epk, expires_at: now + 600 };
  assert.deepEqual(cleanDevice(id, { kind: "iphone", name: "x", share: offer }, now).share, offer);
  assert.throws(() => cleanDevice(id, { kind: "iphone", name: "x", share: { ...offer, expires_at: now + 3600 } }, now), /15 minutes/);
  assert.equal(cleanDevice(id, { kind: "iphone", name: "x", share: null }, now).share, null);
});

test("listing hides lapsed offers and sorts newest first", () => {
  const base = { kind: "iphone", name: "x", created_at: 0 };
  const list = present([
    { ...base, id: "a", updated_at: 1, share: { relay: "https://r", tunnel: "t", epk: "e", expires_at: now - 1 } },
    { ...base, id: "b", updated_at: 2 },
  ], now);
  assert.deepEqual(list.map((d) => d.id), ["b", "a"]);
  assert.equal(list[1].share, null);
});

test("the account object stores, patches, lists and deletes devices", async () => {
  const store = new Map<string, unknown>();
  let alarmAt: number | null = null;
  const storage = {
    getAlarm: async () => alarmAt,
    setAlarm: async (t: number) => { alarmAt = t; },
    get: async (k: string) => store.get(k),
    put: async (k: string, v: unknown) => void store.set(k, structuredClone(v)),
    delete: async (k: string | string[]) => { for (const x of [k].flat()) store.delete(x); return true; },
    deleteAll: async () => store.clear(),
    list: async ({ prefix }: { prefix: string }) => new Map([...store].filter(([k]) => k.startsWith(prefix))),
  };
  const account = new Account({ storage } as unknown as DurableObjectState, {});
  const call = (method: string, path: string, body?: unknown) =>
    account.fetch(new Request("https://account" + path, { method, body: body === undefined ? undefined : JSON.stringify(body) }));
  const id = "dev_0123456789abcdefghijkl";
  let r = await call("PUT", "/v1/devices/" + id, { kind: "iphone", name: "Phone" });
  assert.equal(r.status, 200);
  r = await call("PATCH", "/v1/devices/" + id, { name: "Renamed" });
  assert.equal((await r.json()).name, "Renamed");
  r = await call("PATCH", "/v1/devices/" + "x".repeat(22), { name: "nobody" });
  assert.equal(r.status, 404);
  r = await call("PUT", "/v1/devices/" + id, { kind: "iphone", name: "x".repeat(65) });
  assert.equal(r.status, 400);
  const list = await (await call("GET", "/v1/devices")).json();
  assert.deepEqual(list.devices.map((d: { name: string }) => d.name), ["Renamed"]);
  assert.ok(alarmAt && alarmAt > Date.now(), "a write schedules the daily sweep");
  // The sweep drops a device nobody has seen for 90 days and keeps the rest.
  const old = "old_0123456789abcdefghijk";
  store.set("d:" + old, { id: old, kind: "mac", name: "Old", created_at: 1, updated_at: 1 });
  alarmAt = null;
  await account.alarm();
  assert.equal(store.has("d:" + old), false);
  assert.equal(store.has("d:" + id), true);
  assert.ok(alarmAt, "still devices left: sweep again tomorrow");
  assert.equal((await call("DELETE", "/v1/devices/" + id)).status, 200);
  assert.deepEqual((await (await call("GET", "/v1/devices")).json()).devices, []);
});
