import { DurableObject } from "cloudflare:workers";

export interface Env {
  ROOMS: DurableObjectNamespace<Room>;
  CLIP_TTL_SECONDS?: string;
  FILE_TTL_SECONDS?: string;
  DEVICE_TTL_SECONDS?: string;
  /** 可选：逗号分隔的房间 ID。设置后只有这些房间可以使用本中转。 */
  ALLOWED_ROOMS?: string;
}

interface Clip {
  t: "clip";
  id: string;
  n: string;
  c: string;
}

interface StoredClip {
  clip: Clip;
  expires: number;
}

/** 文件名、大小等信息也是密文；中转只知道类别、块数和总字节数。 */
interface FileInfo {
  t: "file" | "image";
  n: string;
  c: string;
  chunks: number;
}

type FileRow = { id: string; t: string; n: string; c: string };

/** 设备的名称等信息也是密文；中转只知道设备的随机标识和最后在线的时间。 */
interface Hello {
  t: "hello";
  dev: string;
  n: string;
  c: string;
}

type DeviceRow = { dev: string; n: string; c: string; seen: number };

/** 连接上附带的信息，休眠后仍然保留。 */
type Attachment = { dev?: string };

const MAX_FRAME = 1_000_000;
const MAX_DEVICES = 32;
const DEFAULT_TTL_SECONDS = 3600;

/** 与客户端一致：每块明文 1 MiB，另加 12 字节 nonce 和 16 字节校验值。 */
const MAX_CHUNK = 1024 * 1024 + 28;
/** 单个文件最多 100 MB，即 Cloudflare 免费和 Pro 套餐的请求体上限。 */
const MAX_CHUNKS = Math.ceil(100_000_000 / (1024 * 1024));
const MAX_INFO = 16_384;
/** 设备信息的密文上限。 */
const MAX_DEVICE_INFO = 2048;
/** 每个房间记住的设备数；超出时忘掉最久没有上线的。 */
const MAX_KNOWN_DEVICES = 64;
/** 默认 7 天没有上线的设备不再列出，例如已经卸载的。 */
const DEFAULT_DEVICE_TTL_SECONDS = 7 * 24 * 3600;
/** 每个房间暂存的文件总量。免费套餐中一个 Durable Object 最多存 1 GB。 */
const ROOM_QUOTA = 500_000_000;

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const path = new URL(request.url).pathname;
    if (path === "/") return new Response("clipsync relay ok\n");
    if (path === "/ws") {
      if (request.headers.get("Upgrade")?.toLowerCase() !== "websocket") {
        return new Response("expected websocket\n", { status: 426 });
      }
    } else if (!path.startsWith("/files/")) {
      return new Response("not found\n", { status: 404 });
    }

    const auth = request.headers.get("Authorization") ?? "";
    const token = /^Bearer ([A-Za-z0-9_-]{43})$/.exec(auth)?.[1];
    if (!token) return new Response("unauthorized\n", { status: 401 });

    // 房间 ID 是令牌的哈希：持有令牌才能算出房间，因此不需要账号或数据库。
    const room = await sha256Hex(token);
    const allowed = (env.ALLOWED_ROOMS ?? "").split(",").map((s) => s.trim()).filter(Boolean);
    if (allowed.length > 0 && !allowed.includes(room)) {
      return new Response("room not allowed\n", { status: 403 });
    }
    return env.ROOMS.get(env.ROOMS.idFromName(room)).fetch(request);
  },
};

