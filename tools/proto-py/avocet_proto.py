#!/usr/bin/env python3
"""Avocet Phase 0 Reference Prototype (Python 3.10+, standard library only).

Validates Avocet's core syntax, static MVS aliasing (E2041) & immutability (E2042)
analysis, runtime contract checks (requires/old/ensures -> E3012/E3013), inline
tests (assert -> E3099), and RFC-0002 AI-JSON v1.0 diagnostics.

Usage:
    python3 tools/proto-py/avocet_proto.py                     # run 3 built-in live demos
    python3 tools/proto-py/avocet_proto.py check <file.avo>    # static check -> AI-JSON
    python3 tools/proto-py/avocet_proto.py test <file.avo>     # static + runtime -> AI-JSON
"""

from __future__ import annotations

import copy
import dataclasses
import json
import sys
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any


# ---------------------------------------------------------------------------
# 1. Span & RFC-0002 AI-JSON v1.0 Diagnostic Reporter
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Span:
    file: str
    line: int
    col_start: int
    col_end: int
    snippet: str = ""


@dataclass
class TextEdit:
    file: str
    line_start: int
    col_start: int
    line_end: int
    col_end: int
    replacement: str

    def to_dict(self) -> dict[str, Any]:
        return dataclasses.asdict(self)


@dataclass
class Patch:
    patch_id: str
    title: str
    strategy: str
    confidence: float
    safe_auto_apply: bool
    hint: str | None = None
    edits: list[TextEdit] = field(default_factory=list)

    def to_dict(self) -> dict[str, Any]:
        d: dict[str, Any] = {
            "patch_id": self.patch_id,
            "title": self.title,
            "strategy": self.strategy,
            "confidence": self.confidence,
            "safe_auto_apply": self.safe_auto_apply,
        }
        if self.hint is not None:
            d["hint"] = self.hint
        if self.edits:
            d["edits"] = [e.to_dict() for e in self.edits]
        return d


@dataclass
class ContextSymbol:
    name: str
    signature: str
    contracts: list[str] = field(default_factory=list)

    def to_dict(self) -> dict[str, Any]:
        d: dict[str, Any] = {"name": self.name, "signature": self.signature}
        if self.contracts:
            d["contracts"] = self.contracts
        return d


@dataclass
class Diagnostic:
    code: str
    category: str
    message: str
    spans: list[dict[str, Any]]
    severity: str = "error"
    context_symbols: list[ContextSymbol] = field(default_factory=list)
    patches: list[Patch] = field(default_factory=list)


class AvocetError(Exception):
    def __init__(self, diagnostic: Diagnostic) -> None:
        super().__init__(diagnostic.message)
        self.diagnostic = diagnostic


def make_span_dict(span: Span, role: str, label: str, include_snippet: bool = True) -> dict[str, Any]:
    d: dict[str, Any] = {
        "role": role,
        "file": span.file,
        "line": span.line,
        "col_start": span.col_start,
        "col_end": span.col_end,
    }
    if include_snippet:
        d["snippet"] = span.snippet.strip()
    if label:
        d["label"] = label
    return d


def format_ai_json(diagnostics: list[Diagnostic]) -> dict[str, Any]:
    errors = sum(1 for d in diagnostics if d.severity == "error")
    warnings = sum(1 for d in diagnostics if d.severity == "warning")
    auto_fixable = sum(1 for d in diagnostics if any(p.edits for p in d.patches))
    rendered = []
    for idx, d in enumerate(diagnostics, start=1):
        entry: dict[str, Any] = {
            "id": f"diag_{idx:02d}",
            "code": d.code,
            "severity": d.severity,
            "category": d.category,
            "message": d.message,
            "spans": d.spans,
        }
        if d.context_symbols:
            entry["context_symbols"] = [s.to_dict() for s in d.context_symbols]
        if d.patches:
            entry["patches"] = [p.to_dict() for p in d.patches]
        rendered.append(entry)
    return {
        "schema_version": "1.0",
        "status": "error" if errors > 0 else "ok",
        "summary": {
            "errors": errors,
            "warnings": warnings,
            "auto_fixable": auto_fixable,
        },
        "diagnostics": rendered,
    }


# ---------------------------------------------------------------------------
# 2. Lexer
# ---------------------------------------------------------------------------

KEYWORDS = {
    "pub",
    "fn",
    "let",
    "mut",
    "const",
    "return",
    "requires",
    "ensures",
    "test",
    "assert",
    "if",
    "else",
    "while",
    "and",
    "or",
    "not",
    "old",
    "true",
    "false",
}


@dataclass(frozen=True)
class Token:
    kind: str
    value: str
    span: Span
    leading_newline: bool


