/**
 * The Pod relay uses a Worker and one Durable Object per Host.
 *
 * The Host dials OUT with a WebSocket to /connect and keeps it open.
 * Phones talk plain HTTPS to /h/<host_id>/<clarp path>. The Durable Object
 * turns each phone request into frames on the Host socket, the connector on
 * the Host performs it against Pod on loopback and streams the answer back.
 * SSE and chunked audio are plain streamed responses; phone WebSockets
 * (terminal, Oracle realtime) are tunneled as a second stream kind.
 *
 * Frame layout (binary): [kind u8][stream id u32 BE][payload]
 *
 * The Host proves its name with key = HMAC-SHA256(RELAY_SECRET, host_id), sent as
 * "Authorization: Bearer <key>". A key in the query string (?key=) is still taken from
 * connectors that send it there, but an address is written into request logs, so a
 * header is the way to send it.
 */
import { MAX_STREAMS } from "./limits";
export interface Env {
  HOST_RELAY: DurableObjectNamespace;
  RELAY_SECRET: string;
}

const K = {
  REQ: 0x01, REQ_BODY: 0x02, REQ_END: 0x03,
  RES_HEAD: 0x11, RES_BODY: 0x12, RES_END: 0x13,
  WS_OPEN: 0x21, WS_ACCEPT: 0x22, WS_MSG: 0x23, WS_CLOSE: 0x24,
  ABORT: 0x7f,
} as const;

const CHUNK = 256 * 1024; // stay well under the 1 MiB Durable Object message limit
const MAX_RESPONSE_BACKLOG_BYTES = 24 * 1024 * 1024;
const HOP_BY_HOP = new Set(["connection", "keep-alive", "transfer-encoding", "te", "trailer", "upgrade", "proxy-connection", "host", "content-length"]);

function frame(kind: number, id: number, payload?: Uint8Array): Uint8Array {
  const out = new Uint8Array(5 + (payload?.length ?? 0));
  out[0] = kind;
  new DataView(out.buffer).setUint32(1, id, false);
  if (payload) out.set(payload, 5);
  return out;
}
function json(kind: number, id: number, obj: unknown): Uint8Array {
  return frame(kind, id, new TextEncoder().encode(JSON.stringify(obj)));
}
function parse(buf: ArrayBuffer): { kind: number; id: number; payload: Uint8Array<ArrayBuffer> } {
  const u = new Uint8Array(buf);
  return { kind: u[0], id: new DataView(buf).getUint32(1, false), payload: u.subarray(5) };
}

