"""Fold upstream text into GeneHub items, deltas and usage."""

from dataclasses import dataclass
from typing import Callable, Dict, Hashable, Optional

from . import events, usage

Emit = Callable[[dict], None]


@dataclass
class TextBlock:
    kind: str
    item_id: Optional[str] = None
    text: str = ""

    def item(self, text: str) -> dict:
        builder = events.reasoning if self.kind == "thinking" else events.assistant_message
        return builder(self.item_id, text)


class TurnStream:
    def __init__(self, turn_id: Optional[str] = None) -> None:
        self.id = turn_id
        self.counter = 0
        self.usage = usage.Usage()
        self.blocks: Dict[Hashable, TextBlock] = {}

    def next_item_id(self) -> str:
        self.counter += 1
        return f"{self.id or 't0'}-{self.counter}"

    def progress(self, emit: Emit) -> None:
        if self.id is not None:
            emit(events.turn_progress(self.id, usage.with_live_output_rate(self.usage).to_wire()))

    def observe(self, text: str) -> None:
        usage.record_first_token(self.usage)
        usage.record_visible_output(self.usage, text)

    def append(
        self, emit: Emit, block: TextBlock, text: str, *,
        upstream_id: Optional[str] = None, announce_empty: bool = False, retain: bool = False,
    ) -> None:
        if self.id is None:
            return
        opening = block.item_id is None
        if opening:
            block.item_id = upstream_id or self.next_item_id()
            emit(events.item(self.id, block.item("" if announce_empty else text)))
        if retain:
            block.text += text
        if not opening or announce_empty:
            emit(events.text_delta(self.id, block.item_id, text))

    def snapshot(self, emit: Emit, block: TextBlock, text: str) -> None:
        if self.id is not None and block.item_id is not None:
            emit(events.item(self.id, block.item(text)))
