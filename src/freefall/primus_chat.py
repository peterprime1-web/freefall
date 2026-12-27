"""Private JSON-lines bridge for Primus's native Windows chat shell.

The API key arrives only on stdin and is never written to stdout or logs.
Actual Gemini requests and SSE parsing reuse providers.gemini.GeminiProvider.
"""

from __future__ import annotations

import asyncio
import base64
import binascii
import json
import re
import sys
from collections.abc import AsyncIterator, Callable
from typing import Any
from urllib.parse import quote

import httpx

from .config import DEFAULT_BASE_URLS
from .providers._http import client
from .providers.base import Frame, Message, ProviderError
from .providers.gemini import GeminiProvider

MAX_INPUT = 16 * 1024 * 1024
MAX_IMAGE = 8 * 1024 * 1024
MAX_AUDIO = 1024 * 1024  # 30 s of 16 kHz mono 16-bit
MODEL_RE = re.compile(r"[A-Za-z0-9._-]{1,128}\Z")


class ChatRequestError(ValueError):
    pass


class AudioClip:
    """One spoken utterance, sent inline for transcription and never stored."""

    mime = "audio/wav"

    def __init__(self, wav: bytes) -> None:
        self._wav = wav

    def b64(self) -> str:
        return base64.b64encode(self._wav).decode("ascii")


SOURCES = "\n\nSources:\n- ["


def wants_search(raw: bytes) -> bool:
    """Only an ordinary chat reply asks to search; never one with a picture or
    recording."""
    try:
        obj = json.loads(raw)
        return obj.get("search") is True and not obj.get("images") and not obj.get("audio")
    except (UnicodeDecodeError, json.JSONDecodeError, AttributeError):
        return False


def source_list(provider: Any) -> str:
    """Markdown links to what a searched reply used, or nothing."""

    def label(text: str) -> str:
        return " ".join(text.replace("[", "(").replace("]", ")").split())[:120]

    lines = [
        f"- [{label(title)}]({quote(uri, safe=':/?&=%#+,;@!$~*-._')})"
        for title, uri in getattr(provider, "sources", [])[:5]
    ]
    lines += [
        f"- [Searched Google for: {label(q)}](https://www.google.com/search?q={quote(q, safe='')})"
        for q in getattr(provider, "queries", [])[:3]
    ]
    return "\n\nSources:\n" + "\n".join(lines) if lines else ""


