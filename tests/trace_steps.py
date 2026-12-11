"""Read operation outcomes from the pinned Dagger CLI's detailed trace."""
from collections import Counter
import re


def trace_steps(log, *, require_steps=True):
    """Return completed operations and test targets served from cache."""
    # A step's call is printed on one line or, in a narrow terminal, with one
    # argument per line: gather each span's lines before reading it.
    text, status, executions = {}, {}, set()
    lines = log.read_text(errors="replace").splitlines()
    for line in lines:
        # Without a terminal the CLI may still colour its output.
        line = re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", line)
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
        if span not in executions:
            continue
        plain = re.sub(r'[\[\]",┆]', " ", joined)
        named = re.search(r"/w/(plan|unit|run|script-run)\.sh\s+(\S+)?", plain)
        if not named:
            plan_cmd = re.search(r"/w/planner\s+plan\s+(\S+)?", plain)
            planner_script = re.search(r"/w/planner\s+script-run\s+(\S+)?", plain)
            unit_cmd = re.search(r"/w/unit\s+(compile|meta|run|script-run)\s+(\S+)?", plain)
            if plan_cmd:
                named = ("plan", plan_cmd.group(1))
            elif planner_script:
                named = ("workspace-script", planner_script.group(1))
            elif unit_cmd:
                sub, arg = unit_cmd.groups()
                script_name = "unit" if sub in ("compile", "meta") else sub
                named = (script_name, arg)
        else:
            named = named.groups()
        # The dependency layer is Cargo itself, run over the stubs.
        if not named and "withExec" in joined and re.search(r"\bcargo\s+(build|check|test|clippy)\b", plain) and "/w/" not in plain:
            step[span] = ("deps", None, None)
        if "withExec" in joined and re.search(r"\bcargo\s+fmt\b", plain):
            step[span] = ("fmt", None, None)
        if named and "withExec" in joined:
            script, first = named
            found = re.search(r"/rec/(\S+?)\.(?:json|sh)", plain)
            unit = found.group(1) if found else None
            # The passes over stubs, which see the manifests alone, are the
            # dependency layer; the plan layer is the passes that see the
            # workspace.
            if script == "plan" and re.search(r"/w/(?:plan\.sh|planner\s+plan)\s+\S+\s+wave(?:-ext)?\b", plain):
                script = "deps"
            step[span] = (script, first, unit)
    # A trace without a single step of the module's would make every
    # expectation of "nothing ran" pass for the wrong reason. A fully cached
    # no-op run may return directly from cached Replay.waves / Replay.schedule.
    saw_replay = any(
        ("Replay.waves(" in call or "Replay.schedule(" in call) and status.get(span) in {"DONE", "CACHED"}
        for span, call in text.items()
    )
    if require_steps and not step and not saw_replay:
        print(f"{len(lines)} lines, {len(text)} spans", flush=True)
        print("\n".join(line[:200] for line in lines if "xec" in line or "/w/" in line)[:6000], flush=True)
        raise AssertionError(f"no step of the module in the trace; see {log}")
    ran = {"layers": set(), "compiled": set(), "tested": set(), "targets": set(),
           "planned_tests": set(), "counts": Counter(), "plan_compiled": set(), "plan_ran": set(),
           # Units the command asked the engine for, compiled or served
           # from cache: each costs a lookup even when nothing runs.
           "visited": set(),
           # Units whose step ran more than once in the command.
           "repeated": set()}
    runs = Counter()
    ran["preparations"] = sum(("Replay.schedule(" in call or "Compiler.prepareTests(" in call) and status.get(span) == "DONE"
                              for span, call in text.items())
    for span, (script, first, unit) in step.items():
        name = re.sub(r"-[0-9a-f]{16}$", "", (unit or "").rsplit("/", 1)[-1])
        if script == "run" and status.get(span) in {"DONE", "CACHED"}:
            ran["planned_tests"].add((first, name))
        if script == "unit" and status.get(span) in {"DONE", "CACHED"}:
            ran["visited"].add(name)
        if status.get(span) != "DONE":
            continue
        ran["counts"][script] += 1
        # A planning step says what it compiled and ran itself.
        for compiled, scripts in re.findall(r"rust planner work: compiled=\[(.*?)\] ran=\[(.*?)\]", text[span]):
            ran["plan_compiled"].update(filter(None, compiled.split(",")))
            ran["plan_ran"].update(filter(None, scripts.split(",")))
        if script in ("deps", "plan", "fmt"):
            ran["layers"].add(script)
        elif script == "workspace-script":
            ran["layers"].add("plan")
            ran["plan_ran"].add("workspace:" + name)
        elif script == "script-run":
            # A third-party build script, in a step of its own.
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
        elif script == "run":
            ran["tested"].add(first)
            ran["targets"].add((first, name))
    ran["repeated"] = {unit for unit, count in runs.items() if count > 1}
    return ran
