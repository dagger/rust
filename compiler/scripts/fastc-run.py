#!/usr/bin/env python3
"""Run a recorded Cargo rustc script under fastc Mode B with fail-open fallback.

Usage:
    fastc-run.py <script> <fast-mode: lib|bin> <state-dir|-> <lto-dir|-> <err-file>

Rewrites the recorded rustc invocation in <script> to:
  - Strip `-C embed-bitcode*`, `-C lto*`, `-C linker-plugin-lto*`,
    `-C codegen-units=*`, and (for `bin`) `-C linker=*`.
  - Inject `-C incremental=<state-dir>` (when <state-dir> != "-"),
    `-C no-prepopulate-passes`, `-C passes=thinlto-pre-link<O1>`,
    `-C linker-plugin-lto`, `-C codegen-units=256`.
  - For `bin`: inject `-C linker=/w/fastc-linker` with `FASTC_CACHE_DIR=<lto-dir>`
    (volatile-seeded `/inc/lto`, zero cache volumes!) and compiler metadata from
    `/w/fastc.env`.

On non-zero exit:
  - Normal user Rust compile errors (JSON error diagnostics with spans/codes)
    and missing-file outside reads return immediately without double-compiling.
  - LLVM pass, ThinLTO, or linker errors transparently fall back to unmodified
    stock `bash <script> [-C incremental=<state>]`.
"""

import json
import os
import shlex
import subprocess
import sys


def load_env_file(path):
    values = {}
    if not os.path.isfile(path):
        return values
    with open(path, "r", encoding="utf-8") as fh:
        for line in fh:
            line = line.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            key, val = line.split("=", 1)
            val = val.strip()
            if len(val) >= 2 and val[0] == "'" and val[-1] == "'":
                val = val[1:-1]
            values[key.strip()] = val
    return values


def should_strip_codegen(val, strip_linker):
    if val == "embed-bitcode" or val.startswith("embed-bitcode="):
        return True
    if (
        val == "lto"
        or val.startswith("lto=")
        or val == "linker-plugin-lto"
        or val.startswith("linker-plugin-lto=")
    ):
        return True
    if val.startswith("codegen-units="):
        return True
    if strip_linker and val.startswith("linker="):
        return True
    return False


def rewrite_rustc_args(args, is_bin, state_dir, linker_bin):
    out = []
    opt_level = "3"
    target = ""
    crate_name = "unknown"
    user_linker = ""
    has_incremental = False

    i = 0
    n = len(args)
    while i < n:
        arg = args[i]
        if arg == "-O":
            opt_level = "2"
            out.append(arg)
            i += 1
            continue
        if arg == "--crate-name" and i + 1 < n:
            crate_name = args[i + 1]
            out.extend([arg, args[i + 1]])
            i += 2
            continue
        if arg.startswith("--crate-name="):
            crate_name = arg.split("=", 1)[1]
            out.append(arg)
            i += 1
            continue
        if arg == "--target" and i + 1 < n:
            target = args[i + 1]
            out.extend([arg, args[i + 1]])
            i += 2
            continue
        if arg.startswith("--target="):
            target = arg.split("=", 1)[1]
            out.append(arg)
            i += 1
            continue

        if arg == "-C" and i + 1 < n:
            val = args[i + 1]
            if val.startswith("opt-level="):
                opt_level = val.split("=", 1)[1]
            elif val.startswith("linker="):
                user_linker = val.split("=", 1)[1]
            elif val.startswith("incremental="):
                has_incremental = True
            if should_strip_codegen(val, is_bin):
                i += 2
                continue
            out.extend([arg, val])
            i += 2
            continue

        if arg.startswith("-C") and len(arg) > 2:
            val = arg[2:]
            if val.startswith("opt-level="):
                opt_level = val.split("=", 1)[1]
            elif val.startswith("linker="):
                user_linker = val.split("=", 1)[1]
            elif val.startswith("incremental="):
                has_incremental = True
            if should_strip_codegen(val, is_bin):
                i += 1
                continue
            out.append(arg)
            i += 1
            continue

        out.append(arg)
        i += 1

    if state_dir != "-" and not has_incremental:
        out.extend(["-C", f"incremental={state_dir}"])
    out.extend(
        [
            "-C",
            "no-prepopulate-passes",
            "-C",
            "passes=thinlto-pre-link<O1>",
            "-C",
            "linker-plugin-lto",
            "-C",
            "codegen-units=256",
        ]
    )
    if is_bin:
        out.extend(["-C", f"linker={linker_bin}"])

    return out, opt_level, target, crate_name, user_linker


