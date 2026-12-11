"""The 100 benchmark tasks, with oracle implementations and held-back tests."""

from dataclasses import dataclass
from textwrap import dedent


@dataclass(frozen=True)
class Case:
    id: str
    domain: str
    requirement: str
    source: str
    reference: str
    example: str
    tests: str
    fixture: str


CASES = []


def add(domain, name, requirement, signature, body, good, bad, checks, *,
        prelude="", contracts="", fixture=""):
    # The last component of the signature is the return type.
    params, returns = signature.rsplit(" -> ", 1)
    declaration = f"fn {name}({params}) -> {returns}"
    if contracts:
        declaration += "\n" + "\n".join(f"    {clause}" for clause in contracts.splitlines()) + "\n"
    else:
        declaration += " "
    code = f"{declaration}{{\n{dedent(body).strip()}\n}}\n"
    reference = (dedent(prelude).strip() + "\n\n" if prelude else "") + code
    if reference.count(good) != 1 or good == bad:
        raise ValueError(f"{name}: invalid fault injection {good!r}")
    source = reference.replace(good, bad, 1)
    tests = "\n".join(f"    assert {check}" for check in checks)
    example = checks[-1] if len(checks) > 1 else ""
    CASES.append(Case(name, domain, requirement, source, reference, example, tests, dedent(fixture).strip()))


def cli(*args, **kwargs):
    add("CLI", *args, **kwargs)


cli("port_arg", "Parse a trimmed port number; use 8080 when parsing fails.",
    "raw: str -> i64", "return raw.trim().parse_int() ?? 8080",
    " ?? 8080", "", ('port_arg(" 9090 ") == 9090', 'port_arg("bad") == 8080'))
cli("is_verbose", "Recognize the exact flags -v and --verbose.",
    "arg: str -> bool", 'return arg == "-v" or arg == "--verbose"',
    " or ", " || ", ('is_verbose("-v")', 'is_verbose("--verbose")', 'not is_verbose("-vv")'))
cli("exit_for", "Map ok to 0, usage to 2, and all other statuses to 1.",
    "status: str -> i64", '''return match status {
        "ok" => 0
        "usage" => 2
        _ => 1
    }''', '"usage" => 2', '"usage" => 0',
    ('exit_for("ok") == 0', 'exit_for("usage") == 2', 'exit_for("io") == 1'))
cli("count_flags", "Count argv entries starting with a double dash.",
    "args: [str] -> i64", '''let mut total = 0
    for arg in args {
        if arg.starts_with("--") {
            total += 1
        }
    }
    return total''', "let mut total", "let total",
    ('count_flags(["run", "--dry-run", "-v", "--all"]) == 2', 'count_flags([]) == 0'))
cli("job_limit", "Clamp the requested number of jobs to the inclusive range 1..64.",
    "n: i64 -> i64", 'if n < 1 { return 1 }\nif n > 64 { return 64 }\nreturn n',
    "return 64", "return 65", ('job_limit(0) == 1', 'job_limit(16) == 16', 'job_limit(99) == 64'),
    contracts="ensures result >= 1 and result <= 64")
cli("log_label", 'Trim and lowercase a log level, using "info" when empty.',
    "raw: str -> str", 'let level = raw.trim().to_lower()\nreturn if level.len == 0 { "info" } else { level }',
    ".to_lower()", ".lower()", ('log_label(" WARN ") == "warn"', 'log_label("  ") == "info"'))
cli("output_path", "Join a directory and a file with std.path.join.",
    "folder: str, name: str -> str", "return std.path.join(folder, name)",
    "std.path.join", "std::path::join", ('output_path("logs", "build.txt") == "logs/build.txt"',
                                        'output_path("tmp/out", "run.log") == "tmp/out/run.log"'))
cli("stem_arg", "Return the file stem, or an empty string if it is unavailable.",
    "path: str -> str", 'return std.path.stem(path) ?? ""',
    ' ?? ""', "", ('stem_arg("report.txt") == "report"', 'stem_arg("a/b/c.tar.gz") == "c.tar"'))
cli("enabled_switch", "Return true for trimmed on or true; the spellings are case-sensitive.",
    "raw: str -> bool", 'let mode = raw.trim()\nreturn mode == "on" or mode == "true"',
    "let mode = raw.trim()", "let mode = raw.trim();",
    ('enabled_switch(" on ")', 'enabled_switch("true")', 'not enabled_switch("ON")'))
cli("fraction_done", "Return the fraction of work completed, or 0.0 if total is zero.",
    "done: i64, total: i64 -> f64", 'if total == 0 { return 0.0 }\nreturn f64(done) / f64(total)',
    "f64(done) / f64(total)", "done / total",
    ('fraction_done(1, 4) == 0.25', 'fraction_done(5, 0) == 0.0'))
