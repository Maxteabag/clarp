import { env, exports } from 'cloudflare:workers';
import { describe, it, expect, afterEach } from 'vitest';
import { HostRelay } from '../src/index';
import { MAX_STREAMS } from '../src/limits';

const encoder = new TextEncoder();
function frame(kind: number, id: number, payload = new Uint8Array()) {
  const bytes = new Uint8Array(5 + payload.length);
  bytes[0] = kind;
  new DataView(bytes.buffer).setUint32(1, id);
  bytes.set(payload, 5);
  return bytes.buffer;
}
function json(kind: number, id: number, value: unknown) {
  return frame(kind, id, encoder.encode(JSON.stringify(value)));
}
function unpack(data: ArrayBuffer | Uint8Array) {
  const bytes = new Uint8Array(data);
  return { kind: bytes[0], id: new DataView(bytes.buffer).getUint32(1), payload: bytes.slice(5) };
}
const sockets: WebSocket[] = [];
afterEach(() => { for (const ws of sockets.splice(0)) { try { ws.close(); } catch {} } });

// Real Workers streams, Response and WebSocket APIs with a minimal DO event context.
function relay(tags = new Map<WebSocket, string[]>()) {
  const sent: ArrayBuffer[] = [];
  const host = { send: (data: ArrayBuffer) => sent.push(data), readyState: 1 } as unknown as WebSocket;
  tags.set(host, ['host']);
  const context = {
    setWebSocketAutoResponse() {},
    getWebSockets: (tag?: string) => [...tags].filter(([, t]) => !tag || t.includes(tag)).map(([ws]) => ws),
    getTags: (ws: WebSocket) => tags.get(ws) ?? [],
    acceptWebSocket(ws: WebSocket, value: string[]) { ws.accept(); tags.set(ws, value); sockets.push(ws); },
  } as unknown as DurableObjectState;
  return { object: new HostRelay(context, env as any), host, sent, tags };
}

async function signed(hostID: string) {
  const key = await crypto.subtle.importKey('raw', encoder.encode('test-only-relay-secret'), { name: 'HMAC', hash: 'SHA-256' }, false, ['sign']);
  const signature = new Uint8Array(await crypto.subtle.sign('HMAC', key, encoder.encode(hostID)));
  return [...signature].map(b => b.toString(16).padStart(2, '0')).join('');
}