/** 一个密钥对应一个房间。只转发密文，服务端无法解密。 */
export class Room extends DurableObject<Env> {
  /**
   * 表是否已经建好。房间只在第一次保存内容时才建表：任何格式正确的令牌都对应一个房间，
   * 如果一连接就建表，随便试一个令牌都会留下一份永远不会清理的存储。
   */
  private tables: boolean;

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    // 心跳由运行时直接应答，不会唤醒休眠中的对象。
    // 客户端还依赖一点：连接时补发的内容总是先于第一个 pong 到达。
    ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
    const existing = ctx.storage.sql
      .exec("SELECT name FROM sqlite_master WHERE type = 'table' AND name IN ('files', 'chunks', 'devices')")
      .toArray();
    this.tables = existing.length > 0;
    // 旧版本建过表的房间可能还缺后来加入的表。
    if (this.tables) this.createTables();
  }

  /** 保存内容之前调用。 */
  private createTables(): void {
    this.tables = true;
    this.ctx.storage.sql.exec(`
      CREATE TABLE IF NOT EXISTS files (
        id TEXT PRIMARY KEY, t TEXT, n TEXT, c TEXT,
        ready INTEGER NOT NULL DEFAULT 0, bytes INTEGER NOT NULL DEFAULT 0, expires INTEGER NOT NULL
      );
      CREATE TABLE IF NOT EXISTS chunks (file TEXT, idx INTEGER, data BLOB, PRIMARY KEY (file, idx));
      CREATE TABLE IF NOT EXISTS devices (dev TEXT PRIMARY KEY, n TEXT, c TEXT, seen INTEGER NOT NULL);
    `);
  }

  async fetch(request: Request): Promise<Response> {
    const path = new URL(request.url).pathname;
    return path === "/ws" ? this.join() : this.file(request, path);
  }

  private async join(): Promise<Response> {
    if (this.ctx.getWebSockets().length >= MAX_DEVICES) {
      return new Response("too many devices\n", { status: 429 });
    }
    const latest = await this.ctx.storage.get<StoredClip>("latest");

    const pair = new WebSocketPair();
    const client = pair[0];
    const server = pair[1];
    this.ctx.acceptWebSocket(server);
    const now = Date.now();
    // 新客户端收到这一帧后才发送自己的信息，旧中转不会发它，旧客户端会忽略它。
    server.send(JSON.stringify({ t: "devices", list: this.knownDevices(now) }));
    if (latest && latest.expires > now) {
      server.send(JSON.stringify({ ...latest.clip, replay: true }));
    }
    if (this.tables) {
      const files = this.ctx.storage.sql.exec<FileRow>(
        "SELECT id, t, n, c FROM files WHERE ready = 1 AND expires > ? ORDER BY expires",
        now,
      );
      for (const file of files) server.send(JSON.stringify({ ...file, replay: true }));
    }
    return new Response(null, { status: 101, webSocket: client });
  }

  async webSocketMessage(ws: WebSocket, message: string | ArrayBuffer): Promise<void> {
    if (typeof message !== "string") return ws.close(1003, "text frames only");
    if (message.length > MAX_FRAME) return ws.close(1009, "message too big");
    if (parseObject(message)?.t === "hello") {
      const hello = parseHello(message);
      return hello ? this.hello(ws, hello) : ws.close(1008, "invalid message");
    }
    const clip = parseClip(message);
    if (!clip) return ws.close(1008, "invalid message");

    const ttl = ttlSeconds(this.env.CLIP_TTL_SECONDS);
    if (ttl > 0) {
      const expires = Date.now() + ttl * 1000;
      await this.ctx.storage.put<StoredClip>("latest", { clip, expires });
      await this.cleanUpAt(expires);
    }

    this.broadcast(clip, ws);
    ws.send(JSON.stringify({ t: "ack", id: clip.id }));
  }

  private broadcast(frame: object, except?: WebSocket): void {
    const text = JSON.stringify(frame);
    for (const peer of this.ctx.getWebSockets()) {
      if (peer === except) continue;
      try {
        peer.send(text);
      } catch {
        // 对端正在断开；它重连后会通过 replay 补收。
      }
    }
  }

  async webSocketClose(ws: WebSocket, code: number): Promise<void> {
    try {
      ws.close(code);
    } catch {
      // 1005/1006 等保留状态码不能回传，忽略即可。
    }
    this.left(ws);
  }

  async webSocketError(ws: WebSocket): Promise<void> {
    this.left(ws);
  }

  // ---- 设备 ----

  /** 一台设备上线，或者改了名称。 */
  private async hello(ws: WebSocket, hello: Hello): Promise<void> {
    const now = Date.now();
    const previous = (ws.deserializeAttachment() as Attachment | null)?.dev;
    ws.serializeAttachment({ dev: hello.dev } satisfies Attachment);
    this.createTables();
    const sql = this.ctx.storage.sql;
    sql.exec(
      `INSERT INTO devices (dev, n, c, seen) VALUES (?1, ?2, ?3, ?4)
       ON CONFLICT (dev) DO UPDATE SET n = ?2, c = ?3, seen = ?4`,
      hello.dev,
      hello.n,
      hello.c,
      now,
    );
    sql.exec(
      "DELETE FROM devices WHERE dev NOT IN (SELECT dev FROM devices ORDER BY seen DESC LIMIT ?)",
      MAX_KNOWN_DEVICES,
    );
    await this.cleanUpAt(now + this.deviceTtl());
    this.broadcast({ t: "device", dev: hello.dev, n: hello.n, c: hello.c, online: true, seen: now }, ws);
    if (previous && previous !== hello.dev) this.wentOffline(previous, ws);
  }

  /** 连接断开；同一台设备没有其他连接时，告诉其他设备它已离线。 */
  private left(ws: WebSocket): void {
    const dev = (ws.deserializeAttachment() as Attachment | null)?.dev;
    if (dev) this.wentOffline(dev, ws);
  }

  private wentOffline(dev: string, closing: WebSocket): void {
    if (!this.tables || this.onlineDevices(closing).has(dev)) return;
    const sql = this.ctx.storage.sql;
    const now = Date.now();
    const [row] = sql
      .exec<DeviceRow>("UPDATE devices SET seen = ? WHERE dev = ? RETURNING dev, n, c, seen", now, dev)
      .toArray();
    if (row) this.broadcast({ t: "device", ...row, online: false }, closing);
  }

  /** 有连接的设备。`except` 是正在关闭、不再计入的连接。 */
  private onlineDevices(except?: WebSocket): Set<string> {
    const online = new Set<string>();
    for (const peer of this.ctx.getWebSockets()) {
      if (peer === except) continue;
      const dev = (peer.deserializeAttachment() as Attachment | null)?.dev;
      if (dev) online.add(dev);
    }
    return online;
  }

  private knownDevices(now: number): object[] {
    if (!this.tables) return [];
    const online = this.onlineDevices();
    return this.ctx.storage.sql
      .exec<DeviceRow>("SELECT dev, n, c, seen FROM devices WHERE seen > ? ORDER BY seen DESC", now - this.deviceTtl())
      .toArray()
      .map((row) => ({ ...row, online: online.has(row.dev) }));
  }

  // ---- 文件 ----

  /**
   * PUT  /files/<id>/<序号>  上传一块
   * POST /files/<id>         全部传完后登记，并通知其他设备
   * GET  /files/<id>/<序号>  下载一块
   */
  private async file(request: Request, path: string): Promise<Response> {
    const match = /^\/files\/([0-9a-f]{32})(?:\/(\d{1,3}))?$/.exec(path);
    if (!match) return new Response("not found\n", { status: 404 });
    const id = match[1]!;
    const ttl = ttlSeconds(this.env.FILE_TTL_SECONDS);
    if (ttl === 0) return new Response("file transfer is disabled\n", { status: 403 });

    if (match[2] === undefined) {
      if (request.method !== "POST") return new Response("method not allowed\n", { status: 405 });
      return this.finishFile(request, id, ttl);
    }
    const index = Number(match[2]);
    if (index >= MAX_CHUNKS) return new Response("file too big\n", { status: 413 });
    if (request.method === "GET") return this.readChunk(id, index);
    if (request.method === "PUT") return this.writeChunk(request, id, index, ttl);
    return new Response("method not allowed\n", { status: 405 });
  }

  private readChunk(id: string, index: number): Response {
    if (!this.tables) return new Response("not found\n", { status: 404 });
    const [row] = this.ctx.storage.sql
      .exec<{ data: ArrayBuffer }>(
        `SELECT data FROM chunks JOIN files ON files.id = chunks.file
         WHERE file = ? AND idx = ? AND ready = 1 AND expires > ?`,
        id,
        index,
        Date.now(),
      )
      .toArray();
    if (!row) return new Response("not found\n", { status: 404 });
    return new Response(row.data, { headers: { "Content-Type": "application/octet-stream" } });
  }

  private async writeChunk(request: Request, id: string, index: number, ttl: number): Promise<Response> {
    const data = await readBody(request, MAX_CHUNK);
    if (data instanceof Response) return data;

    this.createTables();
    const sql = this.ctx.storage.sql;
    const expires = Date.now() + ttl * 1000;
    const [file] = sql.exec<{ ready: number }>("SELECT ready FROM files WHERE id = ?", id).toArray();
    if (file?.ready) return new Response("already complete\n", { status: 409 });
    const [old] = sql
      .exec<{ size: number }>("SELECT LENGTH(data) AS size FROM chunks WHERE file = ? AND idx = ?", id, index)
      .toArray();
    const added = data.byteLength - (old?.size ?? 0);
    this.makeRoom(id, added);
    sql.exec(
      `INSERT INTO files (id, bytes, expires) VALUES (?1, ?2, ?3)
       ON CONFLICT (id) DO UPDATE SET bytes = bytes + ?2, expires = ?3`,
      id,
      added,
      expires,
    );
    sql.exec("INSERT OR REPLACE INTO chunks (file, idx, data) VALUES (?, ?, ?)", id, index, data);
    await this.cleanUpAt(expires);
    return new Response(null, { status: 204 });
  }

  private async finishFile(request: Request, id: string, ttl: number): Promise<Response> {
    const body = await readBody(request, MAX_INFO);
    if (body instanceof Response) return body;
    const info = parseFileInfo(new TextDecoder().decode(body));
    if (!info) return new Response("invalid file info\n", { status: 400 });

    this.createTables();
    const sql = this.ctx.storage.sql;
    const [file] = sql.exec<{ ready: number }>("SELECT ready FROM files WHERE id = ?", id).toArray();
    // 客户端没收到上次的应答而重试；已经通知过，不必重复。
    if (file?.ready) return new Response(null, { status: 204 });
    const { count, last } = sql
      .exec<{ count: number; last: number | null }>(
        "SELECT COUNT(*) AS count, MAX(idx) AS last FROM chunks WHERE file = ?",
        id,
      )
      .one();
    if (count !== info.chunks || (last ?? -1) !== info.chunks - 1) {
      return new Response("missing chunks\n", { status: 409 });
    }

    const { t, n, c } = info;
    const expires = Date.now() + ttl * 1000;
    if (t === "image") {
      // 剪贴板只需要最新的一张图片。
      const old = sql.exec<{ id: string }>("SELECT id FROM files WHERE ready = 1 AND t = 'image'").toArray();
      for (const row of old) this.deleteFile(row.id);
    }
    sql.exec(
      `INSERT INTO files (id, t, n, c, ready, expires) VALUES (?1, ?2, ?3, ?4, 1, ?5)
       ON CONFLICT (id) DO UPDATE SET t = ?2, n = ?3, c = ?4, ready = 1, expires = ?5`,
      id,
      t,
      n,
      c,
      expires,
    );
    await this.cleanUpAt(expires);
    this.broadcast({ t, id, n, c });
    return new Response(null, { status: 204 });
  }

  /** 超出配额时，从最早的文件开始删除。 */
  private makeRoom(id: string, added: number): void {
    const others = this.ctx.storage.sql
      .exec<{ id: string; bytes: number }>("SELECT id, bytes FROM files ORDER BY expires")
      .toArray();
    let total = added + others.reduce((sum, file) => sum + file.bytes, 0);
    for (const file of others) {
      if (total <= ROOM_QUOTA) return;
      if (file.id === id) continue;
      this.deleteFile(file.id);
      total -= file.bytes;
    }
  }

  private deleteFile(id: string): void {
    this.ctx.storage.sql.exec("DELETE FROM chunks WHERE file = ?", id);
    this.ctx.storage.sql.exec("DELETE FROM files WHERE id = ?", id);
  }

  // ---- 过期清理 ----

  /** 设备离线这么久（毫秒）后从列表中删除。 */
  private deviceTtl(): number {
    return deviceTtlSeconds(this.env.DEVICE_TTL_SECONDS) * 1000;
  }

  /** 已有更早的闹钟时不必改动：它触发后会为剩下的内容重新安排。 */
  private async cleanUpAt(time: number): Promise<void> {
    const alarm = await this.ctx.storage.getAlarm();
    if (alarm === null || alarm > time) await this.ctx.storage.setAlarm(time);
  }

  async alarm(): Promise<void> {
    const now = Date.now();
    // 只保存过文本的房间没有表，下面的清理要用到它们。
    this.createTables();
    const sql = this.ctx.storage.sql;
    const expired = sql.exec<{ id: string }>("SELECT id FROM files WHERE expires <= ?", now).toArray();
    for (const file of expired) this.deleteFile(file.id);
    let latest = await this.ctx.storage.get<StoredClip>("latest");
    if (latest && latest.expires <= now) {
      await this.ctx.storage.delete("latest");
      latest = undefined;
    }
    // 一直在线的设备不算过期。
    for (const dev of this.onlineDevices()) sql.exec("UPDATE devices SET seen = ? WHERE dev = ?", now, dev);
    sql.exec("DELETE FROM devices WHERE seen <= ?", now - this.deviceTtl());

    const { next } = sql.exec<{ next: number | null }>("SELECT MIN(expires) AS next FROM files").one();
    const { oldest } = sql.exec<{ oldest: number | null }>("SELECT MIN(seen) AS oldest FROM devices").one();
    const forget = oldest === null ? null : oldest + this.deviceTtl();
    const times = [next, latest?.expires, forget].filter((time) => typeof time === "number");
    if (times.length > 0) {
      await this.ctx.storage.setAlarm(Math.min(...times));
    } else {
      // 全部清空后不再占用存储；下次保存内容时再建表。
      await this.ctx.storage.deleteAll();
      this.tables = false;
    }
  }
}