cli("comma_list", "Format a list with comma-space separators and no trailing separator.",
    "xs: [str] -> str", 'return xs.join(", ")',
    'xs.join(", ")', '", ".join(xs)',
    ('comma_list(["a", "b", "c"]) == "a, b, c"', 'comma_list([]) == ""'))
cli("choose_color", "Choose 'always' for forced color, 'never' otherwise.",
    "force: bool -> str", 'return if force { "always" } else { "never" }',
    'force { "always" }', 'not force { "always" }',
    ('choose_color(true) == "always"', 'choose_color(false) == "never"'))
cli("selected_name", "Return the configured name when present, or the default name.",
    "name: str?, fallback: str -> str", "return name ?? fallback",
    "name ?? fallback", "name", ('selected_name(Some("x"), "y") == "x"', 'selected_name(none, "y") == "y"'))
cli("tag_suffix", "Recognize a filename with the exact .avo suffix.",
    "name: str -> bool", 'return name.ends_with(".avo")',
    ".ends_with(", ".starts_with(", ('tag_suffix("src/main.avo")', 'not tag_suffix("main.avo.bak")'))
cli("dedup_arg", "Append a new command argument unless it is already present.",
    "prior: [str], arg: str -> [str]", '''let mut out = prior
    if not out.contains(arg) {
        out.push(arg)
    }
    return out''', "not out.contains", "!out.contains",
    ('dedup_arg(["a", "b"], "b").len == 2', 'dedup_arg(["a"], "b")[1] == "b"'))
cli("parse_timeout", "Return a timeout option; reject missing and nonpositive values.",
    "raw: str -> i64?", "let timeout = raw.parse_int()?\nif timeout <= 0 { return none }\nreturn Some(timeout)",
    "return none", "return null", ('parse_timeout("20") == Some(20)', 'parse_timeout("0") == none',
                                   'parse_timeout("no") == none'))
cli("format_banner", "Construct 'tool v' followed by the supplied version number.",
    "version: i64 -> str", 'return "tool v{version}"',
    '"tool v{version}"', '"tool {version}"', ('format_banner(3) == "tool v3"', 'format_banner(12) == "tool v12"'))
cli("before_dash", "Return the first positional before a -- separator, or none if absent.",
    "argv: [str] -> str?", '''for arg in argv {
        if arg == "--" { return none }
        if not arg.starts_with("-") { return Some(arg) }
    }
    return none''', 'if arg == "--"', 'if arg != "--"',
    ('before_dash(["-v", "build"]) == Some("build")', 'before_dash(["--", "build"]) == none'))
cli("byte_count", "Return the UTF-8 byte count of the message, including multibyte characters.",
    "msg: str -> i64", "return msg.len",
    "msg.len", "msg.length()", ('byte_count("abc") == 3', 'byte_count("é") == 2'))
cli("doubled_jobs", "Double a nonnegative requested job count locally without changing the caller.",
    "jobs: i64 -> i64", "let mut count = jobs\ncount *= 2\nreturn count",
    "let mut count = jobs\ncount *= 2", "jobs *= 2\nlet count = jobs",
    ('doubled_jobs(9) == 18', 'doubled_jobs(0) == 0'))


def web(*args, **kwargs):
    add("Web API", *args, **kwargs)


web("health_status", "Return 200 for GET /health, 405 for other methods on /health, else 404.",
    "method: str, path: str -> i64", 'if path != "/health" { return 404 }\nreturn if method == "GET" { 200 } else { 405 }',
    "path !=", "path ==", ('health_status("GET", "/health") == 200',
                            'health_status("POST", "/health") == 405', 'health_status("GET", "/x") == 404'))
web("is_success", "Recognize exactly 2xx HTTP success codes.",
    "status: i64 -> bool", "return status >= 200 and status < 300",
    " and ", " && ", ('is_success(200)', 'is_success(299)', 'not is_success(300)'))
web("needs_retry", "Retry HTTP 429 or any 5xx response.",
    "status: i64 -> bool", "return status == 429 or (status >= 500 and status < 600)",
    "status < 600", "status <= 600", ('needs_retry(429)', 'needs_retry(503)', 'not needs_retry(600)'))
web("json_count", "Read a JSON integer request body; use -1 for invalid input.",
    "body: str -> i64", "return std.json.decode<i64>(body) ?? -1",
    " ?? -1", "", ('json_count("12") == 12', 'json_count("true") == -1'))
