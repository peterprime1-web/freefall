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
            assert kwargs["max_tokens"] == 8192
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


def test_a_recording_is_sent_inline_as_audio():
    wav = b"RIFF" + bytes(4) + b"WAVE" + bytes(36)
    _, _, _, media = parse_request(request(audio={"data": base64.b64encode(wav).decode()}))
    payload = build_payload([Message("user", "Transcribe")], media, 512, None)
    assert payload["contents"][-1]["parts"][0]["inline_data"] == {
        "mime_type": "audio/wav", "data": base64.b64encode(wav).decode()
    }


def test_a_malformed_recording_is_refused():
    for bad in ({"data": "!!"}, {"data": base64.b64encode(b"not audio").decode()}, "text"):
        try:
            parse_request(request(audio=bad))
        except ValueError as error:
            assert "recording" in str(error)
        else:
            raise AssertionError(bad)


def test_the_bridge_says_it_took_the_recording():
    class Heard:
        async def stream(self, messages, *, images, **kwargs):
            yield "hello"

    async def run():
        wav = b"RIFF" + bytes(4) + b"WAVE" + bytes(36)
        raw = request(audio={"data": base64.b64encode(wav).decode()})
        return [e["type"] async for e in response_events(raw, lambda *_: Heard())]

    assert asyncio.run(run()) == ["audio", "delta", "complete"]


class SearchingProvider:
    def __init__(self, fail=False):
        self.fail, self.search, self.seen = fail, False, []
        self.queries = ["rain [today]"]
        self.sources = [("example.com", "https://example.com/a(b)")]

    async def stream(self, messages, **kwargs):
        self.seen.append((self.search, [m.content for m in messages]))
        if self.fail and self.search:
            raise ProviderError("HTTP 429 from Gemini", status=429)
        yield "It rained."


def _search_request(**extra):
    old = "Earlier answer.\n\nSources:\n- [a](https://a.com)"
    turns = [{"role": "user", "content": "hi"}, {"role": "assistant", "content": old}, {"role": "user", "content": "rain?"}]
    return json.dumps({"model": "gemini-2.5-flash", "api_key": "k", "messages": turns, "search": True, **extra}).encode()


async def _reply(provider):
    events = [e async for e in response_events(_search_request(), lambda m, k: provider)]
    assert events[-1] == {"type": "complete"}
    return "".join(e.get("text", "") for e in events)


def test_a_searched_reply_lists_its_sources_and_does_not_send_old_lists_back():
    provider = SearchingProvider()
    text = asyncio.run(_reply(provider))
    assert "[example.com](https://example.com/a%28b%29)" in text
    assert "[Searched Google for: rain (today)](https://www.google.com/search?q=rain%20%5Btoday%5D)" in text
    assert provider.seen == [(True, ["hi", "Earlier answer.", "rain?"])]


def test_a_reply_still_comes_when_search_is_refused():
    provider = SearchingProvider(fail=True)
    text = asyncio.run(_reply(provider))
    assert "unavailable" in text and "It rained." in text and "Sources" not in text
    assert [s for s, _ in provider.seen] == [True, False]

