import { DurableObject } from "cloudflare:workers";

export interface Env {
  ROOMS: DurableObjectNamespace<Room>;
  CLIP_TTL_SECONDS?: string;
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

const MAX_FRAME = 1_000_000;
const MAX_DEVICES = 32;
const DEFAULT_TTL_SECONDS = 3600;

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const path = new URL(request.url).pathname;
    if (path === "/") return new Response("clipsync relay ok\n");
    if (path !== "/ws") return new Response("not found\n", { status: 404 });
    if (request.headers.get("Upgrade")?.toLowerCase() !== "websocket") {
      return new Response("expected websocket\n", { status: 426 });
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
  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    // 心跳由运行时直接应答，不会唤醒休眠中的对象。
    ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
  }

  async fetch(_request: Request): Promise<Response> {
    if (this.ctx.getWebSockets().length >= MAX_DEVICES) {
      return new Response("too many devices\n", { status: 429 });
    }
    const latest = await this.ctx.storage.get<StoredClip>("latest");

    const pair = new WebSocketPair();
    const client = pair[0];
    const server = pair[1];
    this.ctx.acceptWebSocket(server);
    if (latest && latest.expires > Date.now()) {
      server.send(JSON.stringify({ ...latest.clip, replay: true }));
    }
    return new Response(null, { status: 101, webSocket: client });
  }

  async webSocketMessage(ws: WebSocket, message: string | ArrayBuffer): Promise<void> {
    if (typeof message !== "string") return ws.close(1003, "text frames only");
    if (message.length > MAX_FRAME) return ws.close(1009, "message too big");
    const clip = parseClip(message);
    if (!clip) return ws.close(1008, "invalid message");

    const ttl = ttlSeconds(this.env.CLIP_TTL_SECONDS);
    if (ttl > 0) {
      const expires = Date.now() + ttl * 1000;
      await this.ctx.storage.put<StoredClip>("latest", { clip, expires });
      await this.ctx.storage.setAlarm(expires);
    }

    const frame = JSON.stringify(clip);
    for (const peer of this.ctx.getWebSockets()) {
      if (peer === ws) continue;
      try {
        peer.send(frame);
      } catch {
        // 对端正在断开；它重连后会通过 replay 补收。
      }
    }
    ws.send(JSON.stringify({ t: "ack", id: clip.id }));
  }

  async webSocketClose(ws: WebSocket, code: number): Promise<void> {
    try {
      ws.close(code);
    } catch {
      // 1005/1006 等保留状态码不能回传，忽略即可。
    }
  }

  async alarm(): Promise<void> {
    await this.ctx.storage.deleteAll();
  }
}

export function parseClip(message: string): Clip | null {
  let value: unknown;
  try {
    value = JSON.parse(message);
  } catch {
    return null;
  }
  if (typeof value !== "object" || value === null) return null;
  const { t, id, n, c } = value as Record<string, unknown>;
  if (t !== "clip") return null;
  if (typeof id !== "string" || !/^[0-9a-f]{32}$/.test(id)) return null;
  if (typeof n !== "string" || !/^[A-Za-z0-9_-]{16}$/.test(n)) return null;
  if (typeof c !== "string" || !/^[A-Za-z0-9_-]+$/.test(c)) return null;
  return { t, id, n, c };
}

export function ttlSeconds(raw: string | undefined): number {
  const ttl = Number(raw ?? DEFAULT_TTL_SECONDS);
  return Number.isFinite(ttl) && ttl >= 0 ? ttl : DEFAULT_TTL_SECONDS;
}

async function sha256Hex(text: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
  return [...new Uint8Array(digest)].map((b) => b.toString(16).padStart(2, "0")).join("");
}
