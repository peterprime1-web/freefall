import asyncio
import base64
import json

import httpx

from freefall.primus_chat import parse_request, response_events
from freefall.providers.base import Message, ProviderError
from freefall.providers.gemini import build_payload


def request(**changes):
    obj = {
        "model": "gemini-2.5-flash",
        "api_key": "secret-test-key",
        "messages": [{"role": "user", "content": "Hello"}],
    }
    obj.update(changes)
    return json.dumps(obj).encode()


def test_parse_request_preserves_multi_turn_context_and_model():
    model, key, messages, images = parse_request(
        request(
            model="gemini-custom-preview",
            messages=[
                {"role": "user", "content": "First"},
                {"role": "assistant", "content": "Earlier answer"},
                {"role": "user", "content": "Continue"},
            ],
        )
    )
    assert model == "gemini-custom-preview"
    assert key == "secret-test-key"
    assert messages == [
        Message("user", "First"),
        Message("assistant", "Earlier answer"),
        Message("user", "Continue"),
    ]
    assert images == []


def test_parse_and_send_screen_image_through_gemini_provider_contract():
    jpeg = b"\xff\xd8screen-jpeg\xff\xd9"
    raw = request(messages=[{"role": "user", "content": "What is this?"}], images=[{"mime_type": "image/jpeg", "width": 1440, "height": 900, "data": base64.b64encode(jpeg).decode()}])
    _, _, _, images = parse_request(raw)
    assert len(images) == 1 and images[0].jpeg == jpeg
    assert (images[0].width, images[0].height) == (1440, 900)
    payload = build_payload([Message("user", "What is this?")], images, 2048, None)
    assert payload["contents"][-1]["parts"][0]["inline_data"] == {
        "mime_type": "image/jpeg", "data": base64.b64encode(jpeg).decode()
    }

    class VisionProvider:
        async def stream(self, messages, *, images, **kwargs):
            assert messages[-1].content == "What is this?"
            assert images[0].jpeg == jpeg
            assert images[0].mime == "image/jpeg"
            yield "A visible screen."

    events = asyncio.run(_collect(response_events(raw, lambda model, key: VisionProvider())))
    assert events == [{"type": "delta", "text": "A visible screen."}, {"type": "complete"}]

    class FailedVisionProvider:
        async def stream(self, messages, **kwargs):
            raise ProviderError("Gemini image request failed")
            yield ""

    failure = asyncio.run(_collect(response_events(raw, lambda model, key: FailedVisionProvider())))
    assert failure[0]["type"] == "error" and "image request failed" in failure[0]["message"]


def test_malformed_or_oversized_screen_image_is_rejected():
    malformed = request(images=[{"mime_type": "image/jpeg", "width": 10, "height": 10, "data": "%%%"}])
    try:
        parse_request(malformed)
    except ValueError as exc:
        assert "malformed" in str(exc)
    else:
        raise AssertionError("invalid base64 image was accepted")


def test_malformed_request_and_missing_key_become_safe_errors():
    async def events(raw):
        return [event async for event in response_events(raw)]

    malformed = asyncio.run(events(b"{bad"))
    missing = asyncio.run(events(request(api_key="  ")))
    assert malformed == [{"type": "error", "message": "invalid chat request", "status": None}]
    assert "API key is missing" in missing[0]["message"]
    assert "secret-test-key" not in json.dumps(missing)


def test_streamed_deltas_and_empty_reply_completion():
    class Provider:
        async def stream(self, messages, **kwargs):
            assert messages[-1].content == "Hello"
            assert kwargs["max_tokens"] == 2048
            yield "Hi "
            yield "there."

    events = asyncio.run(_collect(response_events(request(), lambda model, key: Provider())))
    assert events == [{"type": "delta", "text": "Hi "}, {"type": "delta", "text": "there."}, {"type": "complete"}]

    class EmptyProvider:
        async def stream(self, messages, **kwargs):
            if False:
                yield ""

    empty = asyncio.run(_collect(response_events(request(), lambda model, key: EmptyProvider())))
    assert empty[0]["type"] == "error"
    assert "no text content" in empty[0]["message"]


def test_rate_limit_and_network_failures_are_reported_without_secrets():
    class LimitedProvider:
        async def stream(self, messages, **kwargs):
            raise ProviderError("HTTP 429 from generativelanguage.googleapis.com: rate limited", status=429, retry_after=2)
            yield ""

    class NetworkProvider:
        async def stream(self, messages, **kwargs):
            raise httpx.ConnectError("could include secret-test-key in details")
            yield ""

    class TimeoutProvider:
        async def stream(self, messages, **kwargs):
            raise httpx.ReadTimeout("could include secret-test-key in details")
            yield ""

    limited = asyncio.run(_collect(response_events(request(), lambda model, key: LimitedProvider())))
    network = asyncio.run(_collect(response_events(request(), lambda model, key: NetworkProvider())))
    timeout = asyncio.run(_collect(response_events(request(), lambda model, key: TimeoutProvider())))
    assert limited[0]["status"] == 429 and limited[0]["retry_after"] == 2
    assert "secret-test-key" not in json.dumps(limited)
    assert "network request failed" in network[0]["message"]
    assert "timed out" in timeout[0]["message"]
    assert "secret-test-key" not in json.dumps(network)
    assert "secret-test-key" not in json.dumps(timeout)


async def _collect(events):
    return [event async for event in events]
