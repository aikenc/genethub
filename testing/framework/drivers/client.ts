import type { BlobRef, DeviceInventory, DeviceRemoteChange, RoundTrunk } from "@genehub/proto";
import { WebSocket } from "ws";

import {
  Client,
  type ClientDiagnosticEvent,
  type InviteChannelCredential,
  type LocalServerProof,
  type ProtocolDial,
  type WebSocketLike,
} from "@genehub/workbench/client";

type ClientRequest = Parameters<Client["call"]>[0];
type NamedRequest = Extract<ClientRequest, { payload: unknown }>;

export function act<Name extends NamedRequest["type"]>(
  client: Client, name: Name, args: Extract<NamedRequest, { type: Name }>["payload"],
) {
  return client.call({ type: name, payload: args } as NamedRequest);
}

export async function readTrunk(client: Client, sessionId: string, roundId: string, trunkIndex: number) {
  const [trunk] = await client.readObject<RoundTrunk[]>("round.trunk.read", {
    sessionId, refs: [{ roundId, trunkIndex }],
  });
  if (trunk?.summary.index !== trunkIndex) throw new Error("the daemon did not return the requested trunk");
  return trunk;
}

export async function readBlob(client: Client, sessionId: string, reference: BlobRef) {
  const reply = await act(client, "blob.read", { sessionId, blobs: [reference] });
  if (reply?.type !== "blobs" || reply.data.length !== 1 || reply.data[0]?.id !== reference.id) {
    throw new Error("the daemon did not return the requested blob");
  }
  return reply.data[0];
}

type RelaySettings = Omit<Extract<DeviceRemoteChange, { operation: "attach" }>, "operation">;

export async function configureRelay(client: Client, settings: RelaySettings | null) {
  const change: DeviceRemoteChange = settings
    ? { operation: "attach", ...settings }
    : { operation: "detach" };
  const reply = await act(client, "device.remote", change);
  if (reply?.type !== "ack") throw new Error("relay operation did not complete");
  return (await client.readObject<DeviceInventory>("devices")).remote;
}

export async function connectProductClient(input: ProtocolDial & {
  url: string;
  localServerProof?: LocalServerProof;
  credential?: { deviceId: string; secret: string };
  inviteCredential?: InviteChannelCredential;
  name?: string;
  socketFactory?: (url: string) => WebSocketLike;
  onDiagnostic?: (event: ClientDiagnosticEvent) => void;
  redial?: () => Promise<{
    url: string;
    localServerProof?: LocalServerProof;
    credential?: { deviceId: string; secret: string };
    inviteCredential?: InviteChannelCredential;
  }>;
}): Promise<Client> {
  const diagnostics: ClientDiagnosticEvent[] = [];
  const client = new Client({
    url: input.url,
    localServerProof: input.localServerProof,
    credential: input.credential,
    channelCredential: input.channelCredential,
    fabricRouteTicket: input.fabricRouteTicket,
    fabricAuthorizationExpiresAt: input.fabricAuthorizationExpiresAt,
    inviteCredential: input.inviteCredential,
    rtcEnabled: false,
    connectTimeoutMs: 45_000,
    helloTimeoutMs: 45_000,
    redialTimeoutMs: 45_000,
    onDiagnostic: (event) => {
      diagnostics.push(event);
      if (diagnostics.length > 12) diagnostics.shift();
      input.onDiagnostic?.(event);
    },
    redial: input.redial
      ? async () => {
          const next = await input.redial!();
          return {
            url: next.url,
            localServerProof: next.localServerProof,
            credential: next.credential,
            inviteCredential: next.inviteCredential,
          };
        }
      : undefined,
    socketFactory:
      input.socketFactory ?? ((url: string) => new WebSocket(url) as unknown as WebSocketLike),
    clientName: input.name ?? "testctl",
  });
  let lastError = "";
  client.connect();
  const deadline = Date.now() + 45_000;
  while (Date.now() < deadline) {
    if (client.connectionState === "ready") return client;
    if (client.failure) lastError = JSON.stringify(client.failure);
    if (client.connectionState === "closed") {
      throw new Error(
        `canonical Client closed: ${JSON.stringify(client.lastCloseReason ?? {})} ${lastError}; diagnostics=${JSON.stringify(diagnostics)}`,
      );
    }
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  const close = client.lastCloseReason;
  client.close();
  throw new Error(
    `canonical Client did not become ready (${client.connectionState}): ${JSON.stringify(close ?? {})} ${client.failure?.message ?? ""}; diagnostics=${JSON.stringify(diagnostics)}`,
  );
}