/** 读取请求体；超过上限时返回错误响应。 */
async function readBody(request: Request, limit: number): Promise<ArrayBuffer | Response> {
  const length = Number(request.headers.get("Content-Length") ?? NaN);
  if (!Number.isInteger(length)) return new Response("length required\n", { status: 411 });
  if (length > limit) return new Response("too big\n", { status: 413 });
  const body = await request.arrayBuffer();
  return body.byteLength > limit ? new Response("too big\n", { status: 413 }) : body;
}

function parseObject(text: string): Record<string, unknown> | null {
  try {
    const value: unknown = JSON.parse(text);
    return typeof value === "object" && value !== null ? (value as Record<string, unknown>) : null;
  } catch {
    return null;
  }
}

const isNonce = (n: unknown): n is string => typeof n === "string" && /^[A-Za-z0-9_-]{16}$/.test(n);
const isCiphertext = (c: unknown): c is string => typeof c === "string" && /^[A-Za-z0-9_-]+$/.test(c);

export function parseClip(message: string): Clip | null {
  const value = parseObject(message);
  if (!value) return null;
  const { t, id, n, c } = value;
  if (t !== "clip") return null;
  if (typeof id !== "string" || !/^[0-9a-f]{32}$/.test(id)) return null;
  if (!isNonce(n) || !isCiphertext(c)) return null;
  return { t, id, n, c };
}