def lex(file: str, source: str) -> tuple[list[Token], list[Diagnostic]]:
    lines = source.splitlines()
    tokens: list[Token] = []
    diags: list[Diagnostic] = []
    i = 0
    line = 1
    col = 1
    saw_newline = False
    n = len(source)

    def line_text(ln: int) -> str:
        return lines[ln - 1] if 1 <= ln <= len(lines) else ""

    while i < n:
        ch = source[i]
        if ch == "\n":
            saw_newline = True
            i += 1
            line += 1
            col = 1
            continue
        if ch in " \t\r":
            i += 1
            col += 1
            continue
        if source.startswith("//", i):
            while i < n and source[i] != "\n":
                i += 1
                col += 1
            continue

        start_col = col
        ln_txt = line_text(line)

        if ch == ";":
            sp = Span(file, line, start_col, start_col + 1, ln_txt)
            diags.append(
                Diagnostic(
                    code="E1010",
                    category="forbidden_syntax",
                    message="Semicolons are forbidden in Avocet; statements are separated by newlines.",
                    spans=[make_span_dict(sp, "primary", "remove forbidden ';'")],
                    patches=[
                        Patch(
                            "p1",
                            "Remove forbidden semicolon ';'",
                            "remove_token",
                            0.99,
                            True,
                            edits=[TextEdit(file, line, start_col, line, start_col + 1, "")],
                        )
                    ],
                )
            )
            i += 1
            col += 1
            continue

        if source.startswith("::", i):
            sp = Span(file, line, start_col, start_col + 2, ln_txt)
            diags.append(
                Diagnostic(
                    code="E1011",
                    category="forbidden_syntax",
                    message="Path separator '::' is forbidden in Avocet; use '.' instead.",
                    spans=[make_span_dict(sp, "primary", "replace '::' with '.'")],
                    patches=[
                        Patch(
                            "p1",
                            "Replace '::' with '.'",
                            "replace_token",
                            0.99,
                            True,
                            edits=[TextEdit(file, line, start_col, line, start_col + 2, ".")],
                        )
                    ],
                )
            )
            tokens.append(Token(".", ".", sp, saw_newline))
            saw_newline = False
            i += 2
            col += 2
            continue

        if source.startswith("&&", i) or source.startswith("||", i):
            op = source[i : i + 2]
            rep = "and" if op == "&&" else "or"
            sp = Span(file, line, start_col, start_col + 2, ln_txt)
            diags.append(
                Diagnostic(
                    code="E1012",
                    category="forbidden_syntax",
                    message=f"Logical operator '{op}' is forbidden in Avocet; use '{rep}' instead.",
                    spans=[make_span_dict(sp, "primary", f"replace '{op}' with '{rep}'")],
                    patches=[
                        Patch(
                            "p1",
                            f"Replace '{op}' with '{rep}'",
                            "replace_token",
                            0.99,
                            True,
                            edits=[TextEdit(file, line, start_col, line, start_col + 2, rep)],
                        )
                    ],
                )
            )
            tokens.append(Token(rep, rep, sp, saw_newline))
            saw_newline = False
            i += 2
            col += 2
            continue

        if ch == "!" and not source.startswith("!=", i):
            replacement = "not" if source[i + 1 : i + 2].isspace() else "not "
            sp = Span(file, line, start_col, start_col + 1, ln_txt)
            diags.append(
                Diagnostic(
                    code="E1012",
                    category="forbidden_syntax",
                    message="Logical negation '!' is forbidden in Avocet; use 'not' instead.",
                    spans=[make_span_dict(sp, "primary", f"replace '!' with '{replacement}'")],
                    patches=[
                        Patch(
                            "p1",
                            f"Replace '!' with '{replacement}'",
                            "replace_token",
                            0.99,
                            True,
                            edits=[TextEdit(file, line, start_col, line, start_col + 1, replacement)],
                        )
                    ],
                )
            )
            tokens.append(Token("not", "not", sp, saw_newline))
            saw_newline = False
            i += 1
            col += 1
            continue

        if ch == '"' :
            j = i + 1
            buf: list[str] = []
            while j < n and source[j] not in ('"', "\n"):
                if source[j] == "\\" and j + 1 < n:
                    esc = source[j + 1]
                    buf.append({"n": "\n", "t": "\t", '"': '"', "\\": "\\"}.get(esc, esc))
                    j += 2
                else:
                    buf.append(source[j])
                    j += 1
            if j < n and source[j] == '"':
                j += 1
            length = j - i
            sp = Span(file, line, start_col, start_col + length, ln_txt)
            tokens.append(Token("STRING", "".join(buf), sp, saw_newline))
            saw_newline = False
            i = j
            col += length
            continue

        if ch.isdigit():
            j = i
            is_float = False
            while j < n and (source[j].isdigit() or source[j] == "_"):
                j += 1
            if j + 1 < n and source[j] == "." and source[j + 1].isdigit():
                is_float = True
                j += 1
                while j < n and (source[j].isdigit() or source[j] == "_"):
                    j += 1
            raw = source[i:j]
            sp = Span(file, line, start_col, start_col + len(raw), ln_txt)
            tokens.append(Token("FLOAT" if is_float else "INT", raw, sp, saw_newline))
            saw_newline = False
            i = j
            col += len(raw)
            continue

        if ch.isalpha() or ch == "_":
            j = i
            while j < n and (source[j].isalnum() or source[j] == "_"):
                j += 1
            word = source[i:j]
            sp = Span(file, line, start_col, start_col + len(word), ln_txt)
            if word in ("null", "nil", "None"):
                diags.append(
                    Diagnostic(
                        code="E1013",
                        category="forbidden_syntax",
                        message=f"'{word}' is forbidden in Avocet; use lowercase 'none' for empty optional values.",
                        spans=[make_span_dict(sp, "primary", f"replace '{word}' with 'none'")],
                        patches=[
                            Patch(
                                "p1",
                                f"Replace '{word}' with 'none'",
                                "replace_token",
                                0.99,
                                True,
                                edits=[TextEdit(file, line, start_col, line, sp.col_end, "none")],
                            )
                        ],
                    )
                )
            kind = word if word in KEYWORDS else "IDENT"
            tokens.append(Token(kind, word, sp, saw_newline))
            saw_newline = False
            i = j
            col += len(word)
            continue

        two = source[i : i + 2]
        if two in ("->", "+=", "-=", "*=", "/=", "==", "!=", "<=", ">="):
            sp = Span(file, line, start_col, start_col + 2, ln_txt)
            tokens.append(Token(two, two, sp, saw_newline))
            saw_newline = False
            i += 2
            col += 2
            continue

        if ch in "(){}[],:.=<>+-*/%?":
            sp = Span(file, line, start_col, start_col + 1, ln_txt)
            tokens.append(Token(ch, ch, sp, saw_newline))
            saw_newline = False
            i += 1
            col += 1
            continue

        sp = Span(file, line, start_col, start_col + 1, ln_txt)
        diags.append(
            Diagnostic(
                code="E1001",
                category="lexical_error",
                message=f"Unexpected character '{ch}'.",
                spans=[make_span_dict(sp, "primary", f"unexpected character '{ch}'")],
            )
        )
        i += 1
        col += 1

    eof_span = Span(file, line, col, col, line_text(line))
    tokens.append(Token("EOF", "", eof_span, saw_newline))
    return tokens, diags


