/**
 * The only module allowed to know which shell it is running in.
 *
 * Business components must never branch on the host. When they need something
 * only one shell can do, it goes behind this interface, or it is declared
 * optional and the entry point is hidden when it is missing — the same way an
 * agent's `Capabilities` decide which controls exist (`web-workbench.md` §7).
 */

import type { Endpoint, Target } from "../protocol/target";
export type { Endpoint, Target } from "../protocol/target";

import { locatorsMatch } from "../location/locator";
import { formatWorkbenchPath, parseWorkbenchPath } from "../location/workbench";
import { goApp, readAppHref } from "../location/history";
import {
  findMachine,
  listMachines,
  type PairedMachine,
  readPairingLink,
  rememberMachine,
  watchPairedMachines,
} from "../devices/machines";
export interface Notification {
  title: string;
  body?: string;
}

/**
 * The parts of a window only its owner can move.
 *
 * One object rather than five optional methods, so that "does this shell have a
 * frame we are responsible for drawing?" is a single question. A browser tab is
 * not a window anyone here owns, so this is absent there and the workbench
 * draws no title bar at all.
 */
export interface WindowControls {
  minimize(): void;
  /** Returns whether the window ended up maximised, so the icon can follow. */
  toggleMaximize(): Promise<boolean>;
  isMaximized(): Promise<boolean>;
  /**
   * Asks to close. What that means is the shell's business — on the desktop it
   * is "hide and keep the daemon running", which is the whole point of the tray.
   */
  close(): void;
  /** Keeps the colour the OS paints mid-resize in step with the palette. */
  setBackground(dark: boolean): void;
}

export interface Host {
  readonly kind: "browser" | "desktop";
  /** Opaque identity namespace for optional local read caches. */
  cacheScope?(): Promise<string | null>;
  /** Where to connect on startup, or null when the user has to choose. */
  endpoint(): Promise<Endpoint | null>;
  /**
   * Every machine this client can drive, for the switcher in the sidebar.
   *
   * Optional so that a host with exactly one machine — a test double, an
   * embedder that only ever points at one daemon — stays a two-method object
   * and gets no switcher rather than a list of one.
   */
  targets?(options?: { requireComplete?: boolean }): Promise<Target[]>;
  watchTargets?(listener: () => void): () => void;
  /**
   * Switches to one of them, returning where to connect.
   *
   * Called again on every reconnect rather than once per switch, because a
   * forwarding ticket is spent by the connection that used it: a host that
   * mints one here must mint a fresh one each time, and one that does not
   * simply returns the same address.
   */
  openTarget?(id: string, options?: { remember?: boolean }): Promise<Endpoint>;
  /** Explicit navigation from the embedding shell; peeks/redials never emit it. */
  onTargetRequested?(listener: (target: Target, endpoint: Endpoint) => void): () => void;
  notify(notification: Notification): void;
  openExternal(url: string): void;
  /**
   * Asks the OS to run an installer the machine has already downloaded.
   *
   * Desktop only, and no fallback: a browser cannot run a file, and one on a
   * phone is not even on the machine the file is sitting on. Where this is
   * missing the prompt says where the installer is instead of offering a button
   * that could not work.
   */
  installUpdate?(path: string): Promise<void>;
  /**
   * Opens a page that is part of getting signed in.
   *
   * Separate from `openExternal` because the answer differs by shell: a browser
   * opens a tab, but a desktop app opens a window of its own rather than
   * throwing the user out to a different browser and back. Absent means "no
   * difference here" and callers fall back to `openExternal`.
   */
  openWindow?(url: string): void;
  /**
   * Present only where this app owns the window frame, which is where the
   * workbench has to draw the title bar itself.
   */
  window?: WindowControls;
  /** Present only where a native picker exists. Starts near current work when possible. */
  pickDirectory?(initialDirectory?: string): Promise<string | null>;
  /** Native picker restricted to VS Code .code-workspace files. */
  pickWorkspaceFile?(initialDirectory?: string): Promise<string | null>;
  /**
   * Reveals the log directory in the file manager.
   *
   * Desktop only, and deliberately not a fallback: the logs are on the machine,
   * and a browser on a phone has nothing it could open. The workbench reads logs
   * over the connection instead (`log.tail`), which works from anywhere.
   */
  openLogs?(): void;
  /**
   * Announces that the endpoint has moved, and returns an unsubscribe.
   *
   * A restarted daemon listens on a new port with a new token, so retrying the
   * old address forever is the one thing a client must not do. Only shells that
   * own the daemon can know this; a browser has nothing to offer here.
   */
  onEndpointChange?(listener: () => void): () => void;
  /**
   * This shell's own version.
   *
   * Absent in a browser, which is not a build of anything: the page arrived from
   * wherever it is served, and the only version worth printing there is the one
   * the machine reported. Present on the desktop because the thing a person
   * reinstalls is the shell. When the selected daemon is local, disagreement is
   * how a half-finished bundle upgrade shows itself; with a remote daemon the
   * two belong to different machines and update independently.
   */
  appVersion?(): Promise<string | null>;
  /** The shell asking the workbench to show remote access, e.g. from a tray menu. */
  onPairRequested?(listener: () => void): () => void;
  /**
   * The shell asking whether a newer build exists, e.g. from a tray menu.
   *
   * The shell only asks; the daemon is what looks. So this carries nothing —
   * the answer comes back over the connection the workbench already has, which
   * is also what makes the same button work in a browser on a phone.
   */
  onUpdateRequested?(listener: () => void): () => void;
  /**
   * The shell asking for a fresh way into this machine's identity. Separate
   * from pairing because it is what someone reaches for after losing the
   * browser they were signed in on, and it must not require finding a setting.
   */
  onClaimRequested?(listener: () => void): () => void;
  /**
   * An unredeemed pairing invite the user arrived with, if this shell can be
   * arrived at by link at all. A desktop app cannot.
   */
  pendingPairing?(): { code: string; endpoint: string } | null;
  /** Records the redeemed pairing so later visits connect without one. */
  rememberPairing?(machine: PairedMachine): void;
  /**
   * Why there is no endpoint, when the shell is the one that was supposed to
   * provide it. A desktop app with no machine to connect to is broken rather
   * than waiting for the user to choose, and the difference has to reach the
   * screen: the alternative is an app that looks idle while its daemon failed.
   */
  problem?(): Promise<string | null>;
  /** Tries again after `problem()`. Returns once it has an answer either way. */
  retry?(): Promise<void>;
}

