"""Read operation outcomes from the pinned Dagger CLI's detailed trace."""
from collections import Counter
import re

from harness import strip_ansi


def trace_steps(log, *, require_steps=True):
    """Return completed operations and test targets served from cache."""
    # A step's call may span multiple lines in a narrow terminal: gather each span first.
    text, status, executions = {}, {}, set()
    lines = log.read_text(errors="replace").splitlines()
    for line in lines:
        line = strip_ansi(line)
        match = re.match(r"^\s*(?:┃\s*)?(\d+)\s*: (.*)", line)
        if not match or "level=" in line:
            continue
        span, rest = match.groups()
        text[span] = text.get(span, "") + " " + rest
        finished = re.search(r"\b(DONE|CACHED|ERROR)\b", rest)
        if finished:
            status[span] = finished.group(1)
            if re.search(r"\bContainer\.withExec (DONE|CACHED|ERROR)\b", rest):
                executions.add(span)
    step = {}
    for span, joined in text.items():
        if span not in executions or "withExec" not in joined:
            continue
        plain = re.sub(r'[\[\]",┆]', " ", joined)
        named = None
        if plan_cmd := re.search(r"/w/planner\s+plan\s+(\S+)?", plain):
            named = ("plan", plan_cmd.group(1))
        elif planner_script := re.search(r"/w/planner\s+script-run\s+(\S+)?", plain):
            named = ("workspace-script", planner_script.group(1))
        elif scan_cmd := re.search(r"/w/planner\s+scan-member\s+\S+\s+(\S+)", plain):
            named = ("scan-member", scan_cmd.group(1))
        elif re.search(r"/w/planner\s+stub\b", plain):
            named = ("stub", None)
        elif unit_cmd := re.search(r"/w/unit\s+(compile|meta|run|script-run)\s+(\S+)?", plain):
            sub, arg = unit_cmd.groups()
            named = ("unit" if sub in ("compile", "meta") else sub, arg)
        if named:
            script, first = named
            found = re.search(r"/rec/(\S+?)\.json", plain)
            unit = found.group(1) if found else None
            # Passes over stubs (wave/wave-ext) belong to the dependency layer.
            if script == "plan" and re.search(r"/w/planner\s+plan\s+\S+\s+wave(?:-ext)?\b", plain):
                script = "deps"
            step[span] = (script, first, unit)
        elif re.search(r"\bcargo\s+metadata\b", plain):
            step[span] = ("metadata", None, None)
        elif re.search(r"\bgit\b.*\bls-files\s+--cached\s+--ignored\b", plain):
            step[span] = ("tracked-ignored", None, None)
        elif re.search(r"\bcargo\s+fmt\b", plain):
            step[span] = ("fmt", None, None)
        elif re.search(r"\bcargo\s+(build|check|test|clippy)\b", plain) and "/w/" not in plain:
            step[span] = ("deps", None, None)
    # Require at least one module step or cached Replay call so an empty trace never masks misses.
    saw_replay = any(
        ("Replay.resolveBuildScripts(" in call or "Replay.compileWorkspace(" in call) and status.get(span) in {"DONE", "CACHED"}
        for span, call in text.items()
    )
    if require_steps and not step and not saw_replay:
        print(f"{len(lines)} lines, {len(text)} spans", flush=True)
        print("\n".join(line[:200] for line in lines if "xec" in line or "/w/" in line)[:6000], flush=True)
        raise AssertionError(f"no step of the module in the trace; see {log}")
    ran = {
        "layers": set(), "compiled": set(), "tested": set(), "targets": set(),
        "planned_tests": set(), "counts": Counter(), "plan_compiled": set(), "plan_ran": set(),
        "visited": set(), "repeated": set(), "scanned_members": set(),
        "preparations": sum(
            ("Replay.compileWorkspace(" in call or "Compiler.prepareTests(" in call) and status.get(span) == "DONE"
            for span, call in text.items()
        ),
    }
    runs = Counter()
    for span, (script, first, unit) in step.items():
        name = re.sub(r"-[0-9a-f]{16}$", "", (unit or "").rsplit("/", 1)[-1])
        if script == "run" and status.get(span) in {"DONE", "CACHED"}:
            ran["planned_tests"].add((first, name))
        if script == "unit" and status.get(span) in {"DONE", "CACHED"}:
            ran["visited"].add(name)
        if status.get(span) != "DONE":
            continue
        ran["counts"][script] += 1
        for compiled, scripts in re.findall(r"rust planner work: compiled=\[(.*?)\] ran=\[(.*?)\]", text[span]):
            ran["plan_compiled"].update(filter(None, compiled.split(",")))
            ran["plan_ran"].update(filter(None, scripts.split(",")))
        if script in ("deps", "plan", "fmt"):
            ran["layers"].add(script)
        elif script == "workspace-script":
            ran["layers"].add("plan")
            ran["plan_ran"].add("workspace:" + name)
        elif script == "script-run":
            ran["plan_ran"].add("registry:" + name)
        elif script == "unit":
            if name.startswith("build_script_"):
                plain = re.sub(r'[\[\]",┆]', " ", text[span])
                pkg_match = re.search(r"/build/([^/\s]+)(?:/|-)[0-9a-f]{16}/out\b", plain)
                pkg = pkg_match.group(1) if pkg_match else name
                origin = "workspace" if re.search(r"\s/src(?:/|\s)", plain) else "registry"
                ran["plan_compiled"].add(f"{origin}:{pkg}:script")
                if origin == "workspace":
                    ran["layers"].add("plan")
            else:
                ran["compiled"].add(name)
            runs[unit] += 1
        elif script == "scan-member":
            if first:
                ran["scanned_members"].add(first)
        elif script == "run":
            ran["tested"].add(first)
            ran["targets"].add((first, name))
    ran["repeated"] = {unit for unit, count in runs.items() if count > 1}
    return ran