# ---------------------------------------------------------------------------
# 3. AST Definitions
# ---------------------------------------------------------------------------


@dataclass
class Param:
    name: str
    is_mut: bool
    ty: str
    span: Span


@dataclass
class ContractClause:
    kind: str  # "requires" | "ensures"
    expr: Any
    raw_text: str
    span: Span


@dataclass
class FnDecl:
    is_pub: bool
    name: str
    params: list[Param]
    return_type: str | None
    contracts: list[ContractClause]
    body: list[Any]
    span: Span

    def signature(self) -> str:
        prefix = "pub fn " if self.is_pub else "fn "
        p_str = ", ".join(
            f"{p.name}: {'mut ' if p.is_mut else ''}{p.ty}" for p in self.params
        )
        ret = f" -> {self.return_type}" if self.return_type else ""
        return f"{prefix}{self.name}({p_str}){ret}"

    def context_symbol(self) -> ContextSymbol:
        return ContextSymbol(
            name=self.name,
            signature=self.signature(),
            contracts=[c.raw_text for c in self.contracts],
        )


@dataclass
class TestDecl:
    name: str
    body: list[Any]
    span: Span


@dataclass
class LetStmt:
    is_mut: bool
    name: str
    name_span: Span
    value: Any
    span: Span


@dataclass
class AssignStmt:
    target: str
    op: str
    value: Any
    span: Span


@dataclass
class ReturnStmt:
    value: Any | None
    span: Span


@dataclass
class AssertStmt:
    condition: Any
    span: Span


@dataclass
class IfStmt:
    condition: Any
    then_body: list[Any]
    else_body: list[Any] | None
    span: Span


@dataclass
class ExprStmt:
    expr: Any
    span: Span


@dataclass
class BinOp:
    op: str
    left: Any
    right: Any
    span: Span


@dataclass
class UnaryOp:
    op: str
    operand: Any
    span: Span


@dataclass
class CallExpr:
    callee: str
    args: list[Any]
    span: Span


@dataclass
class OldExpr:
    inner: Any
    span: Span


@dataclass
class VarExpr:
    name: str
    span: Span


@dataclass
class Literal:
    value: Any
    span: Span


