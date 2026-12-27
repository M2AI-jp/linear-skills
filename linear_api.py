#!/usr/bin/env python3
"""Send a validated, read-only Linear GraphQL request using a dedicated macOS Keychain entry."""

import argparse
import ast
import contextlib
import http.client
import json
import math
from pathlib import Path
import re
import signal
import subprocess
import sys
import time
import urllib.request

ENDPOINT = "https://api.linear.app/graphql"
SERVICE = "codex-linear-api-readonly"
CHECK_QUERY = "query { viewer { email } organization { id } }"
HARNESS = Path(__file__).resolve().parent / "skills/linear-workflow/harness"
MAX_REQUEST = 1 << 20
MAX_RESPONSE = 8 << 20
MAX_DEPTH = 32
TIMEOUT = 60


class ApiError(Exception):
    """Only fixed diagnostic messages may be sent to stderr."""


class WriteRefused(ApiError):
    """The input could not be confirmed as a read before authentication."""


def require(condition):
    if not condition:
        raise WriteRefused("Expected a valid read-only GraphQL request. Nothing was sent.")


def unique_object(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError
    return obj


def finite_number(text):
    number = float(text)
    if not math.isfinite(number):
        raise ValueError
    return number


def decode(raw):
    return json.loads(raw, object_pairs_hook=unique_object,
                      parse_constant=finite_number, parse_float=finite_number)


def permitted_name(name):
    # Keep the existing restriction on billing-related fields and variable keys.
    key = name.lower().replace("_", "")
    return key not in {
        "organizationstarttrial", "organizationstarttrialforplan", "partnerofferredeem",
        "usagealert", "usagealerts", "subscription", "paidsubscription", "persistedquery",
    } and not any(part in key for part in ("billing", "payment", "invoice", "checkout", "creditpurchase"))


# The lexer consumes every character. In a block string only \""" escapes the terminator.
NAME = re.compile(r"[_A-Za-z][_0-9A-Za-z]*")
TOKEN = re.compile(
    r'(?P<ignored>[\ufeff\t\n\r ,]+|#[^\r\n]*)'
    r'|(?P<block>"""(?:\\"""|(?!"""|\\""")[\s\S])*""")'
    r'|(?P<string>"(?!"")(?:[^"\\\x00-\x1f]|\\(?:["\\/bfnrt]|u[0-9A-Fa-f]{4}))*")'
    rf'|(?P<name>{NAME.pattern})'
    r'|-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?(?![0-9A-Za-z_.])'
    r'|\.\.\.|[!$():=@\[\]{}]'
)


def tokens(text):
    require(not re.search(r"[\x00-\x08\x0b\x0c\x0e-\x1f]", text))
    at = count = 0
    while at < len(text):
        token = TOKEN.match(text, at)
        require(token)
        at = token.end()
        if token.lastgroup == "ignored":
            continue
        count += 1
        require(count <= 16384)
        if token.lastgroup == "name":
            require(permitted_name(token.group()))
        elif token.lastgroup == "string":
            json.loads(token.group()).encode("utf-8")  # Reject unpaired surrogate escapes.
        yield token.group()


class Document:
    """Parse the executable read subset. Unknown syntax and other operations fail closed."""

    def __init__(self, text):
        self.stream = tokens(text)
        self.token = next(self.stream, "")

    def take(self, token):
        if self.token != token:
            return False
        self.token = next(self.stream, "")
        return True

    def name(self):
        name = self.token
        require(NAME.fullmatch(name) and self.take(name))
        return name

    def value(self, depth=0, constant=False):
        require(depth < MAX_DEPTH)
        if self.take("$"):
            require(not constant)
            self.used.add(self.name())
        elif self.take("["):
            while not self.take("]"):
                self.value(depth + 1, constant)
        elif self.take("{"):
            fields = set()
            while not self.take("}"):
                key = self.name()
                require(key not in fields and self.take(":"))
                fields.add(key)
                self.value(depth + 1, constant)
        else:
            require(self.token and (NAME.fullmatch(self.token) or self.token[0] in '"-0123456789'))
            self.take(self.token)

    def arguments(self, constant=False):
        if self.take("("):
            seen = set()
            while True:
                name = self.name()
                require(name not in seen and self.take(":"))
                seen.add(name)
                self.value(constant=constant)
                if self.take(")"):
                    break

    def directives(self, constant=False):
        while self.take("@"):
            self.name()
            self.arguments(constant)

    def selections(self, depth=0):
        require(depth < MAX_DEPTH and self.take("{"))
        while True:
            if self.take("..."):
                inline = self.token in ("on", "@", "{")
                if self.take("on"):
                    self.name()
                elif not inline:
                    self.spreads.add(self.name())
                self.directives()
                if inline:
                    self.selections(depth + 1)
            else:
                self.name()
                if self.take(":"):
                    self.name()
                self.arguments()
                self.directives()
                if self.token == "{":
                    self.selections(depth + 1)
            if self.take("}"):
                return

    def variable_type(self, depth=0):
        require(depth < MAX_DEPTH)
        if self.take("["):
            kind = self.variable_type(depth + 1)
            require(self.take("]"))
        else:
            kind = self.name()
        return kind, self.take("!")

    def definitions(self):
        declared = {}
        if self.take("("):
            while True:
                require(self.take("$"))
                name = self.name()
                require(name not in declared and self.take(":"))
                kind = self.variable_type()
                default = self.take("=")
                if default:
                    self.value(constant=True)
                self.directives(constant=True)
                declared[name] = (kind, default)
                if self.take(")"):
                    break
        return declared

    def read(self, selected, variables):
        operations, fragments = {}, {}
        while self.token:
            require(len(operations) + len(fragments) < 128)
            self.used, self.spreads = set(), set()
            if self.take("fragment"):
                name = self.name()
                require(name != "on" and name not in fragments and self.take("on"))
                self.name()
                self.directives()
                self.selections()
                fragments[name] = (self.used, self.spreads)
            else:
                name, declared = None, {}
                if self.take("query"):
                    if NAME.fullmatch(self.token):
                        name = self.name()
                    declared = self.definitions()
                    self.directives()
                # A shorthand selection set is the only other permitted definition.
                require(name not in operations)
                self.selections()
                operations[name] = (declared, self.used, self.spreads)

        require(operations and (len(operations) == 1 or (selected and None not in operations)))
        if selected is None:
            selected = next(iter(operations))
        require(selected in operations)
        referenced = set()
        for declared, used, spreads in operations.values():
            seen = set()

            def visit(names, path):
                for name in names:
                    require(name in fragments and name not in path)
                    if name not in seen:
                        seen.add(name)
                        fields, nested = fragments[name]
                        used.update(fields)
                        visit(nested, path | {name})

            visit(spreads, set())
            referenced.update(seen)
            require(used == declared.keys())
        require(referenced == fragments.keys())
        declared = operations[selected][0]
        require(variables.keys() <= declared.keys())
        for name, (kind, default) in declared.items():
            if name in variables or not default:
                check_type(variables.get(name), kind)


def check_type(value, spec):
    kind, required = spec
    if value is None:
        require(not required)
    elif isinstance(kind, tuple):
        require(isinstance(value, list))
        for child in value:
            check_type(child, kind)
    elif kind in ("ID", "String"):
        require(isinstance(value, str) or (kind == "ID" and type(value) is int))
    elif kind == "Int":
        require(type(value) is int and -(2**31) <= value < 2**31)
    elif kind == "Float":
        require(type(value) in (int, float))
    elif kind == "Boolean":
        require(type(value) is bool)


def check_variables(value, depth=0):
    require(depth <= MAX_DEPTH)
    if isinstance(value, dict):
        for name, child in value.items():
            require(NAME.fullmatch(name) and permitted_name(name))
            check_variables(child, depth + 1)
    elif isinstance(value, list):
        for child in value:
            check_variables(child, depth + 1)
    elif isinstance(value, str):
        require(len(value) <= 65536)


def check_harness(payload):
    # Read the exact query literals without importing or running repository code.
    names = {"PROJECT_Q", "ISSUES_Q", "RELATIONS_Q"}
    tree = ast.parse(HARNESS.read_text(encoding="utf-8"))
    queries = {node.value.value for node in tree.body
               if isinstance(node, ast.Assign) and isinstance(node.targets[0], ast.Name)
               and node.targets[0].id in names and isinstance(node.value, ast.Constant)}
    require(len(queries) == len(names) and payload["query"] in queries)
    require(set(payload) == {"query", "variables"} and isinstance(payload["variables"], dict))
    values = payload["variables"]
    require(set(values) == {"id", "after"})
    for name, value in values.items():
        if name == "after" and value is None:
            continue
        require(isinstance(value, str) and value.strip() and len(value) <= 4096)


def encode_request(payload, harness):
    # Validate the exact bytes to be sent, including calls made via execute().
    raw = json.dumps(payload, ensure_ascii=False, allow_nan=False, separators=(",", ":")).encode()
    require(len(raw) <= MAX_REQUEST)
    obj = decode(raw)
    require(isinstance(obj, dict) and obj.keys() <= {"query", "variables", "operationName"})
    require(isinstance(obj.get("query"), str))
    values, operation = obj.get("variables"), obj.get("operationName")
    require(values is None or isinstance(values, dict))
    require(operation is None or isinstance(operation, str))
    check_variables(values)
    Document(obj["query"]).read(operation, values or {})
    if harness:
        check_harness(obj)
    return raw


@contextlib.contextmanager
def deadline():
    # Socket timeouts alone reset on each read. Include stdin, authentication and the whole body.
    start = time.monotonic()
    outer, interval = signal.getitimer(signal.ITIMER_REAL)
    budget = min(TIMEOUT, outer) if outer else TIMEOUT

    def expired(*_):
        raise ApiError("Linear request timed out.")

    previous = signal.signal(signal.SIGALRM, expired)
    try:
        signal.setitimer(signal.ITIMER_REAL, budget)
        yield start + budget
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)
        if outer:
            signal.setitimer(signal.ITIMER_REAL, max(.001, outer - (time.monotonic() - start)), interval)