web("json_ack", "JSON-encode the acknowledgement boolean.",
    "ok: bool -> str", "return std.json.encode(ok)",
    "std.json.encode", "std::json::encode", ('json_ack(true) == "true"', 'json_ack(false) == "false"'))
web("query_prefix", "Return the request target path before the first question mark.",
    "target: str -> str", 'return target.split("?")[0]',
    'split("?")[0]', 'split("?")[1]', ('query_prefix("/orders?a=2") == "/orders"',
                                         'query_prefix("/health") == "/health"'))
web("page_size", "Use page size 25 when absent, clipping the supplied size to 1..100.",
    "size: i64? -> i64", "let n = size ?? 25\nif n < 1 { return 1 }\nif n > 100 { return 100 }\nreturn n",
    "size ?? 25", "size", ('page_size(none) == 25', 'page_size(Some(0)) == 1', 'page_size(Some(250)) == 100'),
    contracts="ensures result >= 1 and result <= 100")
web("auth_scheme", 'Recognize a nonempty credential prefixed exactly by "Bearer ".',
    "header: str -> bool", 'return header.starts_with("Bearer ") and header.len > 7',
    "header.len > 7", "header.len >= 7",
    ('auth_scheme("Bearer abc")', 'not auth_scheme("Bearer ")', 'not auth_scheme("Basic abc")'))
web("payload_status", "Return 413 when payload length exceeds the limit in bytes, otherwise 200.",
    "payload: str, limit: i64 -> i64", "return if payload.len > limit { 413 } else { 200 }",
    "payload.len > limit", "payload.length() > limit", ('payload_status("é", 1) == 413',
                                                         'payload_status("abc", 3) == 200'))
web("method_idempotent", "Treat GET, PUT and DELETE as idempotent for this client.",
    "method: str -> bool", 'return method == "GET" or method == "PUT" or method == "DELETE"',
    'or method == "DELETE"', 'and method == "DELETE"',
    ('method_idempotent("GET")', 'method_idempotent("PUT")', 'method_idempotent("DELETE")',
     'not method_idempotent("PATCH")'))
web("decode_enabled", "Decode a JSON boolean and propagate the decoder's original error.",
    "raw: str -> Result<bool, std.json.JsonError>", "let ok: bool = std.json.decode<bool>(raw)?\nreturn Ok(ok)",
    "decode<bool>(raw)?", "decode<bool>(raw)", ('(decode_enabled("true") ?? false)',
     'match decode_enabled("no") { Ok(_) => false\n Err(_) => true }'))
web("json_item_name", "Decode a JSON item record and return its name, using an empty string on failure.",
    "raw: str -> str", 'let item = std.json.decode<Item>(raw) ?? return ""\nreturn item.name',
    "return item.name", "return item.id",
    ('json_item_name("{{\\"id\\":7,\\"name\\":\\"pen\\"}}") == "pen"', 'json_item_name("broken") == ""'),
    prelude="struct Item {\n    id: i64\n    name: str\n}")
web("header_list", "Join the given media types with a comma and one space.",
    "types: [str] -> str", 'return types.join(", ")',
    'join(", ")', 'join(";")', ('header_list(["text/plain", "application/json"]) == "text/plain, application/json"',
                                 'header_list([]) == ""'))
web("api_version", "Match either /v1 exactly or a path under /v1/.",
    "path: str -> bool", 'return path == "/v1" or path.starts_with("/v1/")',
    'starts_with("/v1/")', 'starts_with("/v1")',
    ('api_version("/v1")', 'api_version("/v1/items")', 'not api_version("/v12")'))
web("redirect_status", "Choose 308 for a permanent redirect and 307 for a temporary redirect.",
    "permanent: bool -> i64", "return if permanent { 308 } else { 307 }",
    "308 } else { 307", "307 } else { 308", ('redirect_status(true) == 308', 'redirect_status(false) == 307'))
web("response_pair", "Return a JSON-encoded integer array with count followed by page.",
    "count: i64, page: i64 -> str", "return std.json.encode([count, page])",
    "[count, page]", "[page, count]", ('response_pair(9, 2) == "[9,2]"', 'response_pair(0, 1) == "[0,1]"'))
web("etag_match", "Match the exact ETag or a wildcard request tag.",
    "current: str, tag: str -> bool", 'return tag == "*" or current == tag',
    " or ", " and ", ('etag_match("abc", "*")', 'etag_match("abc", "abc")', 'not etag_match("abc", "xyz")'))
web("remaining_budget", "Subtract request cost without exposing a mutable parameter or returning negatives.",
    "budget: i64, cost: i64 -> i64", "let mut left = budget\nleft -= cost\nreturn if left > 0 { left } else { 0 }",
    "let mut left", "let left", ('remaining_budget(10, 3) == 7', 'remaining_budget(2, 3) == 0'))