# ---------------------------------------------------------------------------
# 4. Recursive Descent Parser
# ---------------------------------------------------------------------------


class Parser:
    def __init__(self, tokens: list[Token], file: str) -> None:
        self.tokens = tokens
        self.file = file
        self.pos = 0

    def cur(self) -> Token:
        return self.tokens[self.pos]

    def bump(self) -> Token:
        tok = self.tokens[self.pos]
        if tok.kind != "EOF":
            self.pos += 1
        return tok

    def eat(self, kind: str) -> Token | None:
        if self.cur().kind == kind:
            return self.bump()
        return None

    def expect(self, kind: str) -> Token:
        tok = self.cur()
        if tok.kind == kind:
            return self.bump()
        raise AvocetError(
            Diagnostic(
                code="E1020",
                category="syntax_error",
                message=f"Expected '{kind}', found '{tok.value or tok.kind}'.",
                spans=[make_span_dict(tok.span, "primary", f"expected '{kind}'")],
            )
        )

    def parse_program(self) -> tuple[list[FnDecl], list[TestDecl]]:
        fns: list[FnDecl] = []
        tests: list[TestDecl] = []
        while self.cur().kind != "EOF":
            if self.cur().kind == "test":
                tests.append(self.parse_test())
            else:
                fns.append(self.parse_fn())
        return fns, tests

    def parse_fn(self) -> FnDecl:
        start = self.cur().span
        is_pub = self.eat("pub") is not None
        self.expect("fn")
        name_tok = self.expect("IDENT")
        self.expect("(")
        params: list[Param] = []
        while self.cur().kind not in (")", "EOF"):
            p_name = self.expect("IDENT")
            self.expect(":")
            is_mut = self.eat("mut") is not None
            p_ty = self.expect("IDENT")
            params.append(Param(p_name.value, is_mut, p_ty.value, p_name.span))
            if self.eat(",") is None:
                break
        self.expect(")")
        ret_ty = None
        if self.eat("->") is not None:
            ret_ty = self.expect("IDENT").value
        contracts: list[ContractClause] = []
        while self.cur().kind in ("requires", "ensures"):
            kw = self.bump()
            expr = self.parse_expr()
            raw = kw.span.snippet.strip()
            contracts.append(ContractClause(kw.kind, expr, raw, kw.span))
        body = self.parse_block()
        return FnDecl(is_pub, name_tok.value, params, ret_ty, contracts, body, start)

    def parse_test(self) -> TestDecl:
        kw = self.expect("test")
        name_tok = self.expect("STRING")
        body = self.parse_block()
        return TestDecl(name_tok.value, body, kw.span)

    def parse_block(self) -> list[Any]:
        self.expect("{")
        stmts: list[Any] = []
        while self.cur().kind not in ("}", "EOF"):
            stmts.append(self.parse_stmt())
        self.expect("}")
        return stmts

    def parse_stmt(self) -> Any:
        kind = self.cur().kind
        if kind == "let":
            kw = self.bump()
            is_mut = self.eat("mut") is not None
            name_tok = self.expect("IDENT")
            if self.eat(":") is not None:
                self.expect("IDENT")
            self.expect("=")
            val = self.parse_expr()
            return LetStmt(is_mut, name_tok.value, name_tok.span, val, kw.span)
        if kind == "return":
            kw = self.bump()
            if self.cur().leading_newline or self.cur().kind in ("}", "EOF"):
                return ReturnStmt(None, kw.span)
            return ReturnStmt(self.parse_expr(), kw.span)
        if kind == "assert":
            kw = self.bump()
            cond = self.parse_expr()
            if self.eat(",") is not None:
                self.parse_expr()
            return AssertStmt(cond, kw.span)
        if kind == "if":
            kw = self.bump()
            cond = self.parse_expr()
            then_body = self.parse_block()
            else_body = None
            if self.eat("else") is not None:
                else_body = [self.parse_stmt()] if self.cur().kind == "if" else self.parse_block()
            return IfStmt(cond, then_body, else_body, kw.span)

        expr = self.parse_expr()
        if not self.cur().leading_newline and self.cur().kind in ("=", "+=", "-=", "*=", "/="):
            op = self.bump().kind
            val = self.parse_expr()
            if not isinstance(expr, VarExpr):
                raise AvocetError(
                    Diagnostic(
                        code="E1029",
                        category="syntax_error",
                        message="Invalid assignment target.",
                        spans=[make_span_dict(expr.span, "primary", "expected variable name")],
                    )
                )
            return AssignStmt(expr.name, op, val, expr.span)
        return ExprStmt(expr, expr.span)

    def parse_expr(self) -> Any:
        return self.parse_or()

    def parse_or(self) -> Any:
        node = self.parse_and()
        while self.cur().kind == "or":
            op = self.bump().kind
            rhs = self.parse_and()
            node = BinOp(op, node, rhs, node.span)
        return node

    def parse_and(self) -> Any:
        node = self.parse_eq()
        while self.cur().kind == "and":
            op = self.bump().kind
            rhs = self.parse_eq()
            node = BinOp(op, node, rhs, node.span)
        return node

    def parse_eq(self) -> Any:
        node = self.parse_cmp()
        while self.cur().kind in ("==", "!="):
            op = self.bump().kind
            rhs = self.parse_cmp()
            node = BinOp(op, node, rhs, node.span)
        return node

    def parse_cmp(self) -> Any:
        node = self.parse_add()
        while self.cur().kind in ("<", "<=", ">", ">="):
            op = self.bump().kind
            rhs = self.parse_add()
            node = BinOp(op, node, rhs, node.span)
        return node

    def parse_add(self) -> Any:
        node = self.parse_mul()
        while self.cur().kind in ("+", "-") and not (
            self.cur().kind == "-" and self.cur().leading_newline
        ):
            op = self.bump().kind
            rhs = self.parse_mul()
            node = BinOp(op, node, rhs, node.span)
        return node

    def parse_mul(self) -> Any:
        node = self.parse_unary()
        while self.cur().kind in ("*", "/", "%"):
            op = self.bump().kind
            rhs = self.parse_unary()
            node = BinOp(op, node, rhs, node.span)
        return node

    def parse_unary(self) -> Any:
        if self.cur().kind in ("-", "not"):
            tok = self.bump()
            return UnaryOp(tok.kind, self.parse_unary(), tok.span)
        return self.parse_primary()

    def parse_primary(self) -> Any:
        tok = self.cur()
        if tok.kind == "INT":
            self.bump()
            return Literal(int(tok.value.replace("_", "")), tok.span)
        if tok.kind == "FLOAT":
            self.bump()
            return Literal(float(tok.value.replace("_", "")), tok.span)
        if tok.kind == "STRING":
            self.bump()
            return Literal(tok.value, tok.span)
        if tok.kind in ("true", "false"):
            self.bump()
            return Literal(tok.kind == "true", tok.span)
        if tok.kind == "old":
            kw = self.bump()
            self.expect("(")
            inner = self.parse_expr()
            self.expect(")")
            return OldExpr(inner, kw.span)
        if tok.kind == "(":
            self.bump()
            inner = self.parse_expr()
            self.expect(")")
            return inner
        if tok.kind == "IDENT":
            self.bump()
            if self.cur().kind == "(" and not self.cur().leading_newline:
                self.bump()
                args: list[Any] = []
                while self.cur().kind not in (")", "EOF"):
                    args.append(self.parse_expr())
                    if self.eat(",") is None:
                        break
                end_tok = self.expect(")")
                call_span = Span(
                    tok.span.file,
                    tok.span.line,
                    tok.span.col_start,
                    end_tok.span.col_end,
                    tok.span.snippet,
                )
                return CallExpr(tok.value, args, call_span)
            return VarExpr(tok.value, tok.span)
        raise AvocetError(
            Diagnostic(
                code="E1023",
                category="syntax_error",
                message=f"Expected expression, found '{tok.value or tok.kind}'.",
                spans=[make_span_dict(tok.span, "primary", "expected expression")],
            )
        )