const isDevice = (dev: unknown): dev is string => typeof dev === "string" && /^[A-Za-z0-9_-]{16,64}$/.test(dev);

export function parseHello(message: string): Hello | null {
  const value = parseObject(message);
  if (!value) return null;
  const { t, dev, n, c } = value;
  if (t !== "hello" || !isDevice(dev) || !isNonce(n) || !isCiphertext(c)) return null;
  if (c.length > MAX_DEVICE_INFO) return null;
  return { t, dev, n, c };
}

export function parseFileInfo(message: string): FileInfo | null {
  const value = parseObject(message);
  if (!value) return null;
  const { t, n, c, chunks } = value;
  if (t !== "file" && t !== "image") return null;
  if (!isNonce(n) || !isCiphertext(c)) return null;
  if (typeof chunks !== "number" || !Number.isInteger(chunks) || chunks < 0 || chunks > MAX_CHUNKS) return null;
  return { t, n, c, chunks };
}

export function ttlSeconds(raw: string | undefined): number {
  const ttl = Number(raw ?? DEFAULT_TTL_SECONDS);
  return Number.isFinite(ttl) && ttl >= 0 ? ttl : DEFAULT_TTL_SECONDS;
}

/** 设备至少要记住一段时间，否则刚断开就会从列表中消失。 */
export function deviceTtlSeconds(raw: string | undefined): number {
  const ttl = Number(raw ?? DEFAULT_DEVICE_TTL_SECONDS);
  return Number.isFinite(ttl) && ttl > 0 ? ttl : DEFAULT_DEVICE_TTL_SECONDS;
}

async function sha256Hex(text: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
  return [...new Uint8Array(digest)].map((b) => b.toString(16).padStart(2, "0")).join("");
}