async function hostKey(secret: string, hostId: string): Promise<string> {
  const key = await crypto.subtle.importKey("raw", new TextEncoder().encode(secret), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  const sig = await crypto.subtle.sign("HMAC", key, new TextEncoder().encode(hostId));
  return [...new Uint8Array(sig)].map((b) => b.toString(16).padStart(2, "0")).join("");
}
function connectorKey(request: Request, url: URL): string {
  const auth = request.headers.get("authorization") ?? "";
  const m = auth.match(/^bearer\s+(\S+)\s*$/i);
  return m ? m[1] : (url.searchParams.get("key") ?? "");
}
function timingSafeEqual(a: string, b: string): boolean {
  if (a.length !== b.length) return false;
  let r = 0;
  for (let i = 0; i < a.length; i++) r |= a.charCodeAt(i) ^ b.charCodeAt(i);
  return r === 0;
}

// Script-initiated close() only accepts 1000 or 3000-4999; map server-style codes into the private range.
function safeClose(ws: WebSocket | undefined, code: number, reason: string): void {
  if (!ws) return;
  const c = code === 1000 || (code >= 3000 && code <= 4999) ? code : 4000 + (code % 1000);
  try { ws.close(c, reason.slice(0, 120)); }
  catch (e) { console.log(`close(${c}) failed: ${String(e)}`); try { ws.close(); } catch {} }
}

// ---------------------------------------------------------------- Worker ----

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    if (url.pathname === "/") return new Response("clarp relay\n", { headers: { "content-type": "text/plain" } });

    if (url.pathname === "/connect") {
      const hostId = url.searchParams.get("host") ?? "";
      const key = connectorKey(request, url);
      if (!/^[a-z0-9-]{8,64}$/.test(hostId)) return new Response("bad host id", { status: 400 });
      if (!timingSafeEqual(key, await hostKey(env.RELAY_SECRET, hostId))) return new Response("bad key", { status: 403 });
      if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") return new Response("expected websocket", { status: 426 });
      const h = new Headers(request.headers); h.set("x-relay-connect", "1"); h.delete("authorization");
      return env.HOST_RELAY.get(env.HOST_RELAY.idFromName(hostId)).fetch(new Request(request, { headers: h }));
    }

    const m = url.pathname.match(/^\/h\/([a-z0-9-]{8,64})(\/.*)?$/);
    if (!m) return new Response("not found", { status: 404 });
    const hostId = m[1];
    const inner = new URL(request.url);
    inner.pathname = m[2] || "/";
    const headers = new Headers(request.headers);
    // Only the authenticated /connect branch may mark a connector handshake.
    // Public clients can otherwise impersonate a Host via this internal header.
    headers.delete("x-relay-connect");
    headers.set("x-relay-path", inner.pathname + inner.search);
    headers.set("x-forwarded-for", request.headers.get("cf-connecting-ip") ?? "");
    headers.set("x-forwarded-proto", "https");
    headers.set("x-forwarded-host", url.host);
    headers.set("x-forwarded-prefix", `/h/${hostId}`);
    // The edge may normalize Accept-Encoding. Preserve what this client actually offered
    // across the internal fetch; overwrite any client-supplied copy of the relay header.
    const clientEncoding = request.cf ? request.cf.clientAcceptEncoding : request.headers.get("accept-encoding");
    headers.set("x-relay-client-encoding", typeof clientEncoding === "string" ? clientEncoding : "identity");
    const forwarded = new Request(inner.toString(), { method: request.method, headers, body: request.body, redirect: "manual" });
    return env.HOST_RELAY.get(env.HOST_RELAY.idFromName(hostId)).fetch(forwarded);
  },
} satisfies ExportedHandler<Env>;

// -------------------------------------------------------- Durable Object ----

interface Pending {
  head?: (r: { status: number; headers: Headers; readable: ReadableStream<Uint8Array> | null }) => void;
  fail: (e: Error) => void;
  writer?: WritableStreamDefaultWriter<Uint8Array>;
  clientWs?: WebSocket;
  hostWs?: WebSocket;
  isWs: boolean;
  isHead?: boolean;
  backlogBytes?: number;
}

export class HostRelay implements DurableObject {
  private pending = new Map<number, Pending>();
  private hostClients = new WeakMap<WebSocket, Set<WebSocket>>();
  private nextId = 1;

  constructor(private ctx: DurableObjectState, private env: Env) {
    // Keep-alive without waking the object: the connector sends "ping" text frames.
    this.ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
  }

  // A tunneled phone WebSocket outlives this object's memory when it hibernates: its socket
  // is found again by its stream id, which is one of its tags.
  private client(id: number): WebSocket | undefined {
    return this.pending.get(id)?.clientWs ?? this.ctx.getWebSockets(String(id)).find((s) => this.ctx.getTags(s).includes("client"));
  }

  private streams(): number {
    let n = this.ctx.getWebSockets("client").filter((s) => s.readyState === WebSocket.READY_STATE_OPEN).length;
    for (const p of this.pending.values()) if (!p.isWs) n++;
    return n;
  }

  // A stream id not in use: after hibernation the counter starts again while tunnels stay open.
  private allocate(): number {
    for (;;) {
      const id = this.nextId++;
      if (this.nextId > 0xfffffffe) this.nextId = 1;
      if (!this.pending.has(id) && !this.client(id)) return id;
    }
  }

  private host(): WebSocket | undefined {
    return this.ctx.getWebSockets("host").find((s) => s.readyState === WebSocket.READY_STATE_OPEN);
  }

  private sendToHost(host: WebSocket, data: Uint8Array): boolean {
    try {
      host.send(data);
      return true;
    } catch {
      return false;
    }
  }

  private trackClient(host: WebSocket, client: WebSocket): void {
    let set = this.hostClients.get(host);
    if (!set) {
      set = new Set();
      this.hostClients.set(host, set);
    }
    set.add(client);
  }