web("http_error_label", "Map 400 to bad request, 404 to missing, and other codes to error.",
    "code: i64 -> str", '''return match code {
        400 => "bad request"
        404 => "missing"
        _ => "error"
    }''', '404 => "missing"', '404 => "bad request"',
    ('http_error_label(400) == "bad request"', 'http_error_label(404) == "missing"',
     'http_error_label(500) == "error"'))
web("body_format", "Accept application/json even when parameters follow a semicolon.",
    "kind: str -> bool", 'return kind.split(";")[0].trim() == "application/json"',
    "].trim()", "]", ('body_format("application/json ; charset=utf-8")',
                       'body_format("application/json")', 'not body_format("text/plain")'))


def graph(*args, **kwargs):
    add("Graph", *args, **kwargs)


graph("degree", "Count the outgoing edges in an adjacency row.",
      "edges: [i64] -> i64", "return edges.len",
      "edges.len", "edges.length()", ("degree([3, 5]) == 2", "degree([]) == 0"))
graph("has_edge", "Test whether destination occurs in the outgoing adjacency row.",
      "edges: [i64], destination: i64 -> bool", "return edges.contains(destination)",
      "edges.contains", "edges.includes", ("has_edge([4, 7], 7)", "not has_edge([], 7)"))
graph("add_neighbor", "Add the neighbor once while preserving order.",
      "edges: [i64], neighbor: i64 -> [i64]", '''let mut row = edges
      if not row.contains(neighbor) {
          row.push(neighbor)
      }
      return row''', "not row.contains", "row.contains",
      ("add_neighbor([3, 5], 5).len == 2", "add_neighbor([3], 5)[1] == 5"))
graph("remove_neighbor", "Drop every edge whose destination is the requested neighbor.",
      "edges: [i64], neighbor: i64 -> [i64]", "return edges.filter(|edge| edge != neighbor)",
      "edge != neighbor", "edge == neighbor",
      ("remove_neighbor([2, 3, 2], 2)[0] == 3", "remove_neighbor([2, 3, 2], 2).len == 1"))
graph("total_weight", "Sum edge weights, with zero for an empty list.",
      "weights: [i64] -> i64", '''let mut sum = 0
      for value in weights {
          sum += value
      }
      return sum''', "sum += value", "sum -= value",
      ("total_weight([2, -1, 5]) == 6", "total_weight([]) == 0"))
graph("first_neighbor", "Return the first neighbor or none for an empty row.",
      "edges: [i64] -> i64?", "if edges.len == 0 { return none }\nreturn Some(edges[0])",
      "return none", "return null",
      ("first_neighbor([17, 4]) == Some(17)", "first_neighbor([]) == none"))
graph("self_loop", "Return whether a node has a self-loop.",
      "node: i64, edges: [i64] -> bool", "return edges.contains(node)",
      "return edges.contains(node)", "return not edges.contains(node)",
      ("self_loop(4, [2, 4])", "not self_loop(4, [2, 7])"))
graph("in_degree", "Count incoming edges from every row, including multiple edges in one row.",
      "rows: [[i64]], target: i64 -> i64", '''let mut count = 0
      for row in rows {
          for node in row {
              if node == target { count += 1 }
          }
      }
      return count''', "let mut count", "let count",
      ("in_degree([[3, 3], [2, 3], []], 3) == 3", "in_degree([[], [1]], 0) == 0"))
graph("common_neighbors", "Return neighbors from the first row that are also in the second row.",
      "left: [i64], right: [i64] -> [i64]", "return left.filter(|node| right.contains(node))",
      "right.contains", "left.contains",
      ("common_neighbors([5, 1, 7], [7, 2])[0] == 7", "common_neighbors([2], [1]).len == 0"))
graph("edge_index", "Return the zero-based position of the first matching destination, else -1.",
      "row: [i64], needle: i64 -> i64", '''let mut i = 0
      while i < row.len {
          if row[i] == needle { return i }
          i += 1
      }
      return -1''', "i < row.len", "i + 1 < row.len",
      ("edge_index([5, 3, 5], 5) == 0", "edge_index([5, 3], 3) == 1", "edge_index([5, 3], 9) == -1"),
      contracts="ensures result >= -1 and result < row.len")
