import type { AgentRequestDisplay, AgentRequestOutcome, AgentRequestQuestion, AgentUserRequest, InteractionAnswer } from "@genehub/proto";
import { useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";

import { controlTabStops, cycleDialogTab } from "../presentation/dialog-focus";
import { QrCode } from "../devices/QrCode";
import { usePendingAction, useScope } from "../protocol/scopes";
import { agentRequestKey, useAgents, useWorkbench, useWorkbenchAction } from "../session/store";

// Mount once in the shell. Each request owns its input values until it is dismissed or answered.
export function AgentRequestDialog() {
  const client = useWorkbench(state => state.connection === "closed" ? null : state.client);
  const hidden = useWorkbench(state => state.hiddenAgentRequests);
  const requests = useScope(client, "agent-requests");
  const request = requests?.find(entry => !hidden.includes(agentRequestKey(entry.agentId, entry.id)));
  const agentLabel = useAgents().find(agent => agent.id === request?.agentId)?.label;
  const answer = useWorkbenchAction("agent.requestAnswer");
  const hideAgentRequest = useWorkbench((state) => state.hideAgentRequest);
  if (!request || typeof document === "undefined") return null;
  return createPortal(
    <AgentRequestCard key={agentRequestKey(request.agentId, request.id)} request={request} agentLabel={agentLabel ?? request.agentId}
      onAnswer={outcome => answer({ agentId: request.agentId, requestId: request.id, outcome })}
      onDismiss={() => hideAgentRequest(request.agentId, request.id)} />, document.body,
  );
}

type AnswerInput = { selected?: string[]; text?: string };
const emptyInput: AnswerInput = {};

const FOCUSABLE = `a[href], ${controlTabStops}`;

export function AgentRequestCard({ request, agentLabel, onAnswer, onDismiss }: {
  request: AgentUserRequest;
  agentLabel: string;
  onAnswer(outcome: AgentRequestOutcome): Promise<unknown>;
  onDismiss(): void;
}) {
  const [inputs, setInputs] = useState(() => new Map<string, AnswerInput>());
  const edit = (id: string, change: AnswerInput) =>
    setInputs(current => new Map(current).set(id, { ...current.get(id), ...change }));
  const { busy, run } = usePendingAction();
  const panel = useRef<HTMLElement>(null);
  const dismiss = useRef(onDismiss);
  dismiss.current = onDismiss;
  const titleId = `agent-request-${request.id}`;

  const send = (outcome: AgentRequestOutcome) => {
    if (busy) return;
    void run(() => onAnswer(outcome));
  };

  // Capture Escape before the configuration window underneath processes it.
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      event.stopImmediatePropagation();
      dismiss.current();
    };
    window.addEventListener("keydown", onKey, true);
    const previous = document.activeElement;
    const frame = window.requestAnimationFrame(() => {
      const root = panel.current;
      if (!root || root.contains(document.activeElement)) return;
      const target = root.querySelector<HTMLElement>('input:not([type="radio"]):not([type="checkbox"])') ??
        root.querySelector<HTMLElement>("footer button") ?? root.querySelector<HTMLElement>(FOCUSABLE);
      target?.focus();
    });
    return () => {
      window.removeEventListener("keydown", onKey, true);
      window.cancelAnimationFrame(frame);
      if (previous instanceof HTMLElement && previous.isConnected) previous.focus();
    };
  }, []);

  // The footer already supplies the protocol's cancellation action.
  const choices = request.options.filter(option => option.id !== "cancel");
  const choose = (optionId: string) => {
    const answers = request.questions.map((question): InteractionAnswer => {
      const input = inputs.get(question.id) ?? emptyInput;
      return { questionId: question.id, selectedOptionIds: input.selected ?? [],
        ...(question.input ? { freeformText: input.text ?? "" } : {}) };
    });
    send({ type: "answered", optionId, answers });
  };

  return (
    <div className="fixed inset-0 z-[90] flex items-end justify-center bg-black/60 md:items-center md:p-4">
      <section ref={panel} role="dialog" aria-modal="true" aria-labelledby={titleId}
        onKeyDown={event => cycleDialogTab(event, FOCUSABLE)}
        className="flex max-h-[min(88dvh,40rem)] w-full max-w-lg flex-col overflow-hidden rounded-t-2xl border border-line-strong bg-surface shadow-2xl md:rounded-2xl">
        <header className="flex items-center gap-3 border-b border-line px-4 py-3">
          <div className="min-w-0 flex-1">
            <h2 id={titleId} className="font-medium text-fg">{request.title}</h2>
            <p className="truncate text-xs text-faint">{agentLabel} 的请求 · 只有你能回答</p>
          </div>
          <button type="button" aria-label="稍后处理" title="稍后处理（可在设置的 Agent 列表里再打开）"
            className="flex h-11 w-11 items-center justify-center rounded-full text-xl text-muted hover:bg-raised hover:text-fg"
            onClick={onDismiss}>×</button>
        </header>
        <form className="flex min-h-0 flex-1 flex-col" onSubmit={event => {
          event.preventDefault();
          if (choices[0]) choose(choices[0].id);
        }}>
          <div className="flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto px-4 py-3 text-sm">
            {request.detail && <p className="whitespace-pre-wrap text-muted">{request.detail}</p>}
            {request.display.map((item, index) => <DisplayItem key={index} item={item} />)}
            {request.questions.map(question => <Question key={question.id} question={question}
              input={inputs.get(question.id) ?? emptyInput} onChange={change => edit(question.id, change)} />)}
          </div>
          <footer className="flex flex-wrap justify-end gap-2 border-t border-line px-4 py-3">
            <button type="button" disabled={busy}
              className="mr-auto min-h-11 rounded px-3 text-sm text-muted hover:text-fg disabled:opacity-40"
              onClick={() => send({ type: "canceled" })}>取消请求</button>
            {choices.map((option, index) => (
              <button key={option.id} type={index === 0 ? "submit" : "button"} disabled={busy}
                className={"min-h-11 rounded px-4 text-sm disabled:opacity-40 " + (index === 0
                  ? "bg-accent text-white" : "border border-line text-fg hover:border-accent")}
                onClick={index === 0 ? undefined : () => choose(option.id)}>{option.label}</button>
            ))}
          </footer>
        </form>
      </section>
    </div>
  );
}

