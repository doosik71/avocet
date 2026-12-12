#!/usr/bin/env python3
"""Exercise compiled Avocet components with Wasmtime's Component API."""

import sys
from tempfile import TemporaryDirectory

from wasmtime import Store, WasiConfig
from wasmtime.component import Component, Linker, Record, Variant


def instance(path, guest_tmp=None, guest_stdin=None):
    store = Store()
    config = WasiConfig()
    config.inherit_stdout()
    if guest_tmp is not None:
        config.preopen_dir(guest_tmp, "/tmp")
    if guest_stdin is not None:
        config.stdin_file = guest_stdin
    store.set_wasi(config)
    linker = Linker(store.engine)
    linker.add_wasip2()
    return store, linker.instantiate(store, Component.from_file(store.engine, path))


def call(store, app, interface, name, *args):
    interface_index = app.get_export_index(store, interface)
    assert interface_index is not None, interface
    func_index = app.get_export_index(store, name, interface_index)
    assert func_index is not None, name
    fn = app.get_func(store, func_index)
    assert fn is not None, name
    result = fn(store, *args)
    fn.post_return(store)
    return result


def values(path):
    store, app = instance(path)
    interface = "avocet:component-values/exports@0.1.0"
    entry = call(store, app, interface, "make-entry", "가", -2)
    assert entry.name == "가" and entry.points == [-2, 9]
    item = Record()
    item.name = "나"
    item.points = [4, -5, 2**40]
    result = call(store, app, interface, "mirror-entries", [item, entry])
    assert [r.__dict__ for r in result] == [item.__dict__, entry.__dict__]
    count, updated = call(store, app, interface, "add-point", entry, 42)
    assert count == 3 and updated.name == "가" and updated.points == [-2, 9, 42]
    assert call(store, app, interface, "mirror-entries", []) == []
    assert call(store, app, interface, "mirror-text", "한글") == "한글!"
    status = Record()
    status.reason = "고장"
    status.code = -2
    rejected = call(store, app, interface, "mirror-status", status)
    assert rejected.__dict__ == status.__dict__
    assert call(store, app, interface, "mirror-status", 30) == 30
    assert call(store, app, interface, "mirror-status", None) is None
    assert call(store, app, interface, "mirror-optional", None) is None
    assert call(store, app, interface, "mirror-optional", entry).__dict__ == entry.__dict__
    assert call(store, app, interface, "mirror-result", "성공") == "성공"
    assert call(store, app, interface, "mirror-result", -8) == -8


def command(path):
    store, app = instance(path)
    result = call(store, app, "wasi:cli/run@0.2.3", "run")
    assert result == Variant("ok")


def stdin(path):
    from pathlib import Path

    interface = "avocet:week73-stdin/exports@0.1.0"
    with TemporaryDirectory() as root:
        script_input = Path(root) / "input"
        script_input.write_bytes("한글\r\n\n".encode() + b"\xff\nlast\r")
        store, app = instance(path, guest_stdin=str(script_input))
        with store:
            assert call(store, app, interface, "read-next") == "한글"
            assert call(store, app, interface, "read-next") == ""
            error = call(store, app, interface, "read-next")
            assert error.message.startswith("InvalidData: stdin:"), error
            assert call(store, app, interface, "read-next") == "last\r"
            assert call(store, app, interface, "read-next") is None
            assert call(store, app, interface, "read-next") is None


def system(path):
    interface = "avocet:week62-fs/exports@0.1.0"
    with TemporaryDirectory() as root:
        store, app = instance(path, root)
        with store:
            assert call(store, app, interface, "run-cases")
            assert not call(store, app, interface, "can-write", "/outside-avocet")
            assert call(store, app, "wasi:cli/run@0.2.3", "run") == Variant("ok")
    store, app = instance(path)
    assert not call(store, app, interface, "can-write", "/tmp/avocet-no-preopen")


if __name__ == "__main__":
    mode, path = sys.argv[1:]
    {"values": values, "command": command, "system": system, "stdin": stdin}[mode](path)
