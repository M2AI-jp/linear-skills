"""Only in-process calls. Every test replaces the Keychain process and HTTP opener."""

import ast
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import time
import unittest
from unittest.mock import patch
import urllib.error

SPEC = importlib.util.spec_from_file_location("linear_api", Path(__file__).resolve().parents[1] / "linear_api.py")
api = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(api)

READ = "{ viewer { id } }"
WRITE = 'mutation { issueDelete(id:"x") { success } }'
RESPONSE = b'{"data":{"viewer":{"id":"u"}}}'
SECRET = "FAKE-CREDENTIAL-FRAGMENT"


class LinearApiTest(unittest.TestCase):
    def replace(self, obj, name, **kwargs):
        mock = patch.object(obj, name, **kwargs)
        self.addCleanup(mock.stop)
        return mock.start()

    def setUp(self):
        # Fail before any real I/O even if a transport or credential mock is accidentally removed.
        self.replace(subprocess, "Popen", side_effect=AssertionError("Unexpected process"))
        self.replace(api.http.client.HTTPSConnection, "connect", side_effect=AssertionError("Unexpected connection"))
        self.run = self.replace(api.subprocess, "run", return_value=subprocess.CompletedProcess(
            [], 0, (SECRET + "\n").encode()))
        self.credential = self.replace(api, "credential", wraps=api.credential)
        self.builder = self.replace(api.urllib.request, "build_opener")
        self.send = self.builder.return_value.open

    def call(self, *args, raw="", response=RESPONSE):
        for mock in (self.credential, self.run, self.builder, self.send):
            mock.reset_mock()
        self.send.return_value = io.BytesIO(response)
        self.out, self.err = io.StringIO(), io.StringIO()
        with patch("sys.stdin", io.StringIO(raw)), patch("sys.stdout", self.out), patch("sys.stderr", self.err):
            code = api.main(list(args))
        if code:
            self.assertEqual(self.out.getvalue(), "")
            self.assertNotIn("FRAGMENT", self.err.getvalue())
            self.assertNotIn("Traceback", self.err.getvalue())
        return code

    def refused(self, *args, raw=""):
        self.assertEqual(self.call(*args, raw=raw), 2, self.err.getvalue())
        self.credential.assert_not_called()
        self.run.assert_not_called()
        self.builder.assert_not_called()
        self.send.assert_not_called()

    def test_writes_in_any_definition_are_rejected_before_auth(self):
        for query in (WRITE, "\ufeff ,# read\r" + WRITE, 'mutation X($i:I!){change(input:$i){id}}',
                      'query Q { x(arg:"}") } ' + WRITE, WRITE + READ, READ + WRITE,
                      'query Q { x(t:"""text \\""" } { """) } ' + WRITE,
                      "fragment F on Issue { id } " + WRITE, "subscription S { changed }",
                      "query Q { viewer { id } } subscription S { changed }"):
            with self.subTest(query=query):
                self.refused("--query", query)
                self.refused(raw=json.dumps({"query": query, "operationName": "Q"}))
        for flag in ("--allow-write", "--allow", "--allow-write=" + SECRET):
            self.refused(flag, "--query", WRITE)
        self.refused("--query", WRITE, "--query", READ)

    def test_invalid_or_ambiguous_documents(self):
        for query in ("", "# ignored", "query % { x }", "query A", "query { }", "query { viewer { } }",
                      "{ x(a:) }", "{ x(a:1 a:2) }", "{ x(a:00) }", "{ } }", "query { x } garbage",
                      'query { x(t:"unterminated) }', 'query { x(t:"""abc) }', '{ x(t:"\\q") }',
                      "{ a(x: [1}) { id } ]", "fragment F on Issue { id }", "{ ...Unknown }",
                      "{ ...F } fragment F on User { ...F }", "type X { id: ID }", "{ x(y:$v) }",
                      "query Q($v:Int $v:Int){x(y:$v)}", "query A { x } query B { y }",
                      "{ x } query Q { y }", "query Q { x } query Q { y }", "{ x " * 40 + "}" * 40):
            with self.subTest(query=query):
                self.refused("--query", query)
        for operation in (False, "", "Other", ["Q"]):
            self.refused(raw=json.dumps({"query": "query Q { x }", "operationName": operation}))

    def test_persisted_queries_batch_requests_and_unexpected_fields(self):
        ext = {"persistedQuery": {"version": 1, "sha256Hash": "a" * 64}}
        for payload in ([], [{"query": READ}], {}, {"extensions": ext}, {"query": READ, "extensions": ext},
                        {"query": READ, "extensions": None}, {"query": READ, "persistedQuery": ext},
                        {"query": READ, "documentId": "x"}, {"query": READ, "id": 1},
                        {"query": READ, "other": {}}, {"query": [], "variables": []},
                        {"query": "query($v:X){x(v:$v)}", "variables": {"v": ext}}):
            with self.subTest(payload=payload):
                self.refused(raw=json.dumps(payload))

    def test_duplicate_keys_in_both_orders_and_at_depth(self):
        for first, second in ((READ, WRITE), (WRITE, READ), (READ, READ)):
            self.refused(raw='{"query":%s,"\\u0071uery":%s}' % (json.dumps(first), json.dumps(second)))
        self.refused(raw='{"query":"query Q { x }","operationName":"other","operationName":"Q"}')
        query = "query($v:X!) { x(v:$v) }"
        nested = '{"v":[{"key":1,"key":2}]}'
        self.refused(raw='{"query":"%s","variables":%s}' % (query, nested))
        self.refused("--query", query, "--variables", nested)

    def test_raw_and_encoded_input_limits(self):
        self.refused(raw=json.dumps({"query": READ}) + " " * api.MAX_REQUEST)
        self.refused("--query", READ + " #" + "あ" * (api.MAX_REQUEST // 3))
        self.refused("--query", READ, "--variables", " " * api.MAX_REQUEST + "{}")
        self.refused("--query", READ + " " * (api.MAX_REQUEST - len(READ)))
        self.refused("--query", READ + " #" + SECRET + "\x00")

    def test_invalid_variable_types_keys_lengths_and_depth(self):
        query = "query Q($v:Int!) { x(n:$v) }"
        for raw in ("", "[]", "{}", '{"v":3,"unknown":1}', '{"v":null}', '{"v":true}', '{"v":"3"}',
                    '{"v":2147483648}', '{"v":NaN}', '{"v":1e999}', '{"v":[1]}'):
            self.refused("--query", query, "--variables", raw)
        for value in ({"invalid-key": 1}, {"paymentMethod": {}}, "a" * 65537):
            self.refused("--query", "query($x:X) { x(x:$x) }", "--variables", json.dumps({"x": value}))
        self.refused("--query", "query($x:X) { x(x:$x) }", "--variables",
                     '{"x":' + "[" * 40 + "]" * 40 + "}")
        self.refused("--query", "query { viewer { alias: billingEmail } }")

    def test_imported_execute_validates_before_authentication(self):
        for payload in ({"query": WRITE}, {"query": READ, "extensions": {}}, {"query": " " * api.MAX_REQUEST}):
            with self.assertRaises(api.WriteRefused):
                api.execute(payload)
        self.credential.assert_not_called()
        self.builder.assert_not_called()
        self.send.assert_not_called()

    def test_valid_reads_are_sent_once_with_unchanged_variables(self):
        for payload in (
            {"query": READ}, {"query": "# mutation\rquery mutation { mutation: viewer { id } }"},
            {"query": 'query { a(t:"} mutation { # billing") }'},
            {"query": 'query { a(t:"""text \\""" } mutation { """) }'},
            {"query": 'query A { x } query B { ...F } fragment F on Query { y }', "operationName": "B"},
            {"query": 'query Q($q:String!){ search(q:$q){ id } }', "variables": {"q": WRITE}},
            {"query": 'query($a:[Int!]=[1]){ viewer { ... on User { x(a:$a) } } }'},
            {"query": 'query($x:Boolean!){ ...F } fragment F on Query { y @include(if:$x) }',
             "variables": {"x": True}},
        ):
            with self.subTest(payload=payload):
                self.assertEqual(self.call(raw=json.dumps(payload)), 0, self.err.getvalue())
                self.credential.assert_called_once()
                self.send.assert_called_once()
                request = self.send.call_args.args[0]
                self.assertEqual(request.full_url, api.ENDPOINT)
                self.assertEqual(request.method, "POST")
                self.assertEqual(json.loads(request.data), payload)

    def test_harness_accepts_only_registered_reads_and_expected_variables(self):
        queries = {node.targets[0].id: ast.literal_eval(node.value) for node in ast.parse(
            api.HARNESS.read_text(encoding="utf-8")).body if isinstance(node, ast.Assign)
            and getattr(node.targets[0], "id", "") in ("PROJECT_Q", "ISSUES_Q", "RELATIONS_Q")}
        self.assertEqual(len(queries), 3)
        for name, query in queries.items():
            values = {"id": "abc", "after": "next" if name == "RELATIONS_Q" else None}
            self.assertEqual(self.call("--harness", raw=json.dumps({"query": query, "variables": values})),
                             0, self.err.getvalue())
            for invalid in ({"id": "abc"}, {"id": "", "after": "next"}, {"id": "abc", "after": ""}):
                self.refused("--harness", raw=json.dumps({"query": query, "variables": invalid}))
        self.refused("--harness", raw=json.dumps({"query": READ}))
        self.refused("--harness", "--query", READ)
        self.refused("--harness", raw=json.dumps({"query": WRITE}))

    def test_only_dedicated_keychain_and_clean_child_environment(self):
        with patch.dict(os.environ, {"LINEAR_API_KEY": SECRET, "OTHER_SECRET": SECRET}):
            self.assertEqual(self.call("--query", READ), 0)
            args, kwargs = self.run.call_args
            self.assertEqual(args[0], ["/usr/bin/security", "find-generic-password", "-s",
                                       "codex-linear-api-readonly", "-w"])
            self.assertEqual(kwargs["env"], {"PATH": "/usr/bin:/bin"})
            self.assertEqual(kwargs["timeout"], 15)
            self.assertIs(kwargs["stderr"], subprocess.DEVNULL)
            self.run.return_value = subprocess.CompletedProcess([], 1, SECRET.encode())
            self.assertEqual(self.call("--query", READ), 1)
            self.run.assert_called_once()
            self.send.assert_not_called()
            self.run.side_effect = subprocess.TimeoutExpired(SECRET, 15)
            self.assertEqual(self.call("--query", READ), 1)
            self.send.assert_not_called()

    def test_identity_check_does_not_disclose_mismatched_identity(self):
        self.refused("--check")
        args = ("--check", "--account", "example@test.invalid", "--organization", "org")
        body = b'{"data":{"viewer":{"email":"example@test.invalid"},"organization":{"id":"org"}}}'
        self.assertEqual(self.call(*args, response=body), 0)
        self.assertEqual(json.loads(self.out.getvalue()), {"verified": True})
        self.assertEqual(self.call(*args, response=body.replace(b'"org"', b'"FRAGMENT"')), 1)

    def test_no_redirects_retries_or_raw_errors(self):
        errors = (urllib.error.HTTPError(api.ENDPOINT, 403, SECRET, {}, io.BytesIO(SECRET.encode())),
                  OSError(SECRET), api.http.client.BadStatusLine(SECRET))
        for error in errors:
            self.send.side_effect = error
            self.assertEqual(self.call("--query", READ), 1)
            self.send.assert_called_once()
            self.assertTrue(any(isinstance(h, api.NoRedirect) for h in self.builder.call_args.args))
        self.assertIsNone(api.NoRedirect().redirect_request(None, None, 302, SECRET, {}, "https://test.invalid"))

    def test_partial_malformed_duplicate_or_oversized_replies_fail_without_echo(self):
        for raw in (b'{"data":{"x":1},"errors":[{"message":"FRAGMENT"}]}', b'{"data":{}}',
                    b'{"data":{"result":[{"success":false}]}}', b'FRAGMENT', b'\xffFRAGMENT',
                    b'{"data":{"x":"FRAGMENT"},"data":{"x":1}}', RESPONSE + b" " * api.MAX_RESPONSE):
            self.assertEqual(self.call("--query", READ, response=raw), 1)
        for status, length in ((206, len(RESPONSE)), (200, len(RESPONSE) + 1)):
            body = io.BytesIO(RESPONSE)
            body.status, body.length = status, length
            self.send.side_effect = [body]
            self.assertEqual(self.call("--query", READ), 1)

    def test_credential_time_reduces_network_budget_and_expiry_prevents_send(self):
        with patch.object(api.time, "monotonic", side_effect=[0, 0, 0, 12, 13]):
            self.assertEqual(self.call("--query", READ), 0)
            self.assertEqual(self.send.call_args.kwargs["timeout"], api.TIMEOUT - 12)
        with patch.object(api.time, "monotonic", side_effect=[0, 0, 0, api.TIMEOUT + 1]):
            self.assertEqual(self.call("--query", READ), 1)
            self.send.assert_not_called()

    def test_deadline_interrupts_body_read(self):
        class SlowBody(io.BytesIO):
            def read(self, size):
                time.sleep(1)
                return super().read(size)

        self.send.side_effect = lambda *args, **kwargs: SlowBody(RESPONSE)
        with patch.object(api, "TIMEOUT", 0.1):
            start = time.monotonic()
            self.assertEqual(self.call("--query", READ), 1)
            self.assertLess(time.monotonic() - start, 0.9)
            self.assertIn("timed out", self.err.getvalue())
