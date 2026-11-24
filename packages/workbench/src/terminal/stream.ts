import type { PtyAttach, PtyFrame, PtyInput } from "@genehub/proto";

import { readMessages } from "../dataplane/exchange";
import type { DataStream } from "../dataplane/endpoint";
import { ClientQueueFullError, ClientRequestTooLargeError, MAX_RPC_BODY_BYTES, ProtocolError_, withTimeout, type Client } from "../protocol/client";

const encoder = new TextEncoder(), decoder = new TextDecoder();
const gap = "\r\n[终端输出过快，部分输出没有送达本窗口]\r\n";

async function awaitPeer(client: Client) {
  if (client.connectionState === "ready") return;
  let stop = () => {};
  try {
    await withTimeout(new Promise<void>((resolve, reject) => {
      const observe = (state: string) => {
        if (state === "ready") resolve();
        if (state === "closed") reject(new Error("terminal source closed"));
      };
      stop = client.onStateChange(observe);
      observe(client.connectionState);
    }), 30_000, "the terminal waited too long for connection");
  } finally {
    stop();
  }
}

type TerminalInput =
  { [T in PtyInput["type"]]: Omit<Extract<PtyInput, { type: T }>, "id"> }[PtyInput["type"]];
type PendingAnswer = { resolve(): void; reject(error: unknown): void };
type Attachment = { stream: DataStream; ready: Promise<string>; answers: Map<number, PendingAnswer> };
const pendingInputs = new WeakMap<Client, { count: number; bytes: number }>();

export async function openTerminal(client: Client, initial: PtyAttach, receive: (data: string | null) => void = () => {}) {
  await awaitPeer(client);
  let attachment: Attachment | undefined;
  let sequence = 0, closed = false;
  let stop = () => {};
  const detach = () => {
    closed = true;
    stop();
    attachment?.stream.reset();
  };
  const ended = () => new ProtocolError_({ code: "notFound", message: "terminal is not attached" });

  const attach = (metadata: PtyAttach, timeoutMs = 10_000) => {
    const stream = client.stream({ method: "pty", metadata });
    const answers = new Map<number, PendingAnswer>();
    const ready = withTimeout(stream.responseHead.then(head => {
      if (head.error) throw new ProtocolError_(head.error);
      const { ptyId, codec } = (head.metadata ?? {}) as { ptyId?: string; codec?: string };
      if (head.status !== 200 || codec !== "json-u32be" || typeof ptyId !== "string" ||
          (metadata.type === "resume" && ptyId !== metadata.ptyId)) {
        throw new Error("invalid terminal response");
      }
      return ptyId;
    }), timeoutMs, "terminal attachment timed out", () => stream.reset());
    const active = { stream, answers, ready };
    attachment = active;
    void (async () => {
      let failure: unknown = new Error("terminal stream ended before acknowledging input");
      try {
        await ready;
        for await (const body of readMessages(stream.body(), 2 * 1024 * 1024)) {
          if (active !== attachment || closed) return;
          const frame = JSON.parse(decoder.decode(body)) as PtyFrame;
          switch (frame.type) {
            case "output": receive(frame.data); break;
            case "gap": receive(gap); break;
            case "answer": {
              const answer = answers.get(frame.id);
              if (frame.error) answer?.reject(new ProtocolError_(frame.error));
              else answer?.resolve();
              break;
            }
            case "closed": detach(); receive(null); return;
          }
        }
      } catch (error) {
        failure = error;
        if (active === attachment && metadata.type === "resume" &&
            error instanceof ProtocolError_ && error.detail.code === "notFound") {
          detach();
          receive(null);
        }
      } finally {
        if (active === attachment) attachment = undefined;
        for (const answer of answers.values()) answer.reject(failure);
        stream.reset();
      }
    })();
    return active;
  };

  const ptyId = await attach(initial, 60_000).ready;
  const resume = () => attach({ type: "resume", ptyId });
  if (!closed) stop = client.onStateChange(state => {
    if (state === "closed") detach();
    else if (state !== "ready") {
      attachment?.stream.reset();
      attachment = undefined;
    } else if (!closed && !attachment) resume();
  });

  async function send(input: TerminalInput) {
    if (closed) throw ended();
    if (input.type === "write" && typeof input.data !== "string" ||
        input.type === "resize" && [input.cols, input.rows].some(value => !Number.isInteger(value) || value < 1 || value > 1000)) {
      throw new ProtocolError_({ code: "badRequest", message: "invalid terminal input" });
    }
    const id = ++sequence;
    const body = encoder.encode(JSON.stringify({ ...input, id }));
    if (body.byteLength > MAX_RPC_BODY_BYTES) throw new ClientRequestTooLargeError();
    const pending = pendingInputs.get(client) ?? { count: 0, bytes: 0 };
    if (pending.count >= 128 || pending.bytes + body.byteLength > 16 * 1024 * 1024) throw new ClientQueueFullError();
    pendingInputs.set(client, pending);
    pending.count++;
    pending.bytes += body.byteLength;
    try {
      await awaitPeer(client);
      if (closed) throw ended();
      const active = attachment ?? resume();
      await active.ready;
      const frame = new Uint8Array(body.byteLength + 4);
      new DataView(frame.buffer).setUint32(0, body.byteLength);
      frame.set(body, 4);
      const answer = new Promise<void>((resolve, reject) => active.answers.set(id, { resolve, reject }));
      try {
        await withTimeout(Promise.all([answer, active.stream.write(frame)]), 60_000, "terminal input was not acknowledged");
      } finally {
        active.answers.delete(id);
      }
    } finally {
      pending.bytes -= body.byteLength;
      if (--pending.count === 0) pendingInputs.delete(client);
    }
  }

  return {
    ptyId,
    write: (data: string) => send({ type: "write", data }),
    resize: (cols: number, rows: number) => send({ type: "resize", cols, rows }),
    async close() {
      try { if (!closed) await send({ type: "close" }); }
      finally { detach(); }
    },
    detach,
  };
}
