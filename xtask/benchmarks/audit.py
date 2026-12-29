"""Isolated mixed Go and Python workspace benchmarks. All edits use disposable copies."""
import argparse
import ast
import ctypes
import hashlib
import importlib.metadata
import json
import os
from pathlib import Path
import platform
import py_compile
import shutil
import subprocess
import sys
import sysconfig
import tempfile
import time
import warnings


def command(*args):
    try:
        return subprocess.check_output(args, encoding="utf-8").strip()
    except FileNotFoundError:
        raise SystemExit(f"Could not find {args[0]} on PATH") from None


def go_files(root):
    helper = Path(__file__).with_name("valid_go.go")
    for path in sorted(command("go", "run", helper, root).splitlines()):
        yield Path(path)


def python_files(root):
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", SyntaxWarning)
        for path in sorted(root.rglob("*.py")):
            if "site-packages" in path.relative_to(root).parts:
                continue
            try:
                ast.parse(path.read_text(encoding="utf-8"))
            except (SyntaxError, UnicodeError, ValueError):
                continue
            yield path


def corpus(dest, target):
    dist = importlib.metadata.distribution("numpy")
    goroot = Path(command("go", "env", "GOROOT")) / "src"
    gin = Path(command("go", "env", "GOMODCACHE")) / "github.com/gin-gonic/gin@v1.10.1"
    stdlib = Path(sysconfig.get_path("stdlib"))
    numpy = Path(dist.locate_file("numpy"))
    versions = command("go", "env", "GOVERSION"), platform.python_version(), dist.version
    if versions != ("go1.26.2", "3.14.6", "2.5.2") or not gin.is_dir():
        raise SystemExit(f"Expected Go 1.26.2, CPython 3.14.6, NumPy 2.5.2 and cached Gin 1.10.1. Found {versions}, Gin={gin.is_dir()}")
    digest = hashlib.sha256()
    files = []
    total = size = 0
    for root, prefix, discover, percent in [
        (gin, "github.com/gin-gonic/gin", go_files, 1),
        (goroot, "", go_files, 23),
        (numpy, "numpy", python_files, 43),
        (stdlib, "", python_files, 100),
    ]:
        begin = total
        for path in discover(root):
            relative = Path(prefix) / path.relative_to(root)
            data = path.read_bytes()
            lines = len(data.splitlines())
            if not lines or lines > target // 50:
                continue
            out = dest / relative
            out.parent.mkdir(parents=True, exist_ok=True)
            out.write_bytes(data)
            files.append(out)
            digest.update(relative.as_posix().encode() + b"\0" + hashlib.sha256(data).digest())
            total += lines
            size += len(data)
            if total >= target * percent // 100:
                break
        assert total > begin, f"Empty source group {root}"
        print(f"{root.name}: {total-begin} LOC", flush=True)
    assert total >= target
    print(f"{total} LOC, {size/1e6:.2f} MB, {len(files)} files, SHA-256 {digest.hexdigest()}", flush=True)
    return files


def resident(proc):
    if sys.platform == "win32":
        class Counters(ctypes.Structure):
            _fields_ = [("size", ctypes.c_uint32), ("faults", ctypes.c_uint32),
                        ("peak", ctypes.c_size_t), ("rss", ctypes.c_size_t),
                        ("other", ctypes.c_size_t * 6)]
        counters = Counters()
        ok = ctypes.windll.psapi.GetProcessMemoryInfo(
            ctypes.c_void_p(int(proc._handle)), ctypes.byref(counters), ctypes.sizeof(counters))
        if not ok:
            raise ctypes.WinError()
        return counters.rss, counters.peak
    if sys.platform == "linux":
        values = Path(f"/proc/{proc.pid}/status").read_text().splitlines()
        mem = {s.split(":")[0]: int(s.split()[1]) * 1024 for s in values if s.startswith(("VmRSS:", "VmHWM:"))}
        return mem.get("VmRSS", 0), mem.get("VmHWM", 0)
    rss = int(command("ps", "-o", "rss=", "-p", str(proc.pid))) * 1024
    return rss, rss


def scan(args, root, mode, state, files, expected):
    result = root.parent / "result"
    start = time.perf_counter()
    peak = 0
    with result.open("wb") as stream, subprocess.Popen(
        [args.binary, "audit-scan", root, mode], stdin=subprocess.PIPE, stdout=stream,
        env={**os.environ, "RAYON_NUM_THREADS": "8"}) as proc:
        try:
            while not result.stat().st_size:
                if proc.poll() is not None:
                    raise RuntimeError(f"{mode} scanner exited with {proc.returncode}")
                _, high = resident(proc)
                peak = max(peak, high)
                if peak > args.max_gib * 2**30:
                    raise MemoryError(f"{mode} exceeded {args.max_gib} GiB")
                time.sleep(0.01)
            rss, high = resident(proc)
            peak = max(peak, high)
            proc.communicate(b"\n")
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
    wall = time.perf_counter() - start
    assert proc.returncode == 0
    count, initial, interfaces, parsed, query_time, hits = result.read_text().strip().split(" ", 5)
    print(f"{mode} {state}: {wall:.3f}s wall, {query_time}s through query, {initial}/{count} workspace files parsed, "
          f"{interfaces} dependency interfaces parsed, "
          f"{parsed} total parses, {rss/1e6:.1f} MB warm RSS, {peak/1e6:.1f} MB peak, hits={hits}", flush=True)
    assert int(count) == len(files)
    assert int(initial) == expected
    assert int(parsed) == int(initial) + int(interfaces), "unchanged files were reparsed during semantic queries"
    return hits