def remaining(end):
    left = end - time.monotonic()
    if left <= 0:
        raise ApiError("Linear request timed out.")
    return left


def credential(end):
    try:
        proc = subprocess.run(
            ["/usr/bin/security", "find-generic-password", "-s", SERVICE, "-w"],
            env={"PATH": "/usr/bin:/bin"}, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, timeout=min(15, remaining(end)), check=False,
        )
    except (OSError, subprocess.SubprocessError):
        raise ApiError("Cannot read the dedicated Linear credential.") from None
    key = proc.stdout.rstrip(b"\n")
    if proc.returncode or not re.fullmatch(rb"[!-~]{1,4096}", key):
        raise ApiError("Configure the dedicated read-only Linear credential.")
    return key.decode("ascii")


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def validate_response(reply):
    def failed(obj):
        if isinstance(obj, list):
            return any(failed(child) for child in obj)
        if isinstance(obj, dict):
            return obj.get("success") is False or any(failed(child) for child in obj.values())
        return False

    if (not isinstance(reply, dict) or reply.get("errors") not in (None, [])
            or not isinstance(reply.get("data"), dict) or not reply["data"] or failed(reply["data"])):
        raise ApiError("Linear returned an incomplete or invalid response.")
    return {"data": reply["data"]}


def _execute(payload, harness, end):
    try:
        body = encode_request(payload, harness)
    except (ValueError, TypeError, RecursionError, SyntaxError, OSError):
        raise WriteRefused("Cannot validate the read-only request. Nothing was sent.") from None
    remaining(end)
    key = credential(end)
    try:
        request = urllib.request.Request(ENDPOINT, data=body, method="POST",
                                         headers={"Authorization": key, "Content-Type": "application/json"})
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())
        with opener.open(request, timeout=remaining(end)) as response:
            if getattr(response, "status", 200) != 200:
                raise ApiError("Linear did not return a complete HTTP response.")
            expected = getattr(response, "length", None)
            raw = response.read(MAX_RESPONSE + 1)
            if len(raw) > MAX_RESPONSE:
                raise ApiError("Linear response exceeded the size limit.")
            if expected is not None and len(raw) != expected:
                raise ApiError("Linear did not return a complete HTTP response.")
        reply = validate_response(decode(raw.decode("utf-8")))
        remaining(end)
        return reply
    except (OSError, ValueError, RecursionError, http.client.HTTPException):
        raise ApiError("Linear request or response failed.") from None


