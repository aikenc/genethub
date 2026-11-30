import { randomFillSync } from "node:crypto";
import {
  decodeFabricFrame as decodeFrame, decodeFabricOpenPayload as decodeOpen,
  encodeFabricFrame as encodeFrame, encodeFabricOpenPayload as encodeOpen,
  newFabricStreamId as newStreamId, type FabricFrame as WireFrame, type FabricOpenPayload as WireOpen,
} from "@genehub/proto/fabric-frame";

export {
  FABRIC_VERSION, FABRIC_HEADER_BYTES, FABRIC_STREAM_ID_BYTES, FABRIC_TRANSPORT_FLOW,
  FABRIC_ZERO_STREAM_ID as ZERO_STREAM_ID,
  FABRIC_MAX_ROUTE_TICKET_BYTES as MAX_ROUTE_TICKET_BYTES,
  FABRIC_MAX_OPERATION_METADATA_BYTES as MAX_OPERATION_METADATA_BYTES,
  FabricKind, FabricReset,
} from "@genehub/proto/fabric-frame";

export type FabricFrame = Omit<WireFrame, "payload"> & { payload: Buffer };
export type FabricOpenPayload = Omit<WireOpen, "opaqueHello"> & { opaqueHello: Buffer };

const bufferView = (bytes: Uint8Array): Buffer =>
  Buffer.isBuffer(bytes) ? bytes : Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength);

export function newFabricStreamId(): string {
  return newStreamId(bytes => randomFillSync(bytes));
}

export function encodeFabricFrame(frame: FabricFrame): Buffer {
  return bufferView(encodeFrame(frame));
}

export function decodeFabricFrame(data: Buffer): FabricFrame | null {
  const frame = decodeFrame(data, false);
  return frame && { ...frame, payload: bufferView(frame.payload) };
}

export function encodeFabricOpenPayload(routeTicket: string, opaqueHello: Buffer): Buffer {
  return bufferView(encodeOpen(routeTicket, opaqueHello));
}

export function decodeFabricOpenPayload(payload: Buffer): FabricOpenPayload | null {
  const open = decodeOpen(payload, false);
  return open && { ...open, opaqueHello: bufferView(open.opaqueHello) };
}