def codemod(args, root, files):
    cli = Path(args.binary).resolve().with_name("lignin.exe" if os.name == "nt" else "lignin")
    if not cli.is_file():
        raise SystemExit("Build lignin-cli with the same profile as xtask")
    if args.lines < 1_000_000:
        raise SystemExit("The codemod gate requires at least one million lines")
    before = {p: hashlib.sha256(p.read_bytes()).digest() for p in files}
    tar = root / "archive/tar"
    module = root / "base64.py"
    tree = ast.dump(ast.parse(module.read_bytes()))
    bindings = command(args.binary, "audit-bindings", module).splitlines()
    assert bindings, "base64 has no reference-to-declaration edges"
    rules = Path(__file__).with_name("codemod.ligq")
    env = {**os.environ, "RAYON_NUM_THREADS": "8"}
    subprocess.run([cli, "rewrite", rules, root, "--apply"], check=True,
                   env=env, stdout=subprocess.DEVNULL)
    clean = root.parent / "cleanup.ligq"
    clean.write_text('(import "std/cleanup-unused-imports")', encoding="utf-8")
    subprocess.run([cli, "rewrite", clean, tar, "--apply"], check=True,
                   env=env, stdout=subprocess.DEVNULL)
    changed = {p for p, digest in before.items() if hashlib.sha256(p.read_bytes()).digest() != digest}
    assert changed == {tar / "common.go", tar / "strconv.go", module}, changed
    assert "!(validPAXRecord(" in (tar / "strconv.go").read_text(encoding="utf-8")
    assert "(_bytes_from_decode_data(" in module.read_text(encoding="utf-8")
    assert changed - {module} <= set(go_files(tar))
    go_src = Path(command("go", "env", "GOROOT")) / "src"
    overlay = root.parent / "overlay.json"
    overlay.write_text(json.dumps({"Replace": {
        str(go_src / p.relative_to(root)): str(p) for p in changed if p.suffix == ".go"
    }}), encoding="utf-8")
    for action in ("build", "vet", "test"):
        subprocess.run(["go", action, "-overlay", overlay, "archive/tar"],
                       cwd=root.parent, check=True)
    assert ast.dump(ast.parse(module.read_bytes())) == tree
    assert command(args.binary, "audit-bindings", module).splitlines() == bindings, "base64 name binding changed"
    project = root.parent / "python-tests"
    project.mkdir()
    target = project / module.name
    shutil.copyfile(module, target)
    py_compile.compile(str(target), doraise=True)
    subprocess.run([sys.executable, "-c",
                    "import base64, unittest, pathlib; "
                    "assert pathlib.Path(base64.__file__).resolve() == pathlib.Path('base64.py').resolve(); "
                    "unittest.main(module=None, argv=['unittest','test.test_base64'])"],
                   cwd=project, check=True)
    print(f"Codemod passed for {len(files)} source files, {len(changed)} changed. "
          "archive/tar parsed, built, vetted and tested. "
          f"base64 retained its AST and all {len(bindings)} bindings and passed its tests.")


def main():
    parser = argparse.ArgumentParser(
        prog="cargo xtask bench-audit",
        description=__doc__,
        formatter_class=argparse.ArgumentDefaultsHelpFormatter,
    )
    parser.add_argument("binary", help=argparse.SUPPRESS)
    parser.add_argument("--lines", type=int, default=1_000_000,
                        help="minimum number of source lines in the workspace")
    parser.add_argument("--max-gib", type=float, default=6,
                        help="peak memory limit in GiB for each query scan")
    parser.add_argument("--mode", choices=["light", "heavy", "both", "codemod"], default="both",
                        help="run one or both query workloads, or verify source rewrites")
    parser.add_argument("--edits", type=int, default=0,
                        help="even number of local and interface edits after the warm heavy scan")
    args = parser.parse_args()
    if args.edits < 0 or args.edits % 2 or (args.edits and args.mode in ("light","codemod")):
        parser.error("--edits requires an even count and a heavy workload")
    with tempfile.TemporaryDirectory(prefix="lignin-audit-") as directory:
        root = Path(directory) / "sources"
        files = corpus(root, args.lines)
        if args.mode == 'codemod':
            return codemod(args, root, files)
        for mode in (["light", "heavy"] if args.mode == "both" else [args.mode]):
            cold = scan(args, root, mode, "cold", files, len(files))
            changed = files[::100]
            for i, path in enumerate(changed):
                with path.open("ab") as stream:
                    comment = "#" if path.suffix == ".py" else "//"
                    stream.write(f"\n{comment} {mode} edit {i}\n".encode())
            warm = scan(args, root, mode, "warm", files, len(changed))
            assert cold == warm, "comment edits changed the query result"
            if mode == "heavy" and args.edits:
                subprocess.run([args.binary, "audit-scan", root, mode, str(args.edits)], check=True,
                               env={**os.environ, "RAYON_NUM_THREADS": "8"})


if __name__ == "__main__":
    try:
        main()
    except OSError as error:
        code = getattr(error, "winerror", None) or error.errno
        location = f" at {error.filename}" if error.filename else ""
        detail = f" (os error {code})" if code is not None else ""
        raise SystemExit(f"Benchmark I/O failed{location}: {type(error).__name__}{detail}") from None
