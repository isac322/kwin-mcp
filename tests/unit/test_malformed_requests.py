"""Every line that is recognisably a request gets an answer, however malformed it is.

A client waits for a missing answer until its own timeout. Lines that are no request get none:
answering a response or an error could start an endless exchange.
"""

from __future__ import annotations

import json
import subprocess
from typing import Any

import pytest

from driver._binary import BINARY

from ._server import NO_DESKTOP_ENV

HANDSHAKE = (
    b'{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25",'
    b'"capabilities":{},"clientInfo":{"name":"unit","version":"1"}}}\n'
    b'{"jsonrpc":"2.0","method":"notifications/initialized"}\n'
)
PING = b'{"jsonrpc":"2.0","id":99,"method":"ping"}'
PONG = {"jsonrpc": "2.0", "id": 99, "result": {}}
PARSE_ERROR = {"code": -32700, "message": "Parse error"}
INVALID_REQUEST = {"code": -32600, "message": "Invalid request"}


def answers(lines: bytes) -> list[dict[str, Any]]:
    """What a server that reads ``lines`` and then the end of its input writes."""
    result = subprocess.run(
        [BINARY, "mcp"],
        input=HANDSHAKE + lines,
        capture_output=True,
        env=NO_DESKTOP_ENV,
        timeout=30,
        check=True,
    )
    initialized, *rest = map(json.loads, result.stdout.splitlines())
    assert initialized["id"] == 0
    return rest


def type_text(text: bytes, request_id: bytes = b"5") -> bytes:
    return (
        b'{"jsonrpc":"2.0","id":%b,"method":"tools/call","params":'
        b'{"name":"keyboard_type","arguments":{"text":"%b"}}}' % (request_id, text)
    )


@pytest.mark.parametrize(
    ("line", "request_id", "error"),
    [
        pytest.param(type_text(rb"a\ud800b"), 5, PARSE_ERROR, id="surrogate"),
        pytest.param(type_text(rb"\ud800", b'"q"'), "q", PARSE_ERROR, id="surrogate-string-id"),
        pytest.param(type_text(rb"\ud800", rb'"\ud800"'), None, PARSE_ERROR, id="surrogate-in-id"),
        pytest.param(type_text(rb"\ud800", b"1.5"), None, PARSE_ERROR, id="surrogate-bad-id"),
        pytest.param(
            b'{"jsonrpc":"2.0","id":5,"method":"tools/call","params":'
            + b"[" * 5000
            + b"]" * 5000
            + b"}",
            5,
            PARSE_ERROR,
            id="deep-nesting",
        ),
        pytest.param(b'{"id":5,"method":"ping"}', 5, INVALID_REQUEST, id="no-jsonrpc"),
        pytest.param(
            b'{"jsonrpc":"2.0","id":5,"method":"tools/call","params":"x"}',
            5,
            INVALID_REQUEST,
            id="params-type",
        ),
        pytest.param(b'{"jsonrpc":"2.0","id":5,"method":7}', 5, INVALID_REQUEST, id="method-type"),
        pytest.param(
            b'{"jsonrpc":"2.0","id":null,"method":"ping"}', None, INVALID_REQUEST, id="null-id"
        ),
        pytest.param(
            b'{"jsonrpc":"2.0","id":1.5,"method":"ping"}', None, INVALID_REQUEST, id="float-id"
        ),
        pytest.param(
            b'{"jsonrpc":"2.0","id":18446744073709551616,"method":"ping"}',
            2**64,
            INVALID_REQUEST,
            id="huge-id",
        ),
    ],
)
def test_malformed_request_is_refused_with_its_id(
    line: bytes, request_id: int | str | None, error: dict[str, Any]
) -> None:
    refusal = {"jsonrpc": "2.0", "id": request_id, "error": error}
    assert answers(line + b"\n" + PING + b"\n") == [refusal, PONG]


@pytest.mark.parametrize(
    "line",
    [
        b"hello",
        b"\xff\xfe",
        b'{"jsonrpc":"2.0","id":5,"method":"ping"',
        b"null",
        b"[]",
        b'[{"jsonrpc":"2.0","id":5,"method":"ping"}]',
        b'{"id":5,"result":{}}',
        b'{"jsonrpc":"2.0","id":5,"error":"x"}',
        b'{"jsonrpc":"2.0","id":5,"method":"ping","error":"x"}',
        rb'{"jsonrpc":"2.0","id":5,"error":{"code":-1,"message":"\ud800"}}',
        b'{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Invalid request"}}',
        b'{"method":"notifications/initialized"}',
        b'{"jsonrpc":"2.0","id":null,"method":"notifications/initialized"}',
        rb'{"jsonrpc":"2.0","method":"notifications/x","params":{"a":"\ud800"}}',
    ],
)
def test_a_line_that_is_no_request_gets_no_answer(line: bytes) -> None:
    assert answers(line + b"\n" + PING + b"\n") == [PONG]


def test_invalid_utf8_is_replaced() -> None:
    request = b'{"jsonrpc":"2.0","id":"\xff","method":"ping"}\n'
    assert answers(request) == [{"jsonrpc": "2.0", "id": "\ufffd", "result": {}}]


@pytest.mark.parametrize("end", [b"", b"\r"])
def test_last_line_needs_no_newline(end: bytes) -> None:
    assert answers(PING + end) == [PONG]


def test_an_unknown_prompt_is_an_invalid_parameter() -> None:
    line = b'{"jsonrpc":"2.0","id":5,"method":"prompts/get","params":{"name":"nope"}}\n'
    error = {"code": -32602, "message": "Unknown prompt: nope"}
    assert answers(line) == [{"jsonrpc": "2.0", "id": 5, "error": error}]