let detected: Host | undefined;

export function detectHost(): Host {
  // Desktop WebView is always an ordinary browser; the hosted page has no native bridge.
  return detected ??= browserHost();
}

/**
 * In a browser the endpoint arrives in the fragment, put there by the Hub page
 * that minted the ticket. The fragment rather than the query string on purpose:
 * it is not sent to the server, so the ticket stays out of access logs.
 */
export function browserHost(
  location: Pick<Location, "hash"> = window.location,
): Host {
  return {
    kind: "browser",
    watchTargets: watchPairedMachines,
    async cacheScope() {return "browser-paired";},
    async endpoint() {
      const fragment = new URLSearchParams(location.hash.replace(/^#/, ""));
      const url = fragment.get("endpoint");
      const { pathname, search } = readAppHref();
      const workbench = parseWorkbenchPath(pathname, search);
      const machine = workbench ? listMachines().find(entry => locatorsMatch(entry.machineId, workbench.deviceHandle)) : null;
      // Shared clients change the path without re-spending a ticket merely to
      // update the fragment. A reload must follow that path's paired identity.
      if (machine) return reach(machine, machine.endpoint);
      const paired = url ? findMachine(url) : null;
      if (paired && workbench && !locatorsMatch(paired.machineId, workbench.deviceHandle)) return null;
      return url ? reach(paired, url) : null;
    },
    async targets() {
      // Every paired machine is remote here. The browser is not running on any
      // of them; even the one on this very computer is reached the same way.
      return listMachines().map((machine) => ({
        id: machine.machineId,
        deviceHandle: machine.machineId,
        label: machine.name,
        kind: "remote" as const,
        fingerprint: machine.fingerprint,
      }));
    },
    async openTarget(id, options) {
      const machine = listMachines().find((entry) => entry.machineId === id);
      if (!machine)
        throw new Error("这台机器不在本地名册里，可能已经被忘掉了。");
      // The address bar follows the switch, so a reload stays on the machine
      // the user is looking at rather than jumping back to the one they
      // arrived on.
      if (options?.remember !== false) {
        const { pathname, search } = readAppHref();
        const current = parseWorkbenchPath(pathname, search);
        const next = current
          ? {
              ...current,
              deviceHandle: machine.machineId,
              ...(locatorsMatch(current.deviceHandle, machine.machineId)
                ? {}
                : { workspaceId: null, sessionId: null, preview: null, tabs: [] }),
            }
          : {
              deviceHandle: machine.machineId,
              workspaceId: null,
              sessionId: null,
              preview: null,
              dialog: null,
            };
        goApp(formatWorkbenchPath(next), "replace");
        window.location.hash = `endpoint=${encodeURIComponent(machine.endpoint)}`;
      }
      return reach(machine, machine.endpoint);
    },
    notify({ title, body }) {
      if (typeof Notification === "undefined") return;
      if (Notification.permission === "granted") {
        new Notification(title, body === undefined ? undefined : { body });
        return;
      }
      if (Notification.permission !== "denied")
        void Notification.requestPermission();
    },
    openExternal(url) {
      window.open(url, "_blank", "noopener,noreferrer");
    },
    pendingPairing() {
      return readPairingLink(location.hash);
    },
    rememberPairing(machine) {
      rememberMachine(machine);
      // Drops the one-time code from the address bar so a reload does not try
      // to spend it twice. The path is the bookmarkable identity; the fragment
      // keeps a self-hosted rendezvous that must not hit access logs.
      const path = formatWorkbenchPath({
        deviceHandle: machine.machineId,
        workspaceId: null,
        sessionId: null,
        preview: null,
        dialog: null,
      });
      goApp(path, "replace");
      window.location.hash = `endpoint=${encodeURIComponent(machine.endpoint)}`;
    },
  };
}

/**
 * What it takes to reach a machine we paired with.
 *
 * The credential has to ride along: a machine reached through a rendezvous
 * relay will not answer without it, and it is the one thing the address alone
 * cannot carry.
 */
function reach(paired: PairedMachine | null, url: string): Endpoint {
  return {
    url,
    via: url.includes("/fabric/v2") ? "relay" : "lan",
    label: paired?.name ?? new URL(url).host,
    fingerprint: paired?.fingerprint,
    credential: paired
      ? { deviceId: paired.deviceId, secret: paired.secret }
      : undefined,
  };
}
