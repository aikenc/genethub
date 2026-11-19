"""Exercise one possible snapshot/stream handoff at the logical level."""
import json


def resume(checkpoint, incoming):
    """Append continuous unseen bytes for one item generation, or re-read."""
    epoch, text = checkpoint
    for frame_epoch, start, value in incoming:
        if frame_epoch != epoch:
            return None
        if start > len(text):
            return None
        overlap = min(len(value), len(text) - start)
        if value[:overlap] != text[start:start + overlap]:
            return None
        text += value[overlap:]
    return text


def main():
    # Bytes define the offset. The Chinese prefix makes char/byte mismatch visible.
    initial = "前缀：".encode()
    text = initial + b"abcde"
    frames = [
        (7, len(initial), b"abc"),
        (7, len(initial) + 3, b"de"),
    ]
    for cut in range(len(initial), len(text) + 1):
        assert resume((7, text[:cut]), frames) == text
    running = (7, initial)
    assert resume(running, frames[1:]) is None  # Stream opened after an unseen prefix.
    assert resume(running, list(reversed(frames))) is None
    assert resume((8, initial), frames) is None
    assert resume((7, initial + b"wrong"), frames) is None
    assert resume((7, text), frames * 2) == text
    print(json.dumps({"snapshot_cuts": len(text) - len(initial) + 1,
                      "overlapping_replay": "deduplicated",
                      "missing_prefix_reordered_generation_or_conflict": "re-read"}))


if __name__ == "__main__":
    main()
