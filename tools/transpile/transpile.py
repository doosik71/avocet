#!/usr/bin/env python3
"""Translate pure, typed Python and Rust scalar functions to Avocet."""

import argparse
import ast
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
EXE = ".exe" if os.name == "nt" else ""
DEFAULT_AVOCET = ROOT / f"target/debug/avocet{EXE}"
DEFAULT_RUST_SOURCE = ROOT / f"target/debug/avocet-rust-source{EXE}"
I64_MIN = -(2**63)
I64_MAX = 2**63 - 1
RESERVED = set("""
    pub extern async fn let mut const struct enum trait impl use as return if else
    match for in while defer requires ensures invariant old test assert and or not
    true false none ffi await result main _
""".split())
PYTHON_OPERATORS = {
    ast.Add: "+", ast.Sub: "-", ast.Mult: "*", ast.Eq: "==", ast.NotEq: "!=",
    ast.Lt: "<", ast.LtE: "<=", ast.Gt: ">", ast.GtE: ">=",
    ast.And: "and", ast.Or: "or", ast.Not: "not", ast.USub: "-",
}


class ConversionError(ValueError):
    """The source falls outside the supported language subset."""


def unsupported(node, message):
    raise ConversionError(f"line {getattr(node, 'lineno', '?')}: {message}")


def python_type(node):
    if isinstance(node, ast.Name) and node.id in ("int", "bool"):
        return {"int": "i64", "bool": "bool"}[node.id]
    unsupported(node, "expected an int or bool annotation")


def operator(node, owner):
    op = PYTHON_OPERATORS.get(type(node))
    if op is None:
        unsupported(owner, f"unsupported operator {type(node).__name__}")
    return op


def conjunction(op, expressions):
    first, *rest = expressions
    for other in rest:
        first = ("binary", op, first, other)
    return first


def python_expression(node):
    match node:
        case ast.Constant(value=value) if type(value) in (bool, int):
            return ("literal", value)
        case ast.Name(id=name):
            return ("name", name)
        case ast.UnaryOp(op=ast.USub(), operand=ast.Constant(value=value)) if type(value) is int:
            return ("literal", -value)
        case ast.UnaryOp(op=op, operand=value):
            return ("unary", operator(op, node), python_expression(value))
        case ast.BinOp(left=left, op=op, right=right):
            return ("binary", operator(op, node), python_expression(left), python_expression(right))
        case ast.BoolOp(op=op, values=values):
            return conjunction(operator(op, node), [python_expression(value) for value in values])
        case ast.Compare(left=left, ops=ops, comparators=values):
            operands = [python_expression(value) for value in (left, *values)]
            return conjunction("and", [
                ("binary", operator(op, node), a, b)
                for op, a, b in zip(ops, operands, operands[1:])
            ])
        case ast.IfExp(test=cond, body=yes, orelse=no):
            return ("choose", python_expression(cond), python_expression(yes), python_expression(no))
        case _:
            unsupported(node, f"unsupported Python expression {type(node).__name__}")


def python_statement(node):
    match node:
        case ast.Return(value=value) if value is not None:
            return ("return", python_expression(value))
        case ast.Assert(test=cond, msg=None):
            return ("assert", python_expression(cond))
        case ast.Assign(targets=[ast.Name(id=name)], value=value):
            return ("let", name, None, python_expression(value))
        case ast.AnnAssign(target=ast.Name(id=name), annotation=ty, value=value) if value is not None:
            return ("let", name, python_type(ty), python_expression(value))
        case ast.If(test=cond, body=yes, orelse=no):
            return ("if", python_expression(cond), python_statements(yes), python_statements(no))
        case _:
            unsupported(node, f"unsupported Python statement {type(node).__name__}")


def python_statements(nodes):
    return [python_statement(node) for node in nodes]


def without_docstring(nodes):
    if nodes and isinstance(nodes[0], ast.Expr) and isinstance(nodes[0].value, ast.Constant):
        if isinstance(nodes[0].value.value, str):
            return nodes[1:]
    return nodes