def is_user_compile_error(err_path):
    try:
        with open(err_path, "r", encoding="utf-8", errors="replace") as fh:
            lines = fh.read().splitlines()
    except OSError:
        return False

    saw_user_error = False
    for line in lines:
        lower = line.lower()
        if any(
            marker in lower
            for marker in (
                "unknown pass name",
                "failed to run llvm passes",
                "linking with ",
                "fastc-linker",
                "rust-lld",
                "thinlto",
                "llvm error",
                "internal compiler error",
                "linker-plugin-lto",
            )
        ):
            return False
        if "couldn't read `" in lower or "couldn't find file `" in lower:
            saw_user_error = True
            continue
        if line.startswith("{"):
            try:
                val = json.loads(line)
            except ValueError:
                continue
            if val.get("level") == "error":
                if val.get("spans") or isinstance(val.get("code"), dict):
                    saw_user_error = True
        elif line.startswith("error[E") or line.startswith("error: expected "):
            saw_user_error = True
    return saw_user_error


def run_stock(script, state_dir, err_path):
    cmd = ["bash", script]
    if state_dir != "-":
        cmd.extend(["-C", f"incremental={state_dir}"])
    with open(err_path, "wb") as err_fh:
        return subprocess.run(cmd, stderr=err_fh).returncode


def main():
    if len(sys.argv) != 6:
        sys.stderr.write("usage: fastc-run.py <script> <lib|bin> <state|-> <lto|-> <err-file>\n")
        return 2

    script, fast_mode, state_dir, lto_dir, err_path = sys.argv[1:6]
    is_bin = fast_mode == "bin"
    linker_bin = "/w/fastc-linker"

    probe = load_env_file("/w/fastc.env")
    if probe.get("FASTC_PROBE_OK") != "1" or (is_bin and not os.access(linker_bin, os.X_OK)):
        return run_stock(script, state_dir, err_path)

    with open(script, "r", encoding="utf-8") as fh:
        lines = fh.read().splitlines()

    if not lines or not lines[-1].startswith('exec env "${ENVX[@]}" '):
        return run_stock(script, state_dir, err_path)

    exec_tail = lines[-1][len('exec env "${ENVX[@]}" ') :]
    tokens = shlex.split(exec_tail)
    if tokens and tokens[-1] == "$@":
        tokens = tokens[:-1]
    if not tokens:
        return run_stock(script, state_dir, err_path)

    program, rustc_args = tokens[0], tokens[1:]
    if os.path.basename(program) != "rustc":
        return run_stock(script, state_dir, err_path)

    rewritten_args, opt_level, target, crate_name, user_linker = rewrite_rustc_args(
        rustc_args, is_bin, state_dir, linker_bin
    )

    if state_dir != "-":
        os.makedirs(state_dir, exist_ok=True)
    if is_bin:
        effective_lto = lto_dir if lto_dir != "-" else "/inc/lto"
        os.makedirs(effective_lto, exist_ok=True)
    else:
        effective_lto = ""

    prefix_lines = list(lines[:-1])
    if is_bin:
        prefix_lines.extend(
            [
                f"export FASTC_CACHE_DIR={shlex.quote(effective_lto)}",
                f"export FASTC_OPT_LEVEL={shlex.quote(opt_level if opt_level in ('2', '3') else '3')}",
                f"export FASTC_RUSTC_COMMIT={shlex.quote(probe.get('FASTC_RUSTC_COMMIT', 'unknown'))}",
                f"export FASTC_LLVM_VERSION={shlex.quote(probe.get('FASTC_LLVM_VERSION', ''))}",
                f"export FASTC_HOST_TRIPLE={shlex.quote(probe.get('FASTC_HOST_TRIPLE', ''))}",
                f"export FASTC_TARGET={shlex.quote(target or probe.get('FASTC_HOST_TRIPLE', ''))}",
                f"export FASTC_RUST_LLD={shlex.quote(probe.get('FASTC_RUST_LLD', ''))}",
                f"export FASTC_CRATE_NAME={shlex.quote(crate_name)}",
            ]
        )
        if user_linker:
            prefix_lines.append(f"export FASTC_REAL_LINKER={shlex.quote(user_linker)}")
        else:
            prefix_lines.append("unset FASTC_REAL_LINKER")

    exec_cmd = 'exec env "${ENVX[@]}" ' + " ".join(
        shlex.quote(tok) for tok in [program] + rewritten_args
    )
    prefix_lines.append(exec_cmd)

    fast_script = "/tmp/fastc-unit.sh"
    with open(fast_script, "w", encoding="utf-8") as fh:
        fh.write("\n".join(prefix_lines) + "\n")

    with open(err_path, "wb") as err_fh:
        rc = subprocess.run(["bash", fast_script], stderr=err_fh).returncode

    if rc == 0 or is_user_compile_error(err_path):
        return rc

    # Hard fail-open fallback to unmodified stock rustc.
    return run_stock(script, state_dir, err_path)


if __name__ == "__main__":
    sys.exit(main())