describe('public routing and authentication', () => {
  it('reports health and an offline host', async () => {
    expect(await (await exports.default.fetch('https://relay.test/')).text()).toBe('clarp relay\n');
    expect((await exports.default.fetch('https://relay.test/h/offline-test/status')).status).toBe(503);
  });
  it('accepts a signed connector and relays the public prefix', async () => {
    const hostID = 'signed-test';
    const key = await crypto.subtle.importKey('raw', encoder.encode('test-only-relay-secret'), { name: 'HMAC', hash: 'SHA-256' }, false, ['sign']);
    const signature = new Uint8Array(await crypto.subtle.sign('HMAC', key, encoder.encode(hostID)));
    const hex = [...signature].map(b => b.toString(16).padStart(2, '0')).join('');
    const response = await exports.default.fetch(`https://relay.test/connect?host=${hostID}&key=${hex}`, { headers: { Upgrade: 'websocket' } });
    expect(response.status).toBe(101);
    const connector = response.webSocket!; connector.binaryType = 'arraybuffer'; connector.accept(); sockets.push(connector);
    const received = new Promise<any>(resolve => connector.addEventListener('message', event => {
      const f = unpack(event.data);
      if (f.kind === 1) {
        resolve(JSON.parse(new TextDecoder().decode(f.payload)));
        connector.send(json(0x11, f.id, { status: 200, headers: { 'content-type': 'application/json' } }));
        connector.send(frame(0x12, f.id, encoder.encode('{"ready":true}')));
        connector.send(frame(0x13, f.id));
      }
    }));
    const result = await exports.default.fetch(`https://relay.test/h/${hostID}/status?q=one`, { headers: { Authorization: 'Bearer test-device', 'X-Relay-Path': '/spoof' } });
    expect(await result.json()).toEqual({ ready: true });
    const request = await received;
    expect(request.path).toBe('/status?q=one');
    expect(request.passthrough_encoding).toBe(true);
    expect(request.headers['x-forwarded-prefix']).toBe(`/h/${hostID}`);
    expect(request.headers.authorization).toBe('Bearer test-device');
  });
  it('rejects invalid connector credentials', async () => {
    expect((await exports.default.fetch('https://relay.test/connect?host=host-test&key=wrong', { headers: { Upgrade: 'websocket' } })).status).toBe(403);
    expect((await exports.default.fetch('https://relay.test/connect?host=host-test', { headers: { Upgrade: 'websocket', Authorization: 'Bearer wrong' } })).status).toBe(403);
    expect((await exports.default.fetch('https://relay.test/connect?host=host-test', { headers: { Upgrade: 'websocket' } })).status).toBe(403);
  });
  it('returns the declared 206 byte count through the public Worker', async () => {
    const hostID = 'range-headers';
    const connection = await exports.default.fetch(`https://relay.test/connect?host=${hostID}`, {
      headers: { Upgrade: 'websocket', Authorization: `Bearer ${await signed(hostID)}` },
    });
    const host = connection.webSocket!;
    host.binaryType = 'arraybuffer';
    host.accept();
    sockets.push(host);
    host.addEventListener('message', event => {
      const request = unpack(event.data);
      if (request.kind !== 1) return;
      host.send(json(0x11, request.id, {
        status: 206,
        headers: { 'content-length': '2', 'content-range': 'bytes 0-1/1048576' },
      }));
      host.send(frame(0x12, request.id, new Uint8Array([4, 8])));
      host.send(frame(0x13, request.id));
    });
    const response = await exports.default.fetch(`https://relay.test/h/${hostID}/media/clip.mp4`, {
      headers: { range: 'bytes=0-1' },
    });
    expect(response.status).toBe(206);
    expect(response.headers.get('content-length')).toBe('2');
    expect(response.headers.get('content-range')).toBe('bytes 0-1/1048576');
    expect(new Uint8Array(await response.arrayBuffer())).toEqual(new Uint8Array([4, 8]));
  });
  it('accepts the connector key in an Authorization header, out of the address', async () => {
    const hostID = 'header-test';
    const response = await exports.default.fetch(`https://relay.test/connect?host=${hostID}`, { headers: { Upgrade: 'websocket', Authorization: `Bearer ${await signed(hostID)}` } });
    expect(response.status).toBe(101);
    response.webSocket!.accept(); sockets.push(response.webSocket!);
  });
  it('does not take one host key for another host id', async () => {
    const response = await exports.default.fetch('https://relay.test/connect?host=other-test', { headers: { Upgrade: 'websocket', Authorization: `Bearer ${await signed('header-test')}` } });
    expect(response.status).toBe(403);
  });
  it('does not let public headers register an unauthenticated connector', async () => {
    const response = await exports.default.fetch('https://relay.test/h/spoof-test/status', {
      headers: { Upgrade: 'websocket', 'X-Relay-Connect': '1' },
    });
    if (response.webSocket) { response.webSocket.accept(); sockets.push(response.webSocket); }
    expect(response.status).toBe(503);
  });
});

