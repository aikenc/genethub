import { listPrimaryAction } from "../ui/ListLayout";

export function FolderNameEditor({ name, onChange, onCreate, onCancel, busy, layout }: {
  name: string;
  onChange(name: string): void;
  onCreate(name: string): Promise<void>;
  onCancel(): void;
  busy: boolean;
  layout: "panel" | "picker";
}) {
  const picker = layout === "picker";
  const trimmed = name.trim();
  return (
    <div className={picker ? "flex items-center gap-2 border-t border-line px-4 py-3" : "flex shrink-0 items-center gap-2 border-b border-line px-2 py-2"}>
      <input
        autoFocus
        className={`min-w-0 flex-1 rounded border border-line bg-raised px-2 ${picker ? "py-1.5" : "py-1"} text-sm text-fg outline-none focus:border-accent`}
        value={name}
        aria-label="新文件夹名称"
        onChange={event => onChange(event.target.value)}
        onKeyDown={event => {
          if (event.key === "Enter") {
            event.preventDefault();
            if (!busy) void onCreate(trimmed);
          } else if (event.key === "Escape") {
            event.preventDefault();
            event.stopPropagation();
            onCancel();
          }
        }}
      />
      <button type="button" className={`rounded ${picker ? "px-3 py-1.5" : "px-2 py-1"} text-xs text-muted hover:bg-raised`} onClick={onCancel}>
        取消
      </button>
      <button type="button" className={picker ? listPrimaryAction : "rounded bg-accent px-2 py-1 text-xs text-white disabled:opacity-40"}
        disabled={busy || !trimmed} onClick={() => void onCreate(trimmed)}>
        创建
      </button>
    </div>
  );
}