# ---------------------------------------------------------------------------
# 5. Static Analyzer (MVS E2041 Aliasing & E2042 Immutability)
# ---------------------------------------------------------------------------


def analyze_mvs(fns: list[FnDecl], tests: list[TestDecl]) -> list[Diagnostic]:
    fn_map = {f.name: f for f in fns}
    diags: list[Diagnostic] = []

    def check_block(stmts: list[Any], env: dict[str, tuple[bool, Span]]) -> None:
        local_env = dict(env)
        for st in stmts:
            if isinstance(st, LetStmt):
                check_expr(st.value, local_env)
                local_env[st.name] = (st.is_mut, st.name_span)
            elif isinstance(st, AssignStmt):
                check_expr(st.value, local_env)
                info = local_env.get(st.target)
                if info is not None and not info[0]:
                    is_mut_span = info[1]
                    diags.append(
                        Diagnostic(
                            code="E2042",
                            category="immutability_violation",
                            message=f"Cannot mutate immutable variable '{st.target}'; declare it with 'mut' to allow modification.",
                            spans=[
                                make_span_dict(st.span, "primary", f"cannot assign to immutable variable '{st.target}'"),
                                make_span_dict(is_mut_span, "secondary", f"'{st.target}' is declared immutable here", False),
                            ],
                            patches=[
                                Patch(
                                    "p1",
                                    f"Make local binding '{st.target}' mutable ('let mut {st.target}')",
                                    "add_mut_modifier",
                                    0.94,
                                    True,
                                    edits=[
                                        TextEdit(
                                            is_mut_span.file,
                                            is_mut_span.line,
                                            is_mut_span.col_start,
                                            is_mut_span.line,
                                            is_mut_span.col_start,
                                            "mut ",
                                        )
                                    ],
                                )
                            ],
                        )
                    )
            elif isinstance(st, ReturnStmt) and st.value is not None:
                check_expr(st.value, local_env)
            elif isinstance(st, AssertStmt):
                check_expr(st.condition, local_env)
            elif isinstance(st, IfStmt):
                check_expr(st.condition, local_env)
                check_block(st.then_body, local_env)
                if st.else_body:
                    check_block(st.else_body, local_env)
            elif isinstance(st, ExprStmt):
                check_expr(st.expr, local_env)

    def check_expr(expr: Any, env: dict[str, tuple[bool, Span]]) -> None:
        if isinstance(expr, BinOp):
            check_expr(expr.left, env)
            check_expr(expr.right, env)
        elif isinstance(expr, UnaryOp):
            check_expr(expr.operand, env)
        elif isinstance(expr, CallExpr):
            for arg in expr.args:
                check_expr(arg, env)
            callee = fn_map.get(expr.callee)
            if callee is None:
                return
            seen_mut: dict[str, Span] = {}
            for param, arg in zip(callee.params, expr.args):
                if not param.is_mut:
                    continue
                if isinstance(arg, VarExpr):
                    info = env.get(arg.name)
                    if info is not None and not info[0]:
                        decl_sp = info[1]
                        diags.append(
                            Diagnostic(
                                code="E2042",
                                category="immutability_violation",
                                message=f"Cannot mutate immutable variable '{arg.name}'; declare it with 'mut' to allow modification.",
                                spans=[
                                    make_span_dict(arg.span, "primary", f"cannot pass immutable variable '{arg.name}' to 'mut' parameter"),
                                    make_span_dict(decl_sp, "secondary", f"'{arg.name}' is declared immutable here", False),
                                ],
                                context_symbols=[callee.context_symbol()],
                                patches=[
                                    Patch(
                                        "p1",
                                        f"Make local binding '{arg.name}' mutable ('let mut {arg.name}')",
                                        "add_mut_modifier",
                                        0.94,
                                        True,
                                        edits=[
                                            TextEdit(
                                                decl_sp.file,
                                                decl_sp.line,
                                                decl_sp.col_start,
                                                decl_sp.line,
                                                decl_sp.col_start,
                                                "mut ",
                                            )
                                        ],
                                    )
                                ],
                            )
                        )
                    if arg.name in seen_mut:
                        first_sp = seen_mut[arg.name]
                        diags.append(
                            Diagnostic(
                                code="E2041",
                                category="aliasing_violation",
                                message=f"Variable '{arg.name}' is passed as 'mut' more than once in the same call.",
                                spans=[
                                    make_span_dict(arg.span, "primary", f"second mutable access to '{arg.name}'"),
                                    make_span_dict(first_sp, "conflict", f"first mutable access to '{arg.name}' occurs here", False),
                                ],
                                context_symbols=[callee.context_symbol()],
                                patches=[
                                    Patch(
                                        "p1",
                                        "Use a distinct target variable or add a self-aliasing guard",
                                        "semantic_review",
                                        0.45,
                                        False,
                                        hint=f"Passing '{arg.name}' to multiple 'mut' parameters in the same call is likely a logic bug.",
                                    ),
                                    Patch(
                                        "p2",
                                        "Split the second argument into an independent copy with '.clone()'",
                                        "clone_value",
                                        0.85,
                                        False,
                                        edits=[
                                            TextEdit(
                                                arg.span.file,
                                                arg.span.line,
                                                arg.span.col_start,
                                                arg.span.line,
                                                arg.span.col_end,
                                                f"{arg.name}.clone()",
                                            )
                                        ],
                                    ),
                                ],
                            )
                        )
                    else:
                        seen_mut[arg.name] = arg.span

    for f in fns:
        env = {p.name: (p.is_mut, p.span) for p in f.params}
        check_block(f.body, env)
    for t in tests:
        check_block(t.body, {})
    return diags