describe('HTTP frame lifecycle', () => {
  it('frames request bodies and preserves response bytes and headers', async () => {
    const { object, host, sent } = relay();
    const response = object.fetch(new Request('https://relay.test/agents/snapshot?q=one', { method: 'POST', body: 'hello', headers: { 'x-relay-client-encoding': 'gzip;q=0', 'accept-encoding': 'br, gzip' } }));
    await new Promise(resolve => setTimeout(resolve, 0));
    const frames = sent.map(unpack);
    expect(frames.map(f => f.kind)).toEqual([1, 2, 3]);
    const metadata = JSON.parse(new TextDecoder().decode(frames[0].payload));
    expect(metadata.path).toBe('/agents/snapshot?q=one');
    expect(metadata.passthrough_encoding).toBe(true);
    expect(metadata.headers['accept-encoding']).toBe('gzip;q=0');
    expect(metadata.headers['x-relay-client-encoding']).toBeUndefined();
    expect(new TextDecoder().decode(frames[1].payload)).toBe('hello');
    await object.webSocketMessage(host, json(0x11, 1, { status: 200, headers: { 'content-type': 'application/json', 'transfer-encoding': 'chunked' } }));
    const res = await response;
    const body = res.text();
    await object.webSocketMessage(host, frame(0x12, 1, encoder.encode('{"ok":true}')));
    await object.webSocketMessage(host, frame(0x13, 1));
    expect(await body).toBe('{"ok":true}');
    expect(res.headers.get('transfer-encoding')).toBeNull();
  });
  it('preserves precompressed snapshot bytes and their encoding header', async () => {
    const { object, host } = relay();
    const bytes = new Uint8Array(await new Response(new Blob(['{"agents":[]}']).stream().pipeThrough(new CompressionStream('gzip'))).arrayBuffer());
    const pending = object.fetch(new Request('https://relay.test/agents/snapshot'));
    await object.webSocketMessage(host, json(0x11, 1, { status: 200, headers: { 'content-encoding': 'gzip', 'content-type': 'application/json' } }));
    const response = await pending;
    const body = response.arrayBuffer();
    await object.webSocketMessage(host, frame(0x12, 1, bytes));
    await object.webSocketMessage(host, frame(0x13, 1));
    expect(response.headers.get('content-encoding')).toBe('gzip');
    expect(new Uint8Array(await body)).toEqual(bytes);
  });
  it('tells the Host it passes a packed answer through, so the Host may pack it', async () => {
    const { object, sent } = relay();
    // The Worker hands the Durable Object what the client itself offered (x-relay-client-encoding).
    object.fetch(new Request('https://relay.test/events?gzip=1', { headers: { 'x-relay-client-encoding': 'gzip' } }));
    await new Promise(resolve => setTimeout(resolve, 0));
    const head = JSON.parse(new TextDecoder().decode(sent.map(unpack).find(f => f.kind === 1)!.payload));
    expect(head.passthrough_encoding).toBe(true);
    expect(head.headers['accept-encoding']).toBe('gzip');
  });
  it('streams a gzipped event stream piece by piece, each readable before the next comes', async () => {
    const { object, host } = relay();
    const pending = object.fetch(new Request('https://relay.test/events?gzip=1'));
    await object.webSocketMessage(host, json(0x11, 1, { status: 200, headers: { 'content-encoding': 'gzip', 'content-type': 'text/event-stream' } }));
    const response = await pending;
    expect(response.headers.get('content-encoding')).toBe('gzip');
    const reader = response.body!.getReader();
    for (const piece of [new Uint8Array([31, 139, 8, 0]), new Uint8Array([1, 2, 3]), new Uint8Array([4, 5])]) {
      await object.webSocketMessage(host, frame(0x12, 1, piece));
      const { value } = await reader.read();
      expect(new Uint8Array(value!)).toEqual(piece);
    }
    await object.webSocketMessage(host, frame(0x13, 1));
    expect((await reader.read()).done).toBe(true);
  });
  it('aborts upstream when the reader cancels an SSE stream', async () => {
    const { object, host, sent } = relay();
    const response = object.fetch(new Request('https://relay.test/events'));
    await object.webSocketMessage(host, json(0x11, 1, { status: 200, headers: { 'content-type': 'text/event-stream' } }));
    await (await response).body!.cancel();
    await new Promise(resolve => setTimeout(resolve, 0));
    expect(sent.map(unpack).some(f => f.kind === 0x7f && f.id === 1)).toBe(true);
  });
  it('bounds stalled streams without blocking other responses', async () => {
    const { object, host, sent } = relay();
    const response = object.fetch(new Request('https://relay.test/events'));
    await object.webSocketMessage(host, json(0x11, 1, { status: 200, headers: {} }));
    await response;
    // 65 small frames (well under 24 MiB) must NOT prematurely abort a healthy stream.
    for (let i = 0; i < 65; i++) await object.webSocketMessage(host, frame(0x12, 1, encoder.encode('ping')));
    expect(sent.map(unpack).some(f => f.kind === 0x7f && f.id === 1)).toBe(false);
    // Exceeding the 24 MiB unread byte cap aborts the stalled stream without blocking others.
    const bigChunk = new Uint8Array(256 * 1024);
    for (let i = 0; i < 100; i++) await object.webSocketMessage(host, frame(0x12, 1, bigChunk));
    expect(sent.map(unpack).some(f => f.kind === 0x7f && f.id === 1)).toBe(true);
    const second = object.fetch(new Request('https://relay.test/status'));
    await object.webSocketMessage(host, json(0x11, 2, { status: 204, headers: {} }));
    await object.webSocketMessage(host, frame(0x13, 2));
    expect((await second).status).toBe(204);
  });
  it('preserves content-length on HEAD and 206 partial media responses', async () => {
    const { object, host } = relay();
    const headReq = object.fetch(new Request('https://relay.test/media/clip.mp4', { method: 'HEAD' }));
    await object.webSocketMessage(host, json(0x11, 1, {
      status: 200,
      headers: { 'content-type': 'video/mp4', 'content-length': '76780106' },
    }));
    await object.webSocketMessage(host, frame(0x13, 1));
    const headRes = await headReq;
    expect(headRes.status).toBe(200);
    expect(headRes.headers.get('content-length')).toBe('76780106');

    const rangeReq = object.fetch(new Request('https://relay.test/media/clip.mp4', { headers: { range: 'bytes=0-3' } }));
    await object.webSocketMessage(host, json(0x11, 2, {
      status: 206,
      headers: {
        'content-type': 'video/mp4',
        'content-range': 'bytes 0-3/76780106',
        'content-length': '4',
      },
    }));
    await object.webSocketMessage(host, frame(0x12, 2, new Uint8Array([1, 2, 3, 4])));
    await object.webSocketMessage(host, frame(0x13, 2));
    const rangeRes = await rangeReq;
    expect(rangeRes.status).toBe(206);
    expect(rangeRes.headers.get('content-range')).toBe('bytes 0-3/76780106');
    expect(rangeRes.headers.get('content-length')).toBe('4');
    expect(new Uint8Array(await rangeRes.arrayBuffer())).toEqual(new Uint8Array([1, 2, 3, 4]));
  });
  it('releases 20 cancelled video seeks while concurrent 1.5 MiB ranges complete', async () => {
    const { object, host, sent } = relay();
    const chunkBytes = 256 * 1024;
    const windowBytes = 6 * chunkBytes;
    const total = 64 * windowBytes;
    const open = async (id: number) => {
      const start = (id - 1) * windowBytes;
      const end = start + windowBytes - 1;
      const pending = object.fetch(new Request('https://relay.test/media/clip.mp4', {
        headers: { range: `bytes=${start}-${end}` },
      }));
      await object.webSocketMessage(host, json(0x11, id, {
        status: 206,
        headers: {
          'content-type': 'video/mp4',
          'content-range': `bytes ${start}-${end}/${total}`,
          'content-length': String(windowBytes),
        },
      }));
      const response = await pending;
      expect(response.status).toBe(206);
      expect(response.headers.get('content-range')).toBe(`bytes ${start}-${end}/${total}`);
      return response;
    };

    const completedIds = [1, 2, 3, 4];
    const completed = await Promise.all(completedIds.map(open));
    const ended = [];
    for (let seek = 0; seek < 20; seek++) {
      const id = completedIds.length + seek + 1;
      const cancelled = await open(id);
      await object.webSocketMessage(host, frame(0x12, id, new Uint8Array(chunkBytes)));
      if (seek < 6) {
        for (const completedId of completedIds) {
          const payload = new Uint8Array(chunkBytes).fill(completedId * 10 + seek);
          await object.webSocketMessage(host, frame(0x12, completedId, payload));
        }
      }
      ended.push(cancelled.body!.cancel());
    }
    await Promise.all(ended);
    await new Promise(resolve => setTimeout(resolve, 0));
    expect(object['streams']()).toBe(completedIds.length);
    expect(sent.map(unpack).filter(f => f.kind === 0x7f).map(f => f.id).sort((a, b) => a - b))
      .toEqual(Array.from({ length: 20 }, (_, seek) => completedIds.length + seek + 1));

    const bodies = await Promise.all(completed.map(async (response, index) => {
      const body = response.arrayBuffer();
      await object.webSocketMessage(host, frame(0x13, completedIds[index]));
      return new Uint8Array(await body);
    }));
    for (const [index, bytes] of bodies.entries()) {
      const id = completedIds[index];
      expect(bytes.length).toBe(windowBytes);
      for (let chunk = 0; chunk < 6; chunk++) {
        expect(bytes.subarray(chunk * chunkBytes, (chunk + 1) * chunkBytes)
          .every(byte => byte === id * 10 + chunk)).toBe(true);
      }
    }
    expect(object['streams']()).toBe(0);
  });
  it('does not abort a replacement connector when the old socket closes', async () => {
    const { object, host, tags } = relay();
    const old = {} as WebSocket; tags.set(old, ['host']);
    const pending = object.fetch(new Request('https://relay.test/status'));
    await object.webSocketClose(old, 1000, 'replaced');
    await object.webSocketMessage(host, json(0x11, 1, { status: 204, headers: {} }));
    await object.webSocketMessage(host, frame(0x13, 1));
    expect((await pending).status).toBe(204);
  });
  it('answers 429 past the stream limit and takes streams again once one ends', async () => {
    const { object, host, sent } = relay();
    const open = [];
    for (let i = 0; i < MAX_STREAMS; i++) open.push(object.fetch(new Request('https://relay.test/events')));
    const refused = await object.fetch(new Request('https://relay.test/status'));
    expect(refused.status).toBe(429);
    expect(refused.headers.get('retry-after')).toBe('5');
    await object.webSocketMessage(host, json(0x11, 1, { status: 204, headers: {} }));
    await object.webSocketMessage(host, frame(0x13, 1));
    expect((await open[0]).status).toBe(204);
    const before = sent.length;
    object.fetch(new Request('https://relay.test/status'));
    await new Promise(resolve => setTimeout(resolve, 0));
    expect(sent.slice(before).map(unpack)[0].kind).toBe(1);
  });
  it('returns a gateway failure when the host aborts before headers', async () => {
    const { object, host } = relay();
    const pending = object.fetch(new Request('https://relay.test/status'));
    await object.webSocketMessage(host, frame(0x7f, 1));
    expect((await pending).status).toBe(502);
  });
  it('aborts orphan body frames but does not bounce terminal frames', async () => {
    const { object, host, sent } = relay();
    await object.webSocketMessage(host, frame(0x12, 123));
    await object.webSocketMessage(host, frame(0x13, 123));
    await object.webSocketMessage(host, frame(0x7f, 123));
    expect(sent.map(unpack).map(f => [f.kind, f.id])).toEqual([[0x7f, 123]]);
  });
});

