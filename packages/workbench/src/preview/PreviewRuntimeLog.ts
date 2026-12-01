export type PreviewRuntimeEvent = {
  at: number;
  kind: string;
  detail: Record<string, string | number | boolean | null>;
};

type LogEntry = { event: PreviewRuntimeEvent; line: string; bytes: number };
const encoder = new TextEncoder();
const maxBytes = 20 * 1024 * 1024;
const maxEntries = 50_000;

export class PreviewRuntimeLog {
  private entries: LogEntry[] = [];
  private first = 0;
  private bytes = 0;
  private dropped = 0;
  private revision = 0;
  private counted = 0;
  private listeners = new Set<() => void>();

  subscribe(listener: () => void) {
    this.listeners.add(listener);
    return () => { this.listeners.delete(listener); };
  }

  get count() { return this.counted; }

  private publish() {
    this.revision++;
    for (const listener of this.listeners) listener();
  }

  record(event: PreviewRuntimeEvent, { fresh = false, counted = true } = {}) {
    if (fresh) this.clear();
    if (counted) this.counted++;
    const line = JSON.stringify(event) + "\n";
    const bytes = encoder.encode(line).byteLength;
    if (bytes > maxBytes) {
      this.dropped++;
      this.publish();
      return;
    }
    this.entries.push({ event, line, bytes });
    this.bytes += bytes;
    while (this.bytes > maxBytes || this.entries.length - this.first > maxEntries) {
      this.bytes -= this.entries[this.first++]!.bytes;
      this.dropped++;
    }
    if (this.first >= 512 && this.first * 2 >= this.entries.length) {
      this.entries = this.entries.slice(this.first);
      this.first = 0;
    }
    this.publish();
  }

  private clear() {
    this.entries = [];
    this.first = 0;
    this.bytes = 0;
    this.dropped = 0;
  }

  reset() {
    this.clear();
    this.counted = 0;
    this.publish();
  }

  version() {
    return this.revision;
  }

  events(limit = this.size) {
    return this.entries.slice(Math.max(this.first, this.entries.length - limit)).map(entry => entry.event);
  }

  get size() {
    return this.entries.length - this.first;
  }

  get discarded() {
    return this.dropped;
  }

  export() {
    return new Blob([
      JSON.stringify({ kind: "log-summary", retained: this.size, discarded: this.dropped }) + "\n",
      ...this.entries.slice(this.first).map(entry => entry.line),
    ], { type: "application/x-ndjson" });
  }
}