# ---------------------------------------------------------------------------
# 6. Runtime Interpreter (MVS Cells + requires/old/ensures/assert)
# ---------------------------------------------------------------------------


@dataclass
class Cell:
    value: Any


class ReturnSignal(Exception):
    def __init__(self, value: Any) -> None:
        self.value = value


def run_tests(fns: list[FnDecl], tests: list[TestDecl]) -> list[Diagnostic]:
    fn_map = {f.name: f for f in fns}
    diags: list[Diagnostic] = []

    def eval_expr(
        expr: Any,
        env: dict[str, Cell],
        old_env: dict[str, Cell] | None = None,
        result_val: Any = None,
    ) -> Any:
        if isinstance(expr, Literal):
            return expr.value
        if isinstance(expr, VarExpr):
            if expr.name == "result" and result_val is not None:
                return result_val
            return copy.deepcopy(env[expr.name].value)
        if isinstance(expr, OldExpr):
            assert old_env is not None
            return eval_expr(expr.inner, old_env)
        if isinstance(expr, UnaryOp):
            v = eval_expr(expr.operand, env, old_env, result_val)
            return -v if expr.op == "-" else (not v)
        if isinstance(expr, BinOp):
            if expr.op == "and":
                return bool(eval_expr(expr.left, env, old_env, result_val)) and bool(
                    eval_expr(expr.right, env, old_env, result_val)
                )
            if expr.op == "or":
                return bool(eval_expr(expr.left, env, old_env, result_val)) or bool(
                    eval_expr(expr.right, env, old_env, result_val)
                )
            l = eval_expr(expr.left, env, old_env, result_val)
            r = eval_expr(expr.right, env, old_env, result_val)
            return {
                "+": lambda a, b: a + b,
                "-": lambda a, b: a - b,
                "*": lambda a, b: a * b,
                "/": lambda a, b: int(a / b) if isinstance(a, int) and isinstance(b, int) else a / b,
                "%": lambda a, b: a % b,
                "==": lambda a, b: a == b,
                "!=": lambda a, b: a != b,
                "<": lambda a, b: a < b,
                "<=": lambda a, b: a <= b,
                ">": lambda a, b: a > b,
                ">=": lambda a, b: a >= b,
            }[expr.op](l, r)
        if isinstance(expr, CallExpr):
            if expr.callee in ("f64", "f32"):
                return float(eval_expr(expr.args[0], env, old_env, result_val))
            if expr.callee in ("i64", "i32", "u64", "u32"):
                return int(eval_expr(expr.args[0], env, old_env, result_val))
            callee = fn_map[expr.callee]
            call_env: dict[str, Cell] = {}
            for param, arg in zip(callee.params, expr.args):
                if param.is_mut and isinstance(arg, VarExpr):
                    call_env[param.name] = env[arg.name]
                else:
                    call_env[param.name] = Cell(copy.deepcopy(eval_expr(arg, env, old_env, result_val)))

            # Check `requires`
            for c in callee.contracts:
                if c.kind == "requires" and not eval_expr(c.expr, call_env):
                    cond_str = c.raw_text.removeprefix("requires").strip()
                    indent = " " * (len(expr.span.snippet) - len(expr.span.snippet.lstrip()))
                    raise AvocetError(
                        Diagnostic(
                            code="E3012",
                            category="contract_unmet",
                            message=f"Precondition '{cond_str}' failed for call to '{callee.name}'.",
                            spans=[
                                make_span_dict(expr.span, "primary", f"call to '{callee.name}' violated '{c.raw_text}'"),
                                make_span_dict(c.span, "secondary", "precondition defined here", False),
                            ],
                            context_symbols=[callee.context_symbol()],
                            patches=[
                                Patch(
                                    "p1",
                                    f"Guard call to '{callee.name}' so '{cond_str}' holds",
                                    "insert_guard",
                                    0.92,
                                    True,
                                    edits=[
                                        TextEdit(
                                            expr.span.file,
                                            expr.span.line,
                                            1,
                                            expr.span.line,
                                            1,
                                            f"{indent}assert {cond_str}\n",
                                        )
                                    ],
                                )
                            ],
                        )
                    )

            # Snapshot `old(...)` state before body executes
            snapshot = {k: Cell(copy.deepcopy(v.value)) for k, v in call_env.items()}
            ret_val = None
            try:
                exec_block(callee.body, call_env, callee.name)
            except ReturnSignal as sig:
                ret_val = sig.value

            # Check `ensures`
            for c in callee.contracts:
                if c.kind == "ensures" and not eval_expr(c.expr, call_env, snapshot, ret_val):
                    cond_str = c.raw_text.removeprefix("ensures").strip()
                    raise AvocetError(
                        Diagnostic(
                            code="E3013",
                            category="postcondition_failed",
                            message=f"Postcondition '{cond_str}' failed upon returning from '{callee.name}'.",
                            spans=[
                                make_span_dict(c.span, "primary", f"postcondition '{cond_str}' evaluated to false"),
                                make_span_dict(callee.span, "secondary", f"in function '{callee.name}'", False),
                            ],
                            context_symbols=[callee.context_symbol()],
                        )
                    )
            return ret_val
        raise RuntimeError(f"Unsupported expr: {expr!r}")

    def exec_block(stmts: list[Any], env: dict[str, Cell], scope_name: str) -> None:
        for st in stmts:
            if isinstance(st, LetStmt):
                env[st.name] = Cell(eval_expr(st.value, env))
            elif isinstance(st, AssignStmt):
                rhs = eval_expr(st.value, env)
                cur = env[st.target].value
                if st.op == "=":
                    env[st.target].value = rhs
                elif st.op == "+=":
                    env[st.target].value = cur + rhs
                elif st.op == "-=":
                    env[st.target].value = cur - rhs
                elif st.op == "*=":
                    env[st.target].value = cur * rhs
                elif st.op == "/=":
                    env[st.target].value = int(cur / rhs) if isinstance(cur, int) else cur / rhs
            elif isinstance(st, ReturnStmt):
                val = eval_expr(st.value, env) if st.value is not None else None
                raise ReturnSignal(val)
            elif isinstance(st, AssertStmt):
                if not eval_expr(st.condition, env):
                    raise AvocetError(
                        Diagnostic(
                            code="E3099",
                            category="assertion_failed",
                            message=f"Assertion failed in test \"{scope_name}\".",
                            spans=[make_span_dict(st.span, "primary", "assertion evaluated to false")],
                        )
                    )
            elif isinstance(st, IfStmt):
                if eval_expr(st.condition, env):
                    exec_block(st.then_body, env, scope_name)
                elif st.else_body:
                    exec_block(st.else_body, env, scope_name)
            elif isinstance(st, ExprStmt):
                eval_expr(st.expr, env)

    for t in tests:
        try:
            exec_block(t.body, {}, t.name)
        except AvocetError as err:
            diags.append(err.diagnostic)
    return diags