function DisplayItem({ item }: { item: AgentRequestDisplay }) {
  const code = item.kind === "code";
  const value = item.value;
  return (
    <div className={code ? "flex flex-col gap-1" : "flex flex-col gap-2"}>
      {item.label && <span className="text-xs text-faint">{item.label}</span>}
      {!code && item.render === "qr" && <QrCode value={value} label="登录二维码" />}
      <div className="flex items-center gap-2">
        {code ? (
          <code className="min-w-0 flex-1 select-all break-all rounded bg-raised px-3 py-2 font-mono text-2xl tracking-widest text-fg">
            {value}
          </code>
        ) : /^https?:\/\//i.test(value) ? (
          <a href={value} target="_blank" rel="noreferrer"
            className="min-w-0 flex-1 break-all text-accent underline decoration-dotted">{value}</a>
        ) : <span className="min-w-0 flex-1 select-all break-all text-fg">{value}</span>}
        <CopyButton value={value} label={code ? "复制代码" : "复制链接"} />
      </div>
    </div>
  );
}

function CopyButton({ value, label }: { value: string; label: string }) {
  const [copied, setCopied] = useState(false);
  return <button type="button" aria-label={label}
    className="min-h-11 shrink-0 rounded border border-line px-3 text-xs text-fg hover:border-accent"
    onClick={() => void navigator.clipboard?.writeText(value).then(() => setCopied(true), () => undefined)}>
    {copied ? "已复制" : "复制"}
  </button>;
}

function Question({ question, input, onChange }: {
  question: AgentRequestQuestion;
  input: AnswerInput;
  onChange(change: AnswerInput): void;
}) {
  const { selected = [], text = "" } = input;
  return (
    <fieldset className="flex flex-col gap-1.5">
      <legend className="mb-1 text-xs font-medium text-fg">{question.prompt}</legend>
      {question.options.map(({ id, label }) => {
        const checked = selected.includes(id);
        return (
          <label key={id} className="flex min-h-11 items-center gap-2 text-sm text-fg">
            <input type={question.allowMultiple ? "checkbox" : "radio"} name={"agent-request-" + question.id}
              value={id} checked={checked} onChange={() => onChange({
                selected: question.allowMultiple ? (checked ? selected.filter(value => value !== id) : [...selected, id]) : [id],
              })} />
            {label}
          </label>
        );
      })}
      {question.input && <input aria-label={question.prompt} type={question.input === "secret" ? "password" : "text"}
        autoComplete="off" spellCheck={false} value={text}
        className="h-11 rounded border border-line bg-surface px-2 text-sm text-fg outline-none focus:border-accent"
        onChange={event => onChange({ text: event.currentTarget.value })} />}
    </fieldset>
  );
}
