import { MessageRecordCarrier } from "./record-inbox";

import {
  FabricEndpoint,
  FabricReset,
  FabricStreamResetError,
  type FabricSocketLike,
  type FabricStream,
} from "../fabric";
import { DataEndpoint, type DataEndpointOptions, type RecordCarrier } from "./endpoint";
import { MAX_DATA_FRAME_BYTES } from "./frame";
import { raceDeadline } from "./deferred";
import { decodePeerWelcome, preparePeerHandshake, type PeerCredential } from "./handshake";

export interface FabricDataLink {
  endpoint: DataEndpoint;
  fabric: FabricEndpoint;
  close(): void;
}

export async function openFabricDataLink(options: {
  url: string;
  routeTicket: string;
  credential: PeerCredential;
  signal?: AbortSignal;
  clientName?: string;
  rtcSupported: boolean;
  socketFactory?: (url: string) => FabricSocketLike;
  onError?: (error: unknown) => void;
  onDiagnostic?: DataEndpointOptions["onDiagnostic"];
}): Promise<FabricDataLink> {
  const fabric = new FabricEndpoint({
    url: options.url,
    reconnect: false,
    maxFrameBytes: MAX_DATA_FRAME_BYTES + 28,
    maxBufferedBytes: 256 * 1024,
    ...(options.socketFactory ? { socketFactory: options.socketFactory } : {}),
    ...(options.onError ? { onError: options.onError } : {}),
  });
  const abort = () => fabric.close();
  options.signal?.addEventListener("abort", abort, { once: true });
  try {
    if (options.signal?.aborted) throw new Error("Fabric admission cancelled");
    await fabric.connect();
    const prepared = await preparePeerHandshake(options.credential, {
      clientName: options.clientName,
      rtcSupported: options.rtcSupported,
    });
    const stream = fabric.open(options.routeTicket, prepared.helloBytes);
    const welcomeBytes = await raceDeadline(stream.accepted, 10_000, () => new Error("Fabric peer handshake timed out"));
    if (welcomeBytes.byteLength === 0 || welcomeBytes.byteLength > 8 * 1024) {
      throw new Error("the daemon returned an invalid Fabric peer welcome");
    }
    const handshake = await prepared.complete(decodePeerWelcome(welcomeBytes));
    if (options.signal?.aborted) throw new Error("Fabric admission cancelled");
    const carrier = new FabricRecordCarrier(fabric, stream);
    const endpoint = new DataEndpoint({
      role: "client",
      path: "fabric",
      carrier,
      key: handshake.key,

      maxReceiveBytesPerStream: 64 * 1024 * 1024,
      ...(options.onError ? { onError: options.onError } : {}),
      ...(options.onDiagnostic ? { onDiagnostic: options.onDiagnostic } : {}),
    });
    await endpoint.ready();
    return {
      endpoint,
      fabric,
      close() {
        endpoint.close("Fabric peer link closed");
      },
    };
  } catch (error) {
    fabric.close();
    throw error;
  } finally {
    options.signal?.removeEventListener("abort", abort);
  }
}

class FabricRecordCarrier extends MessageRecordCarrier implements RecordCarrier {
  constructor(
    private readonly fabric: FabricEndpoint,
    private readonly stream: FabricStream,
  ) {
    super("Fabric peer carrier");
    stream.onData((record) => this.inbox.push(record));
    stream.onRemoteFinish(() => this.fail(new Error("Fabric peer finished the carrier")));
    void stream.done.then((result) => {
      if (result.type === "connectionClosed") this.fail(result.error);
      else if (result.type === "reset") this.fail(new FabricStreamResetError(result.code));
    });
  }

  send(record: Uint8Array): Promise<void> {
    if (this.closed) return Promise.reject(new Error("Fabric peer carrier is closed"));
    if (record.byteLength > MAX_DATA_FRAME_BYTES) {
      return Promise.reject(new RangeError("Fabric peer record exceeds 16 KiB"));
    }
    return this.stream.sendAsync(record);
  }

  protected closeCarrier(failed: boolean): void {
    if (!failed && this.stream.phase !== "closed") {
      try {
        this.stream.reset(FabricReset.EndpointClosed);
      } catch {
        // The physical endpoint may already have closed the operation.
      }
    }
    this.fabric.close();
  }
}