graph("neighbor_ids", "Count pool handles that still refer to a live vertex.",
      "pool: Pool<i64>, ids: [Id<i64>] -> i64", '''let mut live = 0
      for id in ids {
          if pool.contains(id) { live += 1 }
      }
      return live''', "pool.contains(id)", "pool.has(id)",
      ("pool_case()",), fixture='''fn pool_case() -> bool {
          let mut pool = Pool.new<i64>()
          let a = pool.insert(5)
          let b = pool.insert(8)
          pool.remove(a)
          return neighbor_ids(pool, [a, b]) == 1 and neighbor_ids(pool, []) == 0
      }''')
graph("valid_node", "Validate that a node index is greater than or equal to zero and below graph size.",
      "node: i64, size: i64 -> bool", "return node >= 0 and node < size",
      "node >= 0", "node > 0", ("valid_node(0, 3)", "not valid_node(-1, 3)", "not valid_node(3, 3)"))
graph("transpose_pair", "Reverse the directed edge by swapping its source and destination.",
      "edge: (i64, i64) -> (i64, i64)", "return (edge.1, edge.0)",
      "edge.1, edge.0", "edge.0, edge.1",
      ("transpose_pair((1, 9)).0 == 9", "transpose_pair((1, 9)).1 == 1"))
graph("is_sink", "A vertex is a sink exactly when its outgoing row is empty.",
      "row: [i64] -> bool", "return row.is_empty()",
      "row.is_empty()", "row.empty()", ("is_sink([])", "not is_sink([8])"))
graph("link_cost", "Choose explicit cost when present; otherwise use the default cost.",
      "weight: i64?, default_cost: i64 -> i64", "return weight ?? default_cost",
      "weight ?? default_cost", "weight",
      ("link_cost(Some(0), 7) == 0", "link_cost(none, 7) == 7"))
graph("cheapest_weight", "Return the minimum weight, or none when the row is empty.",
      "weights: [i64] -> i64?", '''if weights.len == 0 { return none }
      let mut best = weights[0]
      for weight in weights {
          if weight < best { best = weight }
      }
      return Some(best)''', "weight < best", "weight > best",
      ("cheapest_weight([4, -2, 6]) == Some(-2)", "cheapest_weight([]) == none"))
graph("parent_depth", "Follow a terminating parent-index chain ending at -1 and return its edge count.",
      "parents: [i64], start: i64 -> i64", '''let mut node = start
      let mut depth = 0
      while parents[node] >= 0 {
          node = parents[node]
          depth += 1
      }
      return depth''', "let mut node", "let node",
      ("parent_depth([-1, 0, 1], 2) == 2", "parent_depth([-1, 0], 0) == 0"))
graph("reachable_two", "Return true if target is reachable in one or two directed hops.",
      "rows: [[i64]], start: i64, target: i64 -> bool", '''let edges = rows[start]
      if edges.contains(target) { return true }
      for node in edges {
          if rows[node].contains(target) { return true }
      }
      return false''', "rows[node].contains(target)", "rows[node].contains(start)",
      ("reachable_two([[1], [2], []], 0, 2)", "not reachable_two([[1], [], [0]], 0, 2)"))
graph("walk_cost", "Return new cumulative cost as base plus the supplied edge weight.",
      "base: i64, weight: i64 -> i64", "let mut next = base\nnext += weight\nreturn next",
      "let mut next = base\nnext += weight", "base += weight\nlet next = base",
      ("walk_cost(9, 4) == 13", "walk_cost(3, -5) == -2"))
graph("undirected_match", "Test equality of two undirected edges in either endpoint order.",
      "a: (i64, i64), b: (i64, i64) -> bool", "return (a.0 == b.0 and a.1 == b.1) or (a.0 == b.1 and a.1 == b.0)",
      ") or (", ") && (",
      ("undirected_match((1, 2), (1, 2))", "undirected_match((1, 2), (2, 1))",
       "not undirected_match((1, 2), (1, 3))"))


def ffi(*args, **kwargs):
    add("C FFI", *args, **kwargs, prelude='use c "avocet_demo_bench.h" as c')


ffi("c_length", "Return the C strlen byte count as u64.",
    "s: str -> u64", "return ffi { c.strlen(s.as_c_str()) }",
    "s.as_c_str()", "s", ('c_length("hello") == 5', 'c_length("é") == 2'))
ffi("c_empty", "Return true when the C string has zero bytes.",
    "s: str -> bool", "return ffi { c.strlen(s.as_c_str()) } == 0",
    "== 0", "!= 0", ('c_empty("")', 'not c_empty("a")'))
ffi("c_same", "Use strcmp zero as C string equality.",
    "a: str, b: str -> bool", "return ffi { c.strcmp(a.as_c_str(), b.as_c_str()) } == 0",
    "== 0", "> 0", ('c_same("a", "a")', 'not c_same("z", "a")'))