def execute(payload, *, harness=False):
    with deadline() as end:
        return _execute(payload, harness, end)


class Arguments(argparse.ArgumentParser):
    def error(self, message):
        # argparse otherwise repeats untrusted option values in diagnostics.
        raise WriteRefused("Invalid arguments. Nothing was sent.")


def read_payload(args):
    if args.check:
        require(args.account and args.organization and args.query is None and args.variables is None)
        return {"query": CHECK_QUERY}
    require(args.account is None and args.organization is None)
    if args.query is not None:
        require(not args.harness)
        require(len(args.query.encode()) + len((args.variables or "").encode()) <= MAX_REQUEST)
        payload = {"query": args.query}
        if args.variables is not None:
            payload["variables"] = decode(args.variables)
        return payload
    require(args.variables is None)
    raw = getattr(sys.stdin, "buffer", sys.stdin).read(MAX_REQUEST + 1)
    if isinstance(raw, str):
        raw = raw.encode()
    require(len(raw) <= MAX_REQUEST)
    return decode(raw.decode("utf-8"))


def main(argv=None):
    parser = Arguments(description=__doc__, allow_abbrev=False)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--harness", action="store_true", help="Allow only registered harness queries on stdin")
    mode.add_argument("--check", action="store_true", help="Verify the account and organization")
    for name in ("query", "variables", "account", "organization"):
        parser.add_argument("--" + name, action="append")
    try:
        args = parser.parse_args(argv)
        for name, values in vars(args).items():
            if isinstance(values, list):
                require(len(values) == 1)
                setattr(args, name, values[0])
        with deadline() as end:
            try:
                payload = read_payload(args)
            except (ValueError, RecursionError, OSError):
                raise WriteRefused("Invalid JSON request. Nothing was sent.") from None
            result = _execute(payload, args.harness, end)
            if args.check:
                data = result["data"]
                if (not isinstance(data.get("viewer"), dict) or not isinstance(data.get("organization"), dict)
                        or data["viewer"].get("email") != args.account
                        or data["organization"].get("id") != args.organization):
                    raise ApiError("The configured account or organization does not match.")
                result = {"verified": True}
            print(json.dumps(result, ensure_ascii=False, separators=(",", ":")))
            return 0
    except ApiError as exc:
        print(str(exc), file=sys.stderr)
        return 2 if isinstance(exc, WriteRefused) else 1
    except Exception:
        # Unexpected library exceptions can contain HTTP headers or credential fragments.
        print("Linear request failed.", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