describe('phone WebSocket tunnel', () => {
  it('preserves text/binary frames and maps unsupported close codes', async () => {
    const { object, host, sent, tags } = relay();
    const response = await object.fetch(new Request('https://relay.test/terminal/session', { headers: { Upgrade: 'websocket' } }));
    const phone = response.webSocket!; phone.accept(); sockets.push(phone);
    expect(unpack(sent[0]).kind).toBe(0x21);
    const server = [...tags.keys()].find(ws => ws !== host)!;
    await object.webSocketMessage(server, 'hello');
    expect([...unpack(sent[1]).payload]).toEqual([1, ...encoder.encode('hello')]);
    await object.webSocketMessage(server, new Uint8Array([0, 255]).buffer);
    expect([...unpack(sent[2]).payload]).toEqual([0, 0, 255]);
    const message = new Promise<MessageEvent>(resolve => phone.addEventListener('message', resolve, { once: true }));
    await object.webSocketMessage(host, frame(0x23, 1, new Uint8Array([1, ...encoder.encode('answer')])));
    expect((await message).data).toBe('answer');
    const closed = new Promise<CloseEvent>(resolve => phone.addEventListener('close', resolve, { once: true }));
    await object.webSocketMessage(host, json(0x24, 1, { code: 1012, reason: 'restart' }));
    expect((await closed).code).toBe(4012);
  });
});