ffi("c_order", "Check whether the first string sorts before the second in C byte order.",
    "a: str, b: str -> bool", "return ffi { c.strcmp(a.as_c_str(), b.as_c_str()) } < 0",
    "< 0", "> 0", ('c_order("abc", "abd")', 'not c_order("abd", "abc")'))
ffi("c_prefix", "Use strncmp to compare the first n bytes of two strings.",
    "a: str, b: str, n: u64 -> bool", "return ffi { c.strncmp(a.as_c_str(), b.as_c_str(), n) } == 0",
    "b.as_c_str()", "a.as_c_str()", ('c_prefix("apple", "apply", 4)', 'not c_prefix("apple", "apply", 5)'))
ffi("c_prefix_count", "Return the strncmp ordering for exactly the requested count.",
    "a: str, b: str, n: u64 -> i32", "return ffi { c.strncmp(a.as_c_str(), b.as_c_str(), n) }",
    ", n)", ", 0)", ('c_prefix_count("ab", "az", 1) == 0', 'c_prefix_count("ab", "az", 2) < 0'))
ffi("c_abs32", "Call the C int abs function.",
    "x: i32 -> i32", "return ffi { c.abs(x) }",
    "c.abs(x)", "c.abs(i64(x))", ("c_abs32(-25) == 25", "c_abs32(0) == 0"))
ffi("c_abs64", "Return the absolute value using the Linux C long abs function.",
    "x: i64 -> i64", "return ffi { c.labs(x) }",
    "c.labs(x)", "c.abs(x)", ("c_abs64(-4000000000) == 4000000000", "c_abs64(0) == 0"))
ffi("c_read_int", "Parse a C integer string with the C atoi function.",
    "s: str -> i32", "return ffi { c.atoi(s.as_c_str()) }",
    "c.atoi", "c::atoi", ('c_read_int(" -25") == -25', 'c_read_int("bad") == 0'))
ffi("c_read_long", "Parse a Linux C long integer string with atol.",
    "s: str -> i64", "return ffi { c.atol(s.as_c_str()) }",
    "c.atol", "c.atoi", ('c_read_long("4000000000") == 4000000000', 'c_read_long("-11") == -11'))
ffi("c_parse_twice", "Parse a small C integer and double it in Avocet.",
    "s: str -> i32", "let n = ffi { c.atoi(s.as_c_str()) }\nreturn n * 2",
    "n * 2", "n + 2", ('c_parse_twice("12") == 24', 'c_parse_twice("-3") == -6'))
ffi("c_bounded_len", "Return whether C strlen fits within the inclusive byte limit.",
    "s: str, max_bytes: u64 -> bool", "return ffi { c.strlen(s.as_c_str()) } <= max_bytes",
    "<= max_bytes", "< max_bytes", ('c_bounded_len("123", 3)', 'not c_bounded_len("é", 1)'))
ffi("c_env_value", "Get an owned environment value, or the supplied fallback when missing.",
    "name: str, fallback: str -> str", '''let raw = ffi { c.getenv(name.as_c_str()) } ?? return fallback
    return ffi.c_str_view(raw).to_owned()''',
    ".to_owned()", "", ('c_env_value("AVOCET_BACKEND", "missing") == "cpu"',
                        'c_env_value("WEEK68_UNSET", "missing") == "missing"'))
ffi("c_has_env", "Tell whether getenv returns a non-null pointer.",
    "name: str -> bool", "let raw = ffi { c.getenv(name.as_c_str()) }\nreturn raw != none",
    "raw != none", "raw == none", ('c_has_env("AVOCET_BACKEND")', 'not c_has_env("WEEK68_UNSET")'))
ffi("c_env_size", "Return C strlen of the environment value, or 0 when absent.",
    "name: str -> u64", '''let raw = ffi { c.getenv(name.as_c_str()) } ?? return 0
    return ffi { c.strlen(raw) }''',
    "?? return 0", "?? return 1", ('c_env_size("AVOCET_BACKEND") == 3', 'c_env_size("WEEK68_UNSET") == 0'))
ffi("c_allocated", "Allocate and free a scratch buffer, returning true for successful allocation.",
    "n: u64 -> bool", '''let raw = ffi { c.malloc(n) } ?? return false
    defer ffi { c.free(raw) }
    return not ffi.is_null(raw)''',
    "return not ffi.is_null", "return ffi.is_null", ("c_allocated(8)", "c_allocated(256)"))
ffi("c_signed_order", "Use strcmp to detect a strictly greater C string.",
    "a: str, b: str -> bool", "let order = ffi { c.strcmp(a.as_c_str(), b.as_c_str()) }\nreturn order > 0",
    "order > 0", "order >= 0", ('c_signed_order("z", "b")', 'not c_signed_order("a", "a")'))