  private untrackClient(client: WebSocket): void {
    for (const h of this.ctx.getWebSockets("host")) {
      this.hostClients.get(h)?.delete(client);
    }
  }

  private offlineResponse(): Response {
    return new Response(JSON.stringify({ error: "host offline" }), {
      status: 503,
      headers: { "content-type": "application/json", "retry-after": "5" },
    });
  }

  private async abortStreamsForHost(target: WebSocket | null, reason: string): Promise<void> {
    for (const [id, p] of [...this.pending]) {
      if (target !== null && p.hostWs !== target) continue;
      this.pending.delete(id);
      if (p.isWs) {
        if (p.clientWs) {
          this.untrackClient(p.clientWs);
          safeClose(p.clientWs, 1012, reason);
        }
      } else {
        p.fail(new Error(reason));
        await p.writer?.abort(reason).catch(() => {});
      }
    }
    if (target === null) {
      for (const c of this.ctx.getWebSockets("client")) {
        this.untrackClient(c);
        safeClose(c, 1012, reason);
      }
    } else {
      const clients = this.hostClients.get(target);
      if (clients) {
        for (const c of clients) safeClose(c, 1012, reason);
        this.hostClients.delete(target);
      }
    }
  }

  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    if (request.headers.get("x-relay-connect") === "1") return this.acceptHost(request);

    const host = this.host();
    if (!host) return this.offlineResponse();

    if (this.streams() >= MAX_STREAMS) return new Response(JSON.stringify({ error: "too many streams" }), { status: 429, headers: { "content-type": "application/json", "retry-after": "5" } });
    const id = this.allocate();
    const path = request.headers.get("x-relay-path") ?? url.pathname + url.search;
    const headers: Record<string, string> = {};
    request.headers.forEach((v, k) => { if (!HOP_BY_HOP.has(k) && !k.startsWith("cf-") && k !== "x-relay-path" && k !== "x-relay-client-encoding") headers[k] = v; });

    if (request.headers.get("upgrade")?.toLowerCase() === "websocket") return this.tunnelWebSocket(host, id, path, headers);

    const isHead = request.method === "HEAD";
    const headPromise = new Promise<{ status: number; headers: Headers; readable: ReadableStream<Uint8Array> | null }>((resolve, reject) => {
      this.pending.set(id, { head: resolve, fail: reject, hostWs: host, isWs: false, isHead, backlogBytes: 0 });
    });
    // Prevent unhandled rejection if we exit before awaiting headPromise.
    headPromise.catch(() => {});

    // The relay hands a packed answer to the phone byte for byte (below), so the Host may pack it
    // for a phone that takes gzip: a JSON answer, and an event stream that asks with gzip=1. The
    // edge compresses JSON by itself, but never an event stream. The Host negotiates with what the
    // client itself offered (the edge may normalize Accept-Encoding), so a client that refuses gzip
    // never gets it.
    headers["accept-encoding"] = request.headers.get("x-relay-client-encoding") || "identity";
    const failSend = () => {
      const p = this.pending.get(id);
      this.pending.delete(id);
      void p?.writer?.abort("host send failed").catch(() => {});
      return this.offlineResponse();
    };
    if (!this.sendToHost(host, json(K.REQ, id, { method: request.method, path, headers, passthrough_encoding: true }))) {
      return failSend();
    }
    // Stream the request body in bounded chunks, then mark its end.
    if (request.body) {
      const reader = request.body.getReader();
      try {
        for (;;) {
          const { value, done } = await reader.read();
          if (done) break;
          for (let o = 0; o < value.length; o += CHUNK) {
            if (!this.sendToHost(host, frame(K.REQ_BODY, id, value.subarray(o, o + CHUNK)))) {
              return failSend();
            }
          }
        }
      } catch {
        const p = this.pending.get(id);
        this.pending.delete(id);
        void p?.writer?.abort("request body failed").catch(() => {});
        this.sendToHost(host, frame(K.ABORT, id));
        return new Response(JSON.stringify({ error: "request body read failed" }), { status: 502, headers: { "content-type": "application/json" } });
      }
    }
    if (!this.sendToHost(host, frame(K.REQ_END, id))) {
      return failSend();
    }