def parse_python(source, filename):
    # compile checks restrictions that ast.parse alone leaves to the compiler.
    module = ast.parse(source, filename)
    compile(module, filename, "exec", dont_inherit=True)
    functions = []
    for node in without_docstring(module.body):
        if not isinstance(node, ast.FunctionDef) or node.decorator_list or getattr(node, "type_params", []):
            unsupported(node, "expected a plain scalar function")
        if node.name in ("int", "bool"):
            unsupported(node, "function name shadows a supported type annotation")
        args = node.args
        if args.vararg or args.kwarg or args.kwonlyargs or args.defaults:
            unsupported(node, "expected positional parameters without defaults")
        params = [(arg.arg, python_type(arg.annotation)) for arg in args.posonlyargs + args.args]
        functions.append((
            node.name, params, python_type(node.returns),
            python_statements(without_docstring(node.body)), not node.name.startswith("_"),
        ))
    return functions


def parse_rust(source, parser):
    proc = subprocess.run(
        [str(parser)], input=source, encoding="utf-8", capture_output=True, timeout=30,
    )
    if proc.returncode:
        raise ConversionError(proc.stderr.strip())
    return json.loads(proc.stdout)


def avocet_name(name):
    if not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", name):
        raise ConversionError(f"unsupported identifier {name!r}")
    # Always escape existing avo_ names too so the mapping stays injective.
    return f"avo_{name}" if name in RESERVED or name.startswith("avo_") else name


def expect(actual, expected):
    if actual != expected:
        raise ConversionError(f"expected {expected}, got {actual}")


def literal(value):
    if type(value) is bool:
        return ("true" if value else "false"), "bool"
    if not I64_MIN <= value <= I64_MAX:
        raise ConversionError("integer literal outside i64 range")
    return str(value), "i64"


def render_expression(expr, scope):
    match expr:
        case ("literal", value):
            return literal(value)
        case ("name", name):
            if name not in scope:
                raise ConversionError(f"unknown name or unsupported scope for {name!r}")
            return scope[name]
        case ("unary", op, operand):
            value, ty = render_expression(operand, scope)
            expect(ty, "bool" if op == "not" else "i64")
            return (f"(not {value})" if op == "not" else f"(-({value}))"), ty
        case ("binary", op, lhs, rhs):
            left, ty = render_expression(lhs, scope)
            right, right_type = render_expression(rhs, scope)
            expect(right_type, ty)
            if op in ("+", "-", "*", "<", "<=", ">", ">="):
                expect(ty, "i64")
            if op in ("and", "or"):
                expect(ty, "bool")
            return f"({left} {op} {right})", ("i64" if op in ("+", "-", "*") else "bool")
        case ("choose", cond, yes, no):
            condition = render_condition(cond, scope)
            first, ty = render_expression(yes, scope)
            second, other = render_expression(no, scope)
            expect(other, ty)
            return f"(if {condition} {{ {first} }} else {{ {second} }})", ty
        case _:
            raise ConversionError("unknown expression in scalar IR")


def render_condition(expr, scope):
    code, ty = render_expression(expr, scope)
    expect(ty, "bool")
    return code


def render_body(body, scope, returns, depth=1):
    lines = []
    indent = "    " * depth
    terminated = False
    scope = scope.copy()
    for statement in body:
        if terminated:
            raise ConversionError("unreachable statement")
        match statement:
            case ("let", name, annotation, expr):
                if name in scope:
                    raise ConversionError(f"reassignment or shadowing of {name!r}")
                value, ty = render_expression(expr, scope)
                if annotation is not None:
                    expect(ty, annotation)
                mapped = avocet_name(name)
                scope[name] = (mapped, ty)
                lines.append(f"{indent}let {mapped}: {ty} = {value}")
            case ("assert", cond):
                lines.append(f"{indent}assert {render_condition(cond, scope)}")
            case ("return", expr):
                value, ty = render_expression(expr, scope)
                expect(ty, returns)
                lines.append(f"{indent}return {value}")
                terminated = True
            case ("if", cond, yes, no):
                first, yes_returns = render_body(yes, scope, returns, depth + 1)
                second, no_returns = render_body(no, scope, returns, depth + 1)
                lines.extend([f"{indent}if {render_condition(cond, scope)} {{", *first])
                if second:
                    lines.extend([f"{indent}}} else {{", *second])
                lines.append(f"{indent}}}")
                terminated = yes_returns and no_returns
            case _:
                raise ConversionError("unknown statement in scalar IR")
    return lines, terminated