ffi("c_sum_lengths", "Return the sum of the two byte lengths emitted by C strlen.",
    "a: str, b: str -> u64", "return ffi { c.strlen(a.as_c_str()) } + ffi { c.strlen(b.as_c_str()) }",
    " + ffi", " - ffi", ('c_sum_lengths("one", "é") == 5', 'c_sum_lengths("", "a") == 1'))
ffi("c_is_digit_value", "Use atoi and check that the result is a single decimal digit from 0 to 9.",
    "s: str -> bool", "let value = ffi { c.atoi(s.as_c_str()) }\nreturn value >= 0 and value <= 9",
    " and ", " && ", ('c_is_digit_value("9")', 'not c_is_digit_value("-1")', 'not c_is_digit_value("12")'))
ffi("c_bytes_after_prefix", "Return bytes after a known prefix length using C strlen.",
    "s: str, prefix: u64 -> u64", "return ffi { c.strlen(s.as_c_str()) } - prefix",
    " - prefix", " + prefix", ('c_bytes_after_prefix("abc", 1) == 2', 'c_bytes_after_prefix("é", 2) == 0'))


def gpu(*args, **kwargs):
    add("GPU parallel", *args, **kwargs)


gpu("saxpy", "Compute a*x+y pointwise for equally sized f32 vectors with std.par.zip_map.",
    "xs: [f32], ys: [f32], a: f32 -> [f32]", "return std.par.zip_map(xs, ys, |x, y| a * x + y)",
    " + y", " - y", ("saxpy([2.0], [3.0], 4.0)[0] == 11.0", "saxpy([], [], 2.0).len == 0"),
    contracts="requires xs.len == ys.len\nensures result.len == xs.len")
gpu("relu", "Replace negative elements with zero and preserve positive elements.",
    "xs: [f32] -> [f32]", "return std.par.map(xs, |x| if x > 0.0 { x } else { 0.0 })",
    "x > 0.0", "x < 0.0", ("relu([-2.0, 3.0])[0] == 0.0", "relu([-2.0, 3.0])[1] == 3.0"))
gpu("dot_product", "Compute the dot product of equal f64 lists, including zero for empty inputs.",
    "xs: [f64], ys: [f64] -> f64", '''let products = std.par.zip_map(xs, ys, |x, y| x * y)
    return std.par.reduce(products, 0.0, |a, b| a + b)''',
    "x * y", "x + y", ("dot_product([2.0, 3.0], [5.0, 4.0]) == 22.0", "dot_product([], []) == 0.0"))
gpu("scale_gain", "Multiply every element by scalar gain drawn from the config record.",
    "xs: [f32], config: Config -> [f32]", "let gain = config.gain\nreturn std.par.map(xs, |x| x * gain)",
    "let gain = config.gain\nreturn std.par.map(xs, |x| x * gain)",
    "return std.par.map(xs, |x| x * config.gain)",
    ("scale_gain([2.0, 4.0], Config { gain: 3.0 })[1] == 12.0",
     "scale_gain([], Config { gain: 1.0 }).len == 0"), prelude="struct Config { gain: f32 }")
gpu("abs_kernel", "Compute the absolute value of each f64 element.",
    "xs: [f64] -> [f64]", "return std.par.map(xs, |x| if x < 0.0 { -x } else { x })",
    "{ -x }", "{ x }", ("abs_kernel([-2.0, 3.0])[0] == 2.0", "abs_kernel([-2.0, 3.0])[1] == 3.0"))
gpu("bias_kernel", "Add the signed bias to each i64 element.",
    "xs: [i64], bias: i64 -> [i64]", "return std.par.map(xs, |x| x + bias)",
    "std.par.map", "std::par::map", ("bias_kernel([4, -5], -2)[0] == 2", "bias_kernel([-5], -2)[0] == -7"))
gpu("total_kernel", "Sum f64 elements by parallel reduction; use zero as the empty identity.",
    "xs: [f64] -> f64", "return std.par.reduce(xs, 0.0, |a, b| a + b)",
    "xs, 0.0", "xs, 1.0", ("total_kernel([]) == 0.0", "total_kernel([1.0, 2.0, 3.5]) == 6.5"))
gpu("product_kernel", "Multiply f64 elements; use one as the empty identity.",
    "xs: [f64] -> f64", "return std.par.reduce(xs, 1.0, |a, b| a * b)",
    "xs, 1.0", "xs, 0.0", ("product_kernel([]) == 1.0", "product_kernel([2.0, 3.0]) == 6.0"))