describe('hibernation', () => {
  it('finds a tunneled phone socket again and does not reuse its stream id', async () => {
    const pair = new WebSocketPair();
    const [phone, server] = [pair[0], pair[1]];
    phone.accept(); server.accept(); sockets.push(phone, server);
    // A fresh object (memory gone) with a tunnel that stayed open as stream 1.
    const { object, host, sent } = relay(new Map([[server, ['client', '1']]]));
    const message = new Promise<MessageEvent>(resolve => phone.addEventListener('message', resolve, { once: true }));
    await object.webSocketMessage(host, frame(0x23, 1, new Uint8Array([1, ...encoder.encode('still here')])));
    expect((await message).data).toBe('still here');
    expect(sent.map(unpack).some(f => f.kind === 0x7f)).toBe(false);
    object.fetch(new Request('https://relay.test/status'));
    await new Promise(resolve => setTimeout(resolve, 0));
    const request = sent.map(unpack).find(f => f.kind === 1)!;
    expect(request.id).not.toBe(1);
  });
});

describe('host reconnect and stream cleanup (P0-1)', () => {
  it('fails pending SSE streams, closes client WS tunnels, and frees MAX_STREAMS on host replacement', async () => {
    const tags = new Map<WebSocket, string[]>();
    const { object, host } = relay(tags);
    // Make old host closeable so acceptHost can close it cleanly.
    let oldClosed = false;
    (host as any).close = () => {
      oldClosed = true;
      (host as any).readyState = 3;
      tags.delete(host);
    };

    // Open an active SSE stream (headers already sent) and a pending pre-header request.
    const ssePending = object.fetch(new Request('https://relay.test/events'));
    await object.webSocketMessage(host, json(0x11, 1, { status: 200, headers: { 'content-type': 'text/event-stream' } }));
    const sseRes = await ssePending;
    const sseReader = sseRes.body!.getReader();

    const preHeader = object.fetch(new Request('https://relay.test/status'));

    // Open a tunneled client WebSocket.
    const wsRes = await object.fetch(new Request('https://relay.test/terminal/ada', { headers: { Upgrade: 'websocket' } }));
    const phoneWs = wsRes.webSocket!;
    phoneWs.accept();
    sockets.push(phoneWs);
    const wsClosed = new Promise<CloseEvent>(resolve => phoneWs.addEventListener('close', resolve, { once: true }));

    // Fill remaining slots up to MAX_STREAMS.
    const fillers: Promise<Response>[] = [];
    for (let i = 3; i < MAX_STREAMS; i++) {
      fillers.push(object.fetch(new Request('https://relay.test/events')));
    }
    expect((await object.fetch(new Request('https://relay.test/status'))).status).toBe(429);

    // Host reconnects via acceptHost.
    const reconnect = await object.fetch(new Request('https://relay.test/connect', {
      headers: { Upgrade: 'websocket', 'x-relay-connect': '1' },
    }));
    expect(reconnect.status).toBe(101);
    const newConnector = reconnect.webSocket!;
    newConnector.accept();
    sockets.push(newConnector);
    expect(oldClosed).toBe(true);

    // Pre-header requests must fail cleanly (502), SSE body must abort, and client WS must close.
    expect((await preHeader).status).toBe(502);
    for (const f of fillers) expect((await f).status).toBe(502);
    await expect(sseReader.read()).rejects.toThrow();
    expect((await wsClosed).code).toBe(4012);

    // All MAX_STREAMS slots must be released and usable on the replacement Host immediately.
    const afterRes = object.fetch(new Request('https://relay.test/status'));
    const serverHost = [...tags.entries()].find(([, t]) => t.includes('host'))![0];
    await new Promise(resolve => setTimeout(resolve, 0));
    const headId = (object as any).nextId - 1;
    await object.webSocketMessage(serverHost, json(0x11, headId, { status: 204, headers: {} }));
    await object.webSocketMessage(serverHost, frame(0x13, headId));
    expect((await afterRes).status).toBe(204);
  });

  it('cleans up streams tied to a closing old host even when a newer host is already active', async () => {
    const tags = new Map<WebSocket, string[]>();
    const sentA: ArrayBuffer[] = [];
    const sentB: ArrayBuffer[] = [];
    const hostA = { send: (d: ArrayBuffer) => sentA.push(d), readyState: 1 } as unknown as WebSocket;
    const hostB = { send: (d: ArrayBuffer) => sentB.push(d), readyState: 1 } as unknown as WebSocket;
    tags.set(hostA, ['host']);
    const context = {
      setWebSocketAutoResponse() {},
      getWebSockets: (tag?: string) => [...tags].filter(([, t]) => !tag || t.includes(tag)).map(([ws]) => ws),
      getTags: (ws: WebSocket) => tags.get(ws) ?? [],
      acceptWebSocket(ws: WebSocket, value: string[]) { ws.accept(); tags.set(ws, value); sockets.push(ws); },
    } as unknown as DurableObjectState;
    const object = new HostRelay(context, env as any);

    // Stream 1 is opened on hostA.
    const onA = object.fetch(new Request('https://relay.test/status'));
    await new Promise(resolve => setTimeout(resolve, 0));
    expect(sentA.length).toBeGreaterThan(0);

    // hostA becomes CLOSING and hostB becomes active.
    (hostA as any).readyState = 2;
    tags.set(hostB, ['host']);

    // Stream 2 is opened on hostB.
    const onB = object.fetch(new Request('https://relay.test/status'));
    await new Promise(resolve => setTimeout(resolve, 0));
    expect(sentB.length).toBeGreaterThan(0);

    // hostA finishes closing: stream 1 must fail while stream 2 on hostB succeeds.
    await object.webSocketClose(hostA, 1012, 'replaced');
    expect((await onA).status).toBe(502);

    const idB = unpack(sentB[0]).id;
    await object.webSocketMessage(hostB, json(0x11, idB, { status: 204, headers: {} }));
    await object.webSocketMessage(hostB, frame(0x13, idB));
    expect((await onB).status).toBe(204);
  });

  it('does not fall back to closing or closed host sockets', async () => {
    const tags = new Map<WebSocket, string[]>();
    const { object, host } = relay(tags);
    (host as any).readyState = 2; // CLOSING
    const res1 = await object.fetch(new Request('https://relay.test/status'));
    expect(res1.status).toBe(503);
    (host as any).readyState = 3; // CLOSED
    const res2 = await object.fetch(new Request('https://relay.test/status'));
    expect(res2.status).toBe(503);
  });

  it('releases stream slots and returns 503 when host.send throws', async () => {
    const tags = new Map<WebSocket, string[]>();
    let shouldThrow = true;
    const sent: ArrayBuffer[] = [];
    const host = {
      send: (d: ArrayBuffer) => {
        if (shouldThrow) throw new Error('socket dead');
        sent.push(d);
      },
      readyState: 1,
    } as unknown as WebSocket;
    tags.set(host, ['host']);
    const context = {
      setWebSocketAutoResponse() {},
      getWebSockets: (tag?: string) => [...tags].filter(([, t]) => !tag || t.includes(tag)).map(([ws]) => ws),
      getTags: (ws: WebSocket) => tags.get(ws) ?? [],
      acceptWebSocket(ws: WebSocket, value: string[]) { ws.accept(); tags.set(ws, value); sockets.push(ws); },
    } as unknown as DurableObjectState;
    const object = new HostRelay(context, env as any);

    // Exceed MAX_STREAMS with failing sends (HTTP + WebSocket); none may leak a slot.
    for (let i = 0; i < MAX_STREAMS + 5; i++) {
      const res = await object.fetch(new Request('https://relay.test/status', { method: 'POST', body: 'abc' }));
      expect(res.status).toBe(503);
    }
    const wsFail = await object.fetch(new Request('https://relay.test/terminal/ada', { headers: { Upgrade: 'websocket' } }));
    expect(wsFail.status).toBe(503);

    // Once host.send recovers, a new request succeeds instead of hitting 429.
    shouldThrow = false;
    const ok = object.fetch(new Request('https://relay.test/status'));
    await new Promise(resolve => setTimeout(resolve, 0));
    const id = unpack(sent[0]).id;
    await object.webSocketMessage(host, json(0x11, id, { status: 204, headers: {} }));
    await object.webSocketMessage(host, frame(0x13, id));
    expect((await ok).status).toBe(204);
  });

  it('releases Host-aborted requests before headers and during a stalled body', async () => {
    const { object, host, sent } = relay();

    const pending = object.fetch(new Request('https://relay.test/status'));
    await object.webSocketMessage(host, frame(0x7f, 1));
    const res = await pending;
    expect(res.status).toBe(502);
    expect(object['streams']()).toBe(0);

    const range = object.fetch(new Request('https://relay.test/media/clip.mp4', {
      headers: { range: 'bytes=0-1048575' },
    }));
    await object.webSocketMessage(host, json(0x11, 2, {
      status: 206, headers: { 'content-length': '1048576' },
    }));
    const response = await range;
    await object.webSocketMessage(host, frame(0x12, 2, new Uint8Array(256 * 1024)));
    const aborted = object.webSocketMessage(host, frame(0x7f, 2));
    expect(object['streams']()).toBe(0);
    await aborted;
    await expect(response.arrayBuffer()).rejects.toBeDefined();
    expect(sent.map(unpack).filter(f => f.kind === 0x7f)).toEqual([]);
  });
});