def has_return(body):
    return any(stmt[0] == "return" or (
        stmt[0] == "if" and (has_return(stmt[2]) or has_return(stmt[3]))
    ) for stmt in body)


def render_function(name, params, returns, body, public):
    scope = {param: (avocet_name(param), ty) for param, ty in params}
    if len(scope) != len(params):
        raise ConversionError("duplicate parameter")
    parameters = ", ".join(f"{mapped}: {ty}" for mapped, ty in scope.values())
    visibility = "pub " if public else ""
    lines = [f"{visibility}fn {avocet_name(name)}({parameters}) -> {returns}"]
    start = 0
    while start < len(body) and body[start][0] == "assert":
        lines.append(f"    requires {render_condition(body[start][1], scope)}")
        start += 1
    end = len(body) - 1
    if end >= start and body[end][0] == "return" and body[end][1][0] == "name":
        # A trailing assertion about the returned binding holds at every exit
        # only when no earlier branch can return.
        while end > start and body[end - 1][0] == "assert":
            end -= 1
        if end < len(body) - 1 and not has_return(body[start:end]):
            result_scope = {**scope, body[-1][1][1]: ("result", returns)}
            try:
                postconditions = [render_condition(stmt[1], result_scope) for stmt in body[end:-1]]
            except ConversionError:
                # An assertion can mention body-local state, which contracts cannot see.
                postconditions = []
            if postconditions:
                lines.extend(f"    ensures {cond}" for cond in postconditions)
                body = [*body[:end], body[-1]]
    statements, terminated = render_body(body[start:], scope, returns)
    if not terminated:
        raise ConversionError("a function must return a value on every path")
    if len(lines) == 1:
        lines[0] += " {"
    else:
        lines.append("{")
    return "\n".join([*lines, *statements, "}"])


def convert(source, suffix, rust_source=DEFAULT_RUST_SOURCE, filename="<source>"):
    if suffix == ".py":
        functions = parse_python(source, filename)
    elif suffix == ".rs":
        functions = parse_rust(source, rust_source)
    else:
        raise ConversionError("expected a .py or .rs source file")
    if not functions:
        raise ConversionError("expected at least one function")
    seen = set()
    output = []
    for name, *function in functions:
        if name in seen:
            raise ConversionError(f"duplicate function {name!r}")
        seen.add(name)
        try:
            output.append(render_function(name, *function))
        except ConversionError as error:
            raise ConversionError(f"{name}: {error}") from error
    return "\n\n".join(output) + "\n"


def format_files(avocet, files):
    proc = subprocess.run(
        [str(avocet), "fmt", *map(str, files)], encoding="utf-8", capture_output=True, timeout=60,
    )
    if proc.returncode:
        raise ConversionError(f"avocet fmt failed: {(proc.stderr or proc.stdout).strip()}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("-o", "--output", type=Path, help="write to this file instead of stdout")
    parser.add_argument("--avocet", type=Path, default=DEFAULT_AVOCET)
    parser.add_argument("--rust-source", type=Path, default=DEFAULT_RUST_SOURCE)
    args = parser.parse_args()
    if args.source.suffix not in (".py", ".rs"):
        parser.error("expected a .py or .rs source file")
    if args.output and args.output.resolve() == args.source.resolve():
        parser.error("output must differ from the source file")
    try:
        source = args.source.read_text(encoding="utf-8")
        result = convert(source, args.source.suffix, args.rust_source.resolve(), str(args.source))
        with tempfile.TemporaryDirectory(prefix="avocet-transpile-") as work:
            generated = Path(work) / "converted.avo"
            generated.write_text(result, encoding="utf-8", newline="\n")
            format_files(args.avocet.resolve(), [generated])
            result = generated.read_text(encoding="utf-8")
        if args.output:
            args.output.write_text(result, encoding="utf-8", newline="\n")
        else:
            print(result, end="")
    except (OSError, ValueError, SyntaxError, subprocess.SubprocessError) as error:
        parser.exit(1, f"{args.source}: {error}\n")


if __name__ == "__main__":
    main()