    const timeout = setTimeout(() => this.pending.get(id)?.fail(new Error("host did not answer in 60s")), 60_000);
    try {
      const res = await headPromise;
      clearTimeout(timeout);
      // If the Host ever answers pre-compressed, hand the bytes through untouched instead of letting the
      // runtime encode them a second time (the default for a Response that carries Content-Encoding).
      const init: ResponseInit & { encodeBody?: "automatic" | "manual" } = { status: res.status, headers: res.headers };
      if (res.headers.has("content-encoding")) init.encodeBody = "manual";
      return new Response(res.readable, init);
    } catch (e) {
      clearTimeout(timeout);
      const p = this.pending.get(id);
      if (this.pending.delete(id)) this.sendToHost(host, frame(K.ABORT, id));
      void p?.writer?.abort("host failed").catch(() => {});
      return new Response(JSON.stringify({ error: String((e as Error).message) }), { status: 502, headers: { "content-type": "application/json" } });
    }
  }

  private async acceptHost(request: Request): Promise<Response> {
    // One connector per Host: replace any stale socket and tear down its in-flight streams
    // before accepting the successor so zombie SSE/WS streams never leak MAX_STREAMS slots.
    const replaced = this.ctx.getWebSockets("host");
    for (const old of replaced) safeClose(old, 1012, "replaced");
    if (replaced.length > 0 || this.pending.size > 0 || this.ctx.getWebSockets("client").length > 0) {
      await this.abortStreamsForHost(null, "host replaced");
    }
    const pair = new WebSocketPair();
    this.ctx.acceptWebSocket(pair[1], ["host"]);
    return new Response(null, { status: 101, webSocket: pair[0] });
  }

  private tunnelWebSocket(host: WebSocket, id: number, path: string, headers: Record<string, string>): Response {
    if (!this.sendToHost(host, json(K.WS_OPEN, id, { path, headers }))) {
      return this.offlineResponse();
    }
    const pair = new WebSocketPair();
    const client = pair[1];
    this.ctx.acceptWebSocket(client, ["client", String(id)]);
    this.pending.set(id, { fail: () => safeClose(client, 1011, "host failed"), clientWs: client, hostWs: host, isWs: true });
    this.trackClient(host, client);
    return new Response(null, { status: 101, webSocket: pair[0] });
  }

  // Messages from the Host connector, or from a tunneled phone WebSocket.
  async webSocketMessage(ws: WebSocket, message: string | ArrayBuffer): Promise<void> {
    const tags = this.ctx.getTags(ws);
    if (tags.includes("client")) {
      const id = Number(tags[1]);
      const host = this.host();
      if (!host) {
        this.pending.delete(id);
        this.untrackClient(ws);
        safeClose(ws, 1011, "host offline");
        return;
      }
      const data = typeof message === "string" ? new TextEncoder().encode(message) : new Uint8Array(message);
      const payload = new Uint8Array(1 + data.length);
      payload[0] = typeof message === "string" ? 1 : 0;
      payload.set(data, 1);
      if (!this.sendToHost(host, frame(K.WS_MSG, id, payload))) {
        this.pending.delete(id);
        this.untrackClient(ws);
        safeClose(ws, 1011, "host offline");
      }
      return;
    }
    if (typeof message === "string") return; // control text from host (only "ping", auto-answered)
    const { kind, id, payload } = parse(message);
    let p = this.pending.get(id);
    if (p && p.hostWs && p.hostWs !== ws) return;
    if (!p) {
      const clientWs = this.client(id);
      if (clientWs) p = { fail: () => safeClose(clientWs, 1011, "host failed"), clientWs, isWs: true };
    }
    if (!p) { if (kind !== K.ABORT && kind !== K.RES_END && kind !== K.WS_CLOSE) this.sendToHost(ws, frame(K.ABORT, id)); return; }
    switch (kind) {
      case K.RES_HEAD: {
        const h = JSON.parse(new TextDecoder().decode(payload)) as { status: number; headers: Record<string, string> };
        const headers = new Headers();
        let rawContentLength: string | undefined;
        for (const [k, v] of Object.entries(h.headers)) {
          const lower = k.toLowerCase();
          if (lower === "content-length") {
            rawContentLength = v;
            continue;
          }
          if (!HOP_BY_HOP.has(lower)) headers.append(k, v);
        }
        const noBody = Boolean(p.isHead) || h.status === 204 || h.status === 304;
        const parsedLen = rawContentLength !== undefined && /^\d+$/.test(rawContentLength.trim())
          ? Number(rawContentLength.trim()) : NaN;
        const validLength = Number.isSafeInteger(parsedLen);
        const fixed = !noBody && validLength && parsedLen > 0
          && !headers.has("content-encoding") && typeof FixedLengthStream === "function";
        if (validLength && (p.isHead || (h.status === 206 && fixed))) {
          headers.set("content-length", String(parsedLen));
        }
        let readable: ReadableStream<Uint8Array> | null = null;
        if (!noBody) {
          // Preserve exact Content-Length on the wire (crucial for AVPlayer 206 Range streams)
          // by using FixedLengthStream whenever the Host declared a known byte length.
          const stream = fixed
            ? new FixedLengthStream(parsedLen)
            : new TransformStream<Uint8Array, Uint8Array>();
          const writer = stream.writable.getWriter();
          p.writer = writer;
          writer.closed.catch(() => { if (this.pending.delete(id)) this.sendToHost(ws, frame(K.ABORT, id)); });
          readable = stream.readable;
        }
        p.head?.({ status: h.status, headers, readable });
        p.head = undefined;
        break;
      }
      case K.RES_BODY: {
        if (!p.writer) break;
        // Do not await: a stalled reader must not block frames for other streams.
        // Bound queued bytes even when the Host mixes small and full-size frames.
        const bytes = payload.byteLength;
        p.backlogBytes = (p.backlogBytes ?? 0) + bytes;
        if (p.backlogBytes > MAX_RESPONSE_BACKLOG_BYTES) {
          this.pending.delete(id);
          this.sendToHost(ws, frame(K.ABORT, id));
          void p.writer.abort("reader stalled").catch(() => {});
          break;
        }
        // The received ArrayBuffer is owned by this message and is never mutated.
        void p.writer.write(payload).then(() => {
          p.backlogBytes = Math.max(0, (p.backlogBytes ?? bytes) - bytes);
        }, () => {});
        break;
      }
      case K.RES_END: p.writer?.close().catch(() => {}); this.pending.delete(id); break;
      case K.WS_ACCEPT: break;
      case K.WS_MSG: {
        try {
          if (payload[0] === 1) p.clientWs?.send(new TextDecoder().decode(payload.subarray(1)));
          else p.clientWs?.send(payload.slice(1));
        } catch {
          this.pending.delete(id);
          if (p.clientWs) {
            this.untrackClient(p.clientWs);
            safeClose(p.clientWs, 1011, "client send failed");
          }
          this.sendToHost(ws, json(K.WS_CLOSE, id, { code: 1011, reason: "client send failed" }));
        }
        break;
      }
      case K.WS_CLOSE: {
        const c = JSON.parse(new TextDecoder().decode(payload)) as { code?: number; reason?: string };
        if (p.clientWs) this.untrackClient(p.clientWs);
        safeClose(p.clientWs, c.code ?? 1000, c.reason ?? "");
        this.pending.delete(id);
        break;
      }
      case K.ABORT:
        this.pending.delete(id);
        p.fail(new Error("aborted by host"));
        void p.writer?.abort("host aborted").catch(() => {});
        break;
    }
  }

  async webSocketClose(ws: WebSocket, code: number, reason: string): Promise<void> {
    const tags = this.ctx.getTags(ws);
    if (tags.includes("client")) {
      const id = Number(tags[1]);
      const host = this.host();
      if (host) this.sendToHost(host, json(K.WS_CLOSE, id, { code, reason }));
      this.untrackClient(ws);
      this.pending.delete(id);
      return;
    }
    // Always clean up any streams still tied to the closing Host socket itself,
    // even when a successor Host socket is already active.
    await this.abortStreamsForHost(ws, "host disconnected");
    const activeHost = this.host();
    if (activeHost && activeHost !== ws) return;
    // No active Host remains: fail any remaining hibernated/untracked streams too.
    await this.abortStreamsForHost(null, "host disconnected");
  }

  async webSocketError(ws: WebSocket, _e: unknown): Promise<void> {
    await this.webSocketClose(ws, 1011, "error");
  }
}
