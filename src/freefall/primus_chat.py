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

import httpx

from .config import DEFAULT_BASE_URLS
from .providers.base import Frame, Message, ProviderError
from .providers.gemini import GeminiProvider

MAX_INPUT = 16 * 1024 * 1024
MAX_IMAGE = 8 * 1024 * 1024
MODEL_RE = re.compile(r"[A-Za-z0-9._-]{1,128}\Z")


class ChatRequestError(ValueError):
    pass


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

    try:
        make = provider_factory or (
            lambda selected_model, api_key: GeminiProvider(
                selected_model,
                api_key,
                DEFAULT_BASE_URLS["gemini"],
            )
        )
        provider = make(model, key)
        produced = False
        async for delta in provider.stream(messages, images=images, max_tokens=2048):
            if not isinstance(delta, str):
                continue
            if delta:
                produced = True
                yield {"type": "delta", "text": str(delta)}
        if not produced:
            yield {"type": "error", "message": "Gemini returned no text content.", "status": None}
            return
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
