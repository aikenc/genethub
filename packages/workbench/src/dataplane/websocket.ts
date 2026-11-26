import { MessageRecordCarrier } from "./record-inbox";
import { MAX_DATA_FRAME_BYTES } from "./frame";
import type { RecordCarrier } from "./endpoint";

const SOCKET_BUFFER_HIGH_BYTES = 256 * 1024;
const SOCKET_BUFFER_LOW_BYTES = 128 * 1024;
const SOCKET_DRAIN_POLL_MS = 4;

export interface BinaryWebSocketLike {
  binaryType?: string;
  bufferedAmount?: number;
  send(data: string | ArrayBuffer | ArrayBufferView | Blob): void;
  close(code?: number, reason?: string): void;
  onopen: ((event: unknown) => void) | null;
  onclose: ((event: unknown) => void) | null;
  onerror: ((event: unknown) => void) | null;
  onmessage: ((event: { data: unknown }) => void) | null;
}

/** Ordered, message-preserving WebSocket adapter for secure records. */
export class WebSocketRecordCarrier extends MessageRecordCarrier implements RecordCarrier {
  constructor(private readonly socket: BinaryWebSocketLike) {
    super("WebSocket carrier");
    if ("binaryType" in socket) socket.binaryType = "arraybuffer";
    socket.onmessage = (event) => this.inbox.push(event.data);
    socket.onerror = (error) => this.fail(error);
    socket.onclose = (event) => this.fail(event);
  }

  async send(record: Uint8Array): Promise<void> {
    if (this.closed) throw new Error("WebSocket carrier is closed");
    if (record.byteLength > MAX_DATA_FRAME_BYTES) {
      throw new RangeError("WebSocket data record exceeds 16 KiB");
    }
    while (
      !this.closed &&
      (this.socket.bufferedAmount ?? 0) + record.byteLength >
        SOCKET_BUFFER_HIGH_BYTES
    ) {
      await new Promise<void>((resolve) => setTimeout(resolve, SOCKET_DRAIN_POLL_MS));
      while (
        !this.closed &&
        (this.socket.bufferedAmount ?? 0) > SOCKET_BUFFER_LOW_BYTES
      ) {
        await new Promise<void>((resolve) => setTimeout(resolve, SOCKET_DRAIN_POLL_MS));
      }
    }
    if (this.closed) throw new Error("WebSocket carrier is closed");
    this.socket.send(record);
  }

  protected closeCarrier(failed: boolean, reason = "data endpoint closed"): void {
    this.socket.close(1000, failed ? "carrier failed" : reason.slice(0, 123));
  }
}

export async function binaryMessage(value: unknown): Promise<Uint8Array> {
  if (value instanceof ArrayBuffer) return new Uint8Array(value);
  if (ArrayBuffer.isView(value)) {
    return new Uint8Array(
      value.buffer.slice(value.byteOffset, value.byteOffset + value.byteLength),
    );
  }
  if (typeof Blob !== "undefined" && value instanceof Blob) {
    return new Uint8Array(await value.arrayBuffer());
  }
  throw new TypeError("the data-plane WebSocket accepts binary messages only");
}