gpu("clamp_kernel", "Clamp f32 entries to the interval [-1, 1].",
    "xs: [f32] -> [f32]",
    "return std.par.map(xs, |x| if x > 1.0 { f32(1.0) } else if x < -1.0 { f32(-1.0) } else { x })",
    "x < -1.0", "x > -1.0", ("clamp_kernel([-4.0, 0.5, 2.0])[0] == -1.0",
     "clamp_kernel([0.5])[0] == 0.5", "clamp_kernel([2.0])[0] == 1.0"))
gpu("energy_kernel", "Return the sum of squares for f64 signal values.",
    "xs: [f64] -> f64", "let squares = std.par.map(xs, |x| x * x)\nreturn std.par.reduce(squares, 0.0, |a, b| a + b)",
    "x * x", "x + x", ("energy_kernel([-2.0, 3.0]) == 13.0", "energy_kernel([]) == 0.0"))
gpu("subtract_kernel", "Subtract the right input pointwise from the left.",
    "xs: [i64], ys: [i64] -> [i64]", "return std.par.zip_map(xs, ys, |x, y| x - y)",
    "x - y", "y - x", ("subtract_kernel([5, 2], [1, 4])[0] == 4", "subtract_kernel([2], [4])[0] == -2"))
gpu("scale_intensity", "Scale every f32 intensity by an i64 percentage divided by 100.",
    "xs: [f32], pct: i64 -> [f32]", "let scale: f32 = f32(pct) / 100.0\nreturn std.par.map(xs, |x| x * scale)",
    "f32(pct)", "pct", ("scale_intensity([8.0], 25)[0] == 2.0", "scale_intensity([6.0], 200)[0] == 12.0"))
gpu("zero_small", "Zero values strictly below threshold and preserve other integers.",
    "xs: [i64], threshold: i64 -> [i64]", "return std.par.map(xs, |x| if x < threshold { 0 } else { x })",
    "x < threshold", "x <= threshold", ("zero_small([2, 3, 4], 3)[0] == 0", "zero_small([3], 3)[0] == 3"))
gpu("blend_kernel", "Average corresponding f64 entries with equal half weights.",
    "a: [f64], b: [f64] -> [f64]", "return std.par.zip_map(a, b, |x, y| (x + y) / 2.0)",
    "(x + y) / 2.0", "x + y / 2.0", ("blend_kernel([2.0], [6.0])[0] == 4.0",
                                     "blend_kernel([-2.0], [2.0])[0] == 0.0"))
gpu("offset_kernel", "Subtract the captured calibration offset from all f64 entries.",
    "xs: [f64], offset: f64 -> [f64]", "return std.par.map(xs, |x| x - offset)",
    "x - offset", "x + offset", ("offset_kernel([5.0], 2.0)[0] == 3.0", "offset_kernel([0.0], -2.0)[0] == 2.0"))
gpu("mark_positive", "Map positive i64 entries to 1 and all other entries to 0.",
    "xs: [i64] -> [i64]", "return std.par.map(xs, |x| if x > 0 { 1 } else { 0 })",
    "x > 0", "x >= 0", ("mark_positive([0, 1])[0] == 0", "mark_positive([0, 1])[1] == 1"))
gpu("negate_kernel", "Negate each f32 input sample.",
    "xs: [f32] -> [f32]", "return std.par.map(xs, |x| -x)",
    "|x| -x", "|x| x", ("negate_kernel([3.0])[0] == -3.0", "negate_kernel([-2.0])[0] == 2.0"))
gpu("and_kernel", "Map two integer masks to 1 where both inputs are nonzero, 0 elsewhere.",
    "xs: [i64], ys: [i64] -> [i64]",
    "return std.par.zip_map(xs, ys, |x, y| if x != 0 and y != 0 { 1 } else { 0 })",
    " and ", " && ", ("and_kernel([1], [-1])[0] == 1", "and_kernel([1], [0])[0] == 0"))
gpu("shift_kernel", "Compute x * multiplier + bias in a scalar-capture kernel.",
    "xs: [i32], multiplier: i32, bias: i32 -> [i32]", "return std.par.map(xs, |x| x * multiplier + bias)",
    "+ bias", "- bias", ("shift_kernel([4], 3, 2)[0] == 14", "shift_kernel([-1], 3, 2)[0] == -1"))
gpu("masked_add", "Add right operand to left only when it is positive.",
    "xs: [f32], ys: [f32] -> [f32]", "return std.par.zip_map(xs, ys, |x, y| if y > 0.0 { x + y } else { x })",
    "else { x }", "else { y }", ("masked_add([4.0], [-2.0])[0] == 4.0", "masked_add([4.0], [2.0])[0] == 6.0"))