def parse_request(raw: bytes) -> tuple[str, str, list[Message], list[Frame]]:
    if len(raw) > MAX_INPUT:
        raise ChatRequestError("conversation is too large")
    try:
        obj = json.loads(raw)
    except (UnicodeDecodeError, json.JSONDecodeError):
        raise ChatRequestError("invalid chat request") from None
    if not isinstance(obj, dict):
        raise ChatRequestError("invalid chat request")
    model = obj.get("model")
    key = obj.get("api_key")
    turns = obj.get("messages")
    if not isinstance(key, str) or not key.strip():
        raise ChatRequestError("Gemini API key is missing. Add it in Settings.")
    if not isinstance(model, str) or not MODEL_RE.fullmatch(model):
        raise ChatRequestError("model name must use letters, numbers, dot, underscore or hyphen")
    if not isinstance(turns, list) or not turns:
        raise ChatRequestError("conversation has no messages")
    messages: list[Message] = []
    for turn in turns:
        if not isinstance(turn, dict) or turn.get("role") not in ("user", "assistant"):
            raise ChatRequestError("conversation contains an invalid message")
        text = turn.get("content")
        if not isinstance(text, str) or not text:
            raise ChatRequestError("conversation contains an empty message")
        if turn["role"] == "assistant":
            # The link list was for the user; the model does not need it back.
            text = text.split(SOURCES)[0] or text
        messages.append(Message("assistant" if turn["role"] == "assistant" else "user", text))
    images: list[Frame] = []
    raw_images = obj.get("images", [])
    if not isinstance(raw_images, list) or len(raw_images) > 1:
        raise ChatRequestError("chat request contains an invalid image list")
    for image in raw_images:
        if not isinstance(image, dict) or image.get("mime_type") != "image/jpeg":
            raise ChatRequestError("screen inspection image must be a JPEG")
        data = image.get("data")
        width, height = image.get("width"), image.get("height")
        if not isinstance(data, str) or len(data) > ((MAX_IMAGE + 2) // 3) * 4:
            raise ChatRequestError("screen inspection image is too large")
        if not isinstance(width, int) or not isinstance(height, int) or not (1 <= width <= 8192 and 1 <= height <= 8192):
            raise ChatRequestError("screen inspection image dimensions are invalid")
        try:
            jpeg = base64.b64decode(data, validate=True)
        except (binascii.Error, ValueError):
            raise ChatRequestError("screen inspection image is malformed") from None
        if not jpeg or len(jpeg) > MAX_IMAGE:
            raise ChatRequestError("screen inspection image is too large")
        images.append(Frame(jpeg=jpeg, width=width, height=height, t=0.0, label="Primus screen inspection"))
    audio = obj.get("audio")
    if audio is not None:
        data = audio.get("data") if isinstance(audio, dict) else None
        if not isinstance(data, str) or len(data) > ((MAX_AUDIO + 2) // 3) * 4:
            raise ChatRequestError("the recording is too large or malformed")
        try:
            wav = base64.b64decode(data, validate=True)
        except (binascii.Error, ValueError):
            raise ChatRequestError("the recording is malformed") from None
        if images or len(wav) < 44 or wav[:4] != b"RIFF" or wav[8:12] != b"WAVE":
            raise ChatRequestError("the recording is malformed")
        images.append(AudioClip(wav))
    return model, key.strip(), messages, images


async def response_events(
    raw: bytes,
    provider_factory: Callable[[str, str], Any] | None = None,
) -> AsyncIterator[dict[str, Any]]:
    try:
        model, key, messages, images = parse_request(raw)
    except ChatRequestError as exc:
        yield {"type": "error", "message": str(exc), "status": None}
        return

    if any(isinstance(item, AudioClip) for item in images):
        # Tells the app this bridge really passes the recording on.
        yield {"type": "audio"}

    try:
        make = provider_factory or (
            lambda selected_model, api_key: GeminiProvider(
                selected_model,
                api_key,
                DEFAULT_BASE_URLS["gemini"],
            )
        )
        provider = make(model, key)
        search = wants_search(raw)
        produced = False
        while True:
            provider.search = search
            try:
                async for delta in provider.stream(messages, images=images, max_tokens=8192):
                    if not isinstance(delta, str):
                        continue
                    if delta:
                        produced = True
                        yield {"type": "delta", "text": str(delta)}
                break
            except ProviderError:
                if not search or produced:
                    raise
                # The model or the key's quota may not allow searching.
                search = False
                yield {"type": "delta", "text": "(Web search is unavailable right now, so this may be out of date.)\n\n"}
        if not produced:
            yield {"type": "error", "message": "Gemini returned no text content.", "status": None}
            return
        if getattr(getattr(provider, "timing", None), "truncated", False):
            yield {"type": "delta", "text": "\n\n(The reply hit its length limit. Ask me to continue.)"}
        sources = source_list(provider) if search else ""
        if sources:
            yield {"type": "delta", "text": sources}
        yield {"type": "complete"}
    except ProviderError as exc:
        yield {
            "type": "error",
            "message": str(exc)[:600],
            "status": exc.status,
            "retry_after": exc.retry_after,
        }
    except httpx.TimeoutException:
        yield {"type": "error", "message": "Gemini request timed out. Try again.", "status": None}
    except httpx.HTTPError:
        yield {"type": "error", "message": "Gemini network request failed. Check the connection and try again.", "status": None}
    except Exception:
        # Do not include arbitrary exception text: third-party errors can echo
        # request data. ProviderError already contains a scrubbed safe message.
        yield {"type": "error", "message": "Gemini could not complete the request.", "status": None}


async def _run() -> int:
    # Primus may start this ahead of a request: do the slow setup (loading
    # certificates) before waiting for it.
    client(DEFAULT_BASE_URLS["gemini"])
    raw = sys.stdin.buffer.read(MAX_INPUT + 1)
    async for event in response_events(raw):
        sys.stdout.write(json.dumps(event, ensure_ascii=True, separators=(",", ":")) + "\n")
        sys.stdout.flush()
        if event["type"] == "error":
            return 1
    return 0


def main() -> int:
    try:
        return asyncio.run(_run())
    except KeyboardInterrupt:
        return 130


if __name__ == "__main__":
    raise SystemExit(main())
