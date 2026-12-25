// 针对真实的 `wrangler dev` 做集成测试。先启动 npm run dev，再执行 npm test。
import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { test } from "node:test";
import WebSocket from "ws";

const BASE = process.env.RELAY_URL ?? "http://127.0.0.1:8787";
const WS = BASE.replace(/^http/, "ws") + "/ws";
/** 另一个把 DEVICE_TTL_SECONDS 设为 2 的中转，用来测试设备过期；没有时跳过。 */
const SHORT_TTL = process.env.SHORT_DEVICE_TTL_URL;
const newToken = () => randomBytes(32).toString("base64url");
const newClip = () => ({
  t: "clip",
  id: randomBytes(16).toString("hex"),
  n: randomBytes(12).toString("base64url"),
  c: randomBytes(64).toString("base64url"),
});

/** 打开连接，并把收到的帧排队，避免漏掉紧跟握手而来的消息。 */
async function open(token, url = WS) {
  const ws = new WebSocket(url, { headers: { Authorization: `Bearer ${token}` } });
  const queue = [];
  const waiters = [];
  ws.on("message", (data) => {
    const text = data.toString();
    const waiter = waiters.shift();
    if (waiter) waiter(text);
    else queue.push(text);
  });
  await new Promise((resolve, reject) => {
    ws.once("open", resolve);
    ws.once("error", reject);
  });
  const next = () =>
    new Promise((resolve, reject) => {
      if (queue.length) return resolve(queue.shift());
      const timer = setTimeout(() => reject(new Error("timed out waiting for a frame")), 5000);
      waiters.push((text) => {
        clearTimeout(timer);
        resolve(text);
      });
    });
  // 中转总是先发来已知设备的列表。
  const first = JSON.parse(await next());
  assert.equal(first.t, "devices");
  return {
    ws,
    next,
    devices: first.list,
    send: (value) => ws.send(typeof value === "string" ? value : JSON.stringify(value)),
  };
}

const newDevice = () => randomBytes(16).toString("base64url");
const newHello = (dev) => ({
  t: "hello",
  dev,
  n: randomBytes(12).toString("base64url"),
  c: randomBytes(48).toString("base64url"),
});

test("health check", async () => {
  assert.equal((await fetch(BASE)).status, 200);
});

test("rejects a connection without a valid token", async () => {
  await assert.rejects(open("short"), /401/);
});

test("forwards to peers, acks the sender and replays to late joiners", async () => {
  const token = newToken();
  const a = await open(token);
  const b = await open(token);
  const clip = newClip();
  a.send(clip);
  assert.deepEqual(JSON.parse(await a.next()), { t: "ack", id: clip.id });
  assert.deepEqual(JSON.parse(await b.next()), clip);
  const c = await open(token);
  assert.deepEqual(JSON.parse(await c.next()), { ...clip, replay: true });
  for (const peer of [a, b, c]) peer.ws.terminate();
});

test("replays everything before the first pong", async () => {
  const token = newToken();
  const { put, finish } = files(token);
  const a = await open(token);
  const clip = newClip();
  a.send(clip);
  await a.next();
  const id = newId();
  assert.equal(await put(id, 0, randomBytes(100)), 204);
  assert.equal(await finish(id, newInfo("image", 1)), 204);
  const b = await open(token);
  b.send("ping");
  assert.equal(JSON.parse(await b.next()).id, clip.id);
  assert.equal(JSON.parse(await b.next()).id, id);
  assert.equal(await b.next(), "pong");
  for (const peer of [a, b]) peer.ws.terminate();
});

test("keeps rooms separate", async () => {
  const a = await open(newToken());
  const b = await open(newToken());
  a.send(newClip());
  await a.next();
  b.send("ping");
  assert.equal(await b.next(), "pong"); // 若发生串房，这里会先收到 clip
  a.ws.terminate();
  b.ws.terminate();
});

test("tells devices about each other", async () => {
  const token = newToken();
  const a = await open(token);
  assert.deepEqual(a.devices, []);
  const helloA = newHello(newDevice());
  a.send(helloA);

  const b = await open(token);
  assert.equal(b.devices.length, 1);
  const [listed] = b.devices;
  assert.deepEqual({ dev: listed.dev, n: listed.n, c: listed.c, online: listed.online }, {
    dev: helloA.dev,
    n: helloA.n,
    c: helloA.c,
    online: true,
  });
  assert.ok(typeof listed.seen === "number");

  const helloB = newHello(newDevice());
  b.send(helloB);
  const announced = JSON.parse(await a.next());
  assert.deepEqual({ ...announced, seen: 0 }, { t: "device", dev: helloB.dev, n: helloB.n, c: helloB.c, online: true, seen: 0 });

  // 改名：同一台设备再发一次。
  const renamed = { ...newHello(helloB.dev) };
  b.send(renamed);
  assert.equal(JSON.parse(await a.next()).c, renamed.c);

  // 断开后，其他设备得知它已离线，之后加入的设备仍能看到它。
  b.ws.close();
  const gone = JSON.parse(await a.next());
  assert.equal(gone.t, "device");
  assert.equal(gone.dev, helloB.dev);
  assert.equal(gone.online, false);
  assert.equal(gone.c, renamed.c);

  const c = await open(token);
  const byDevice = Object.fromEntries(c.devices.map((d) => [d.dev, d.online]));
  assert.deepEqual(byDevice, { [helloA.dev]: true, [helloB.dev]: false });

  // 同一台设备的两个连接：断开一个时仍算在线。
  const a2 = await open(token);
  a2.send(helloA);
  await c.next();
  a2.ws.close();
  c.send("ping");
  assert.equal(await c.next(), "pong");
  for (const peer of [a, c]) peer.ws.terminate();
});

