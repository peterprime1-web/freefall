import asyncio
import json

import httpx

from freefall.primus_chat import parse_request, response_events
from freefall.providers.base import Message, ProviderError


def request(**changes):
    obj = {
        "model": "gemini-2.5-flash",
        "api_key": "secret-test-key",
        "messages": [{"role": "user", "content": "Hello"}],
    }
    obj.update(changes)
    return json.dumps(obj).encode()


def test_parse_request_preserves_multi_turn_context_and_model():
    model, key, messages = parse_request(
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
