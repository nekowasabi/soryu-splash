import math
import os
import sys
import time
import unittest
from array import array

SR = os.environ.get("SPLASH_SERVER_ROOT")
TD = os.environ.get("SPLASH_TOKENIZER")
SKIP = not (SR and TD)

if not SKIP:
    sys.path.insert(0, SR)
    from server import protocol as wire
    from server.backend import (
        CallbackStreamer,
        Job,
        NativeBackend,
        NativeResult,
        _JobState,
    )
    from server.chat_format import MUSE_GLIMMER
    from server.chat_templates import ChatTemplates
    from server.constraints import ConstraintFactory
    from server.errors import APIError
    from server.frontend import Frontend, _scan_continuation, _validate_continuation
    from server.output import OutputReader
    from server.protocol import ReadyEvent, StartEvent, TokensEvent
    from server.thinking import ThinkingCodec
    from server.tokenization import load_tokenizer
    from server.tool_schema import ToolPolicy


def _ids(tok, text):
    return tok(text, add_special_tokens=False)["input_ids"]


class _Runtime:
    pass


class _Backend:
    def __init__(self, cap):
        self.runtime = _Runtime()
        self.runtime.capabilities = cap


def _frontend(tok, max_context=4096):
    ready = ReadyEvent(
        max_concurrent_requests=4,
        max_context_tokens=max_context,
        vision=True,
        vocabulary_size=len(tok),
        mask_rows=64,
        stop_token_ids=tuple(_ids(tok, t) for t in MUSE_GLIMMER.stop_tokens),
    )
    return Frontend(
        tok,
        _Backend(ready),
        "muse_glimmer",
        math.inf,
        constraint_factory=ConstraintFactory(
            ConstraintFactory.table(tok, MUSE_GLIMMER, len(tok)), ready
        ),
        chat_templates=ChatTemplates(
            tok, opens_own_message=MUSE_GLIMMER.opens_own_message
        ),
        chat_format=MUSE_GLIMMER,
        thinking_codec=ThinkingCodec(),
        response_store=None,
    )


class ValidateContinuationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if SKIP:
            raise unittest.SkipTest("env not set")
        cls.tok = load_tokenizer(TD)

    def _bad(self, value):
        with self.assertRaises(APIError) as c:
            _validate_continuation({"continuation": value}, len(self.tok))
        self.assertEqual(c.exception.status, 400)

    def test_not_list_empty_bool_range(self):
        for v in (
            "abc",
            (1, 2),
            1,
            None,
            [],
            [True],
            [1, True],
            [-1],
            [len(self.tok)],
            [len(self.tok) + 1],
        ):
            self._bad(v)

    def test_missing_valid(self):
        self.assertEqual(_validate_continuation({}, len(self.tok)), ())
        self.assertEqual(
            _validate_continuation({"continuation": [1, 2]}, len(self.tok)), (1, 2)
        )


class ScanContinuationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if SKIP:
            raise unittest.SkipTest("env not set")
        cls.tok = load_tokenizer(TD)
        cls.think = _ids(cls.tok, "thinking")[0]
        cls.hello = _ids(cls.tok, "hello")[0]
        cls.header = MUSE_GLIMMER.budget_start_ids
        cls.end = MUSE_GLIMMER.think_end_id

    def test_closed(self):
        spent, open_ = _scan_continuation(
            [*self.header, self.think, self.end], [1, 2], False, MUSE_GLIMMER
        )
        self.assertEqual((spent, open_), (1, False))

    def test_open_and_full_header(self):
        self.assertEqual(
            _scan_continuation([self.think, self.hello], [1], True, MUSE_GLIMMER),
            (2, True),
        )
        self.assertEqual(
            _scan_continuation([self.think], [*self.header], False, MUSE_GLIMMER),
            (1, True),
        )

    def test_heading_cut_midway(self):
        for cont in ([self.header[2]], [self.header[2], self.header[3]]):
            self.assertEqual(
                _scan_continuation(cont, [1, *self.header[:2]], False, MUSE_GLIMMER),
                (0, False),
            )

    def test_cumulative_no_double(self):
        first = [*self.header, self.think]
        cum = [*self.header, self.think, self.hello]
        self.assertEqual(_scan_continuation(first, [1], False, MUSE_GLIMMER)[0], 1)
        self.assertEqual(_scan_continuation(cum, [1], False, MUSE_GLIMMER), (2, True))


class ChatJobTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if SKIP:
            raise unittest.SkipTest("env not set")
        cls.tok = load_tokenizer(TD)
        cls.fe = _frontend(cls.tok)
        cls.think = _ids(cls.tok, "thinking")[0]
        cls.hello = _ids(cls.tok, "hello")[0]
        cls.tail = [328, 19669, 200023]

    def _job(self, body):
        return self.fe.chat_job(body, deadline=time.monotonic() + 10, without_slot=True)

    def test_remaining_zero_adds_think_end_no_grammar(self):
        job = self._job(
            {
                "messages": [{"role": "user", "content": "hi"}],
                "max_tokens": 10,
                "thinking_token_budget": 2,
                "continuation": [*self.tail, self.think, self.hello],
            }
        )
        self.assertEqual(
            job.continuation,
            (*self.tail, self.think, self.hello, MUSE_GLIMMER.think_end_id),
        )
        self.assertEqual((job.thinking_token_budget, job.max_new_tokens), (0, 10))
        self.assertIsNone(job.constraint)
        self.assertEqual(
            list(job.prompt_tokens[-len(job.continuation) :]), list(job.continuation)
        )

    def test_remaining_caps_max_new(self):
        job = self._job(
            {
                "messages": [{"role": "user", "content": "hi"}],
                "max_tokens": 10,
                "thinking_token_budget": 5,
                "continuation": [*self.tail, self.think, self.hello],
            }
        )
        self.assertEqual((job.thinking_token_budget, job.max_new_tokens), (3, 3))
        self.assertEqual(job.continuation, (*self.tail, self.think, self.hello))

    def test_length_excess_400(self):
        with self.assertRaises(APIError) as c:
            self._job(
                {
                    "messages": [{"role": "user", "content": "hi"}],
                    "max_tokens": 10,
                    "continuation": [100] * 5000,
                }
            )
        self.assertEqual(c.exception.status, 400)

    def test_grammar_violation_400(self):
        body = {
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 10,
            "enable_thinking": False,
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "x",
                    "schema": {
                        "type": "object",
                        "properties": {"a": {"type": "integer"}},
                        "required": ["a"],
                    },
                },
            },
            "continuation": [self.hello],
        }
        with self.assertRaises(APIError) as c:
            self._job(body)
        self.assertEqual(c.exception.status, 400)

    def test_no_continuation(self):
        body = {"messages": [{"role": "user", "content": "hi"}], "max_tokens": 10}
        job = self._job(body)
        self.assertEqual(job.continuation, ())
        self.assertEqual(list(job.prompt_tokens), list(self._job(body).prompt_tokens))


class BackendReplayTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if SKIP:
            raise unittest.SkipTest("env not set")
        cls.tok = load_tokenizer(TD)
        cls.first = ' to=get_weather<|message|>\n<atem:function_calls>\n<atem:invoke name="get_weather">\n<atem:parameter name="city">Par'
        cls.rest = "is</atem:parameter>\n</atem:invoke>\n<|eom|>"
        cls.first_ids = _ids(cls.tok, cls.first)
        cls.rest_ids = _ids(cls.tok, cls.rest)

    def test_replay_then_tokens(self):
        backend = NativeBackend(_Runtime(), self.tok, lambda rec: None)
        job = Job(
            request_id=1,
            prompt_tokens=array("I", [1, 2]),
            max_new_tokens=10,
            seed=-1,
            sampling=wire.SamplingParameters(),
            deadline=time.monotonic() + 10,
            chat_format=MUSE_GLIMMER,
            continuation=tuple(self.first_ids),
        )
        pieces = []
        streamer = CallbackStreamer(
            self.tok,
            lambda text: pieces.append(text),
            (),
            None,
            MUSE_GLIMMER.tags,
            MUSE_GLIMMER.header_tag,
            None,
            None,
        )
        state = _JobState(job, streamer)
        backend._on_event(
            state, StartEvent(request_id=1, lane=0, matched_prompt_tokens=0)
        )
        self.assertTrue(state.continuation_replayed)
        self.assertEqual(streamer.token_ids, self.first_ids)
        backend._on_event(
            state,
            TokensEvent(
                request_id=1,
                sequence_offset=len(self.first_ids),
                tokens=tuple(self.rest_ids),
            ),
        )
        self.assertEqual(streamer.token_ids, [*self.first_ids, *self.rest_ids])
        self.assertEqual("".join(pieces), self.first + self.rest)
        before = list(pieces)
        backend._on_event(
            state, StartEvent(request_id=1, lane=0, matched_prompt_tokens=0)
        )
        self.assertEqual(pieces, before)
        policy = ToolPolicy(
            schemas={
                "get_weather": {
                    "type": "object",
                    "properties": {"city": {"type": "string"}},
                    "required": ["city"],
                }
            },
            required=False,
            parallel=True,
            strict=frozenset(),
            constrained=False,
        )
        reader = OutputReader(MUSE_GLIMMER, policy, 1, thinking=False, answering=False)
        for piece in pieces:
            reader.put(piece)
        reader.finish(False, False)
        self.assertEqual(len(reader.calls), 1)
        self.assertEqual(reader.calls[0]["function"]["name"], "get_weather")
        self.assertEqual(reader.calls[0]["function"]["arguments"], '{"city":"Paris"}')
        self.assertEqual(reader.rejections, [])


class NativeResultMetricsTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if SKIP:
            raise unittest.SkipTest("env not set")

    def _res(self, reason, cont):
        return NativeResult(
            reason=reason,
            prompt_tokens=10,
            completion_tokens=5,
            start_to_first_token_ms=1.0,
            first_token_to_done_ms=2.0,
            request_wall_ms=3.0,
            continuation=cont,
        )

    def test_length_only(self):
        self.assertEqual(self._res("length", (1, 2)).metrics["continuation"], [1, 2])
        self.assertNotIn("continuation", self._res("stop", (1, 2)).metrics)
        self.assertNotIn("continuation", self._res("length", ()).metrics)


if __name__ == "__main__":
    unittest.main()