test("rejects malformed device information", async () => {
  for (const hello of [
    { ...newHello("short") },
    { ...newHello(newDevice()), n: "x" },
    { ...newHello(newDevice()), c: "a".repeat(3000) },
    { ...newHello(newDevice()), c: "not base64!" },
  ]) {
    const a = await open(newToken());
    const closed = new Promise((resolve) => a.ws.once("close", resolve));
    a.send(hello);
    assert.equal(await closed, 1008);
  }
});

test("closes on malformed frames", async () => {
  const a = await open(newToken());
  const closed = new Promise((resolve) => a.ws.once("close", resolve));
  a.send({ t: "clip", id: "nope" });
  assert.equal(await closed, 1008);
});

const newId = () => randomBytes(16).toString("hex");
const newInfo = (t, chunks) => ({
  t,
  n: randomBytes(12).toString("base64url"),
  c: randomBytes(64).toString("base64url"),
  chunks,
});

function files(token) {
  const call = (method, path, body) =>
    fetch(`${BASE}/files/${path}`, { method, body, headers: { Authorization: `Bearer ${token}` } });
  return {
    put: async (id, index, data) => (await call("PUT", `${id}/${index}`, data)).status,
    finish: async (id, info) => (await call("POST", id, JSON.stringify(info))).status,
    get: async (id, index) => {
      const response = await call("GET", `${id}/${index}`);
      return response.status === 200 ? Buffer.from(await response.arrayBuffer()) : response.status;
    },
  };
}

test("stores a file in chunks, announces it and replays it", async () => {
  const token = newToken();
  const { put, finish, get } = files(token);
  const peer = await open(token);
  const id = newId();
  const chunks = [randomBytes(1024 * 1024 + 28), randomBytes(1000)];
  const info = newInfo("file", 2);
  const { chunks: _, ...frame } = { ...info, id };

  assert.equal(await put(id, 1, chunks[1]), 204);
  assert.equal(await finish(id, info), 409); // 缺少第 0 块
  assert.equal(await put(id, 0, chunks[0]), 204);
  assert.equal(await put(id, 0, chunks[0]), 204); // 重试同一块
  assert.equal(await get(id, 0), 404); // 登记之前不可见
  assert.equal(await finish(id, info), 204);
  assert.equal(await finish(id, info), 204); // 重试不会重复通知
  assert.deepEqual(JSON.parse(await peer.next()), frame);
  peer.send("ping");
  assert.equal(await peer.next(), "pong");

  assert.ok(chunks[0].equals(await get(id, 0)));
  assert.ok(chunks[1].equals(await get(id, 1)));
  assert.equal(await put(id, 0, chunks[1]), 409); // 完成后不可改写
  assert.equal(await files(newToken()).get(id, 0), 404); // 其他房间读不到

  const late = await open(token);
  assert.deepEqual(JSON.parse(await late.next()), { ...frame, replay: true });
  for (const p of [peer, late]) p.ws.terminate();
});

test("accepts an empty file and keeps only the latest image", async () => {
  const token = newToken();
  const { put, finish, get } = files(token);
  assert.equal(await finish(newId(), newInfo("file", 0)), 204);
  const [first, second] = [newId(), newId()];
  for (const id of [first, second]) {
    assert.equal(await put(id, 0, randomBytes(10)), 204);
    assert.equal(await finish(id, newInfo("image", 1)), 204);
  }
  assert.equal(await get(first, 0), 404);
  assert.equal((await get(second, 0)).length, 10);
});

test("forgets devices that stay offline", { skip: !SHORT_TTL && "SHORT_DEVICE_TTL_URL is not set" }, async () => {
  const url = SHORT_TTL.replace(/^http/, "ws") + "/ws";
  const token = newToken();
  const [gone, stays] = [newDevice(), newDevice()];
  const b = await open(token, url);
  b.send(newHello(stays));
  const a = await open(token, url);
  a.send(newHello(gone));
  assert.equal(JSON.parse(await b.next()).online, true);
  a.ws.close();
  assert.equal(JSON.parse(await b.next()).online, false);
  await new Promise((resolve) => setTimeout(resolve, 3000));
  // 一直在线的设备不会过期，离线超过 2 秒的不再列出。
  const c = await open(token, url);
  assert.deepEqual(c.devices.map((d) => [d.dev, d.online]), [[stays, true]]);
  for (const p of [b, c]) p.ws.terminate();
});

test("rejects invalid uploads", async () => {
  const { put, finish, get } = files(newToken());
  assert.equal(await put(newId(), 0, randomBytes(1024 * 1024 + 29)), 413);
  assert.equal(await put(newId(), 96, randomBytes(1)), 413);
  assert.equal(await put("nope", 0, randomBytes(1)), 404);
  assert.equal(await finish(newId(), { t: "file" }), 400);
  assert.equal(await files("short").put(newId(), 0, randomBytes(1)), 401);
});
