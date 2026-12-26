import asyncio
import json
import unittest
from types import SimpleNamespace
from unittest.mock import AsyncMock

from pi_local_agent import Bridge, usage


class BridgeTest(unittest.IsolatedAsyncioTestCase):
    async def test_session_auth_and_isolation(self):
        environment = SimpleNamespace(
            exec=AsyncMock(
                return_value=SimpleNamespace(return_code=0, stdout="ok", stderr="")
            )
        )
        one = Bridge(environment)
        two = Bridge(environment)
        payload = json.dumps({"command": "pwd", "timeout": 2}).encode()
        async with await asyncio.start_server(one.handle, "127.0.0.1", 0) as server:
            port = server.sockets[0].getsockname()[1]
            self.assertNotIn(port, (8080, 5800))
            for token, code in [(two.token, 403), (one.token, 200)]:
                reader, writer = await asyncio.open_connection("127.0.0.1", port)
                writer.write(
                    f"POST /tool HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {len(payload)}\r\n\r\n".encode()
                    + payload
                )
                await writer.drain()
                response = await asyncio.wait_for(reader.read(), 3)
                writer.close()
                await writer.wait_closed()
                self.assertTrue(response.startswith(f"HTTP/1.1 {code} ".encode()))
        environment.exec.assert_awaited_once()
        self.assertIn("timeout -k 3 2", environment.exec.await_args.args[0])
        self.assertFalse(one.pending)

    def test_native_usage(self):
        event = {
            "data": {
                "usage": {
                    "prompt_tokens": 400,
                    "completion_tokens": 11,
                    "prompt_tokens_details": {"cached_tokens": 352},
                    "completion_tokens_details": {"reasoning_tokens": 3},
                },
                "timings": {"prompt_ms": 20, "predicted_ms": 55},
                "finish_reason": "tool_calls",
                "max_tokens": 16384,
                "thinking_token_budget": 12288,
                "effort": "high",
            }
        }
        measured = usage(event)
        self.assertEqual(
            (measured["cached_tokens"], measured["context_limit"], measured["sec"]),
            (352, 262144, 0.075),
        )