def run_source(file: str, source: str, execute_tests: bool = True) -> dict[str, Any]:
    tokens, diags = lex(file, source)
    if diags:
        return format_ai_json(diags)
    try:
        fns, tests = Parser(tokens, file).parse_program()
    except AvocetError as err:
        return format_ai_json([err.diagnostic])
    mvs_diags = analyze_mvs(fns, tests)
    if mvs_diags:
        return format_ai_json(mvs_diags)
    if execute_tests:
        rt_diags = run_tests(fns, tests)
        return format_ai_json(rt_diags)
    return format_ai_json([])


# ---------------------------------------------------------------------------
# 7. Built-in 3 Live Verification Demos
# ---------------------------------------------------------------------------

DEMO_1_BANK_OK = """\
pub fn withdraw(balance: mut i64, amount: i64) -> i64
    requires amount > 0
    requires balance >= amount
    ensures  balance == old(balance) - amount
    ensures  result == balance
{
    balance -= amount
    return balance
}

test "withdraw updates balance" {
    let mut b = 1000
    assert withdraw(b, 400) == 600
    assert b == 600
}
"""

DEMO_2_BANK_ALIAS = """\
pub fn transfer(from: mut i64, to: mut i64, amount: i64) -> i64
    requires amount > 0
    requires from >= amount
    ensures  from == old(from) - amount
    ensures  to == old(to) + amount
{
    from -= amount
    to += amount
    return to
}

test "aliasing call" {
    let mut acc = 1000
    let _res = transfer(acc, acc, 300)
}
"""

DEMO_3_BANK_CONTRACT = """\
pub fn withdraw(balance: mut i64, amount: i64) -> i64
    requires amount > 0
    requires balance >= amount
    ensures  balance == old(balance) - amount
{
    balance -= amount
    return balance
}

test "negative amount contract test" {
    let mut b = 500
    let _r = withdraw(b, -100)
}
"""


def main(argv: list[str]) -> int:
    if len(argv) >= 3 and argv[1] in ("check", "test"):
        mode = argv[1]
        file_path = argv[2]
        src = Path(file_path).read_text(encoding="utf-8")
        report = run_source(file_path.replace("\\", "/"), src, execute_tests=(mode == "test"))
        print(json.dumps(report, indent=2, ensure_ascii=False))
        return 0 if report["status"] == "ok" else 1

    demos = [
        ("Demo 1: bank_ok.avo", "bank_ok.avo", DEMO_1_BANK_OK, "ok", None),
        ("Demo 2: bank_alias.avo", "bank_alias.avo", DEMO_2_BANK_ALIAS, "error", "E2041"),
        ("Demo 3: bank_contract.avo", "bank_contract.avo", DEMO_3_BANK_CONTRACT, "error", "E3012"),
    ]
    for title, name, src, expected_status, expected_code in demos:
        report = run_source(name, src, execute_tests=True)
        print(f"=== {title} ===")
        print(json.dumps(report, indent=2, ensure_ascii=False))
        assert report["status"] == expected_status, f"{title}: expected {expected_status}"
        if expected_code is not None:
            assert report["diagnostics"][0]["code"] == expected_code
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
