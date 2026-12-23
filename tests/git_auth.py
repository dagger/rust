#!/usr/bin/env python3
"""End-to-end regression test for private Git dependency authentication."""
import base64
from collections import Counter
import http.server
import json
import os
from pathlib import Path
import socket
import socketserver
import subprocess
import tempfile
import threading
from urllib.parse import urlparse

from harness import MODULE_ROOT, TestWorkspace, common_parser, copy_module, git_run
from trace_steps import trace_steps

TOKEN_PREFIX = "dagger-secret-tok-"


def detect_reachable_host(engine_url: str) -> str:
    """Return an IP address reachable from the target Dagger engine container."""
    parsed = urlparse(engine_url)
    target_host = parsed.hostname
    target_port = parsed.port or 1234
    if target_host and target_host not in ("127.0.0.1", "localhost"):
        try:
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
                sock.connect((target_host, target_port))
                ip = sock.getsockname()[0]
                if ip and not ip.startswith("127."):
                    return ip
        except OSError:
            pass
    try:
        ip = socket.gethostbyname(socket.gethostname())
        if ip and not ip.startswith("127."):
            return ip
    except OSError:
        pass
    return "172.17.0.1"


class AuthGitServer:
    """Local HTTP smart-Git server enforcing HTTP Basic auth with live token rotation."""

    def __init__(self, repo_root: Path, username: str, initial_token: str):
        self.repo_root = repo_root
        self.username = username
        self._lock = threading.Lock()
        self._token = initial_token
        self.auth_hits: Counter[str] = Counter()
        self.rejected = 0

        server_self = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def _handle_git(self, method: str):
                with server_self._lock:
                    active_token = server_self._token
                expected = "Basic " + base64.b64encode(
                    f"{server_self.username}:{active_token}".encode()
                ).decode()
                if self.headers.get("Authorization") != expected:
                    with server_self._lock:
                        server_self.rejected += 1
                    self.send_response(401)
                    self.send_header("WWW-Authenticate", 'Basic realm="git"')
                    self.end_headers()
                    return
                with server_self._lock:
                    server_self.auth_hits[active_token] += 1

                content_len = int(self.headers.get("Content-Length", "0"))
                body = self.rfile.read(content_len) if method == "POST" and content_len > 0 else b""
                path_info, _, query = self.path.partition("?")
                env = {
                    **os.environ,
                    "GIT_PROJECT_ROOT": str(server_self.repo_root),
                    "GIT_HTTP_EXPORT_ALL": "1",
                    "PATH_INFO": path_info,
                    "QUERY_STRING": query,
                    "REQUEST_METHOD": method,
                    "CONTENT_TYPE": self.headers.get("Content-Type", ""),
                    "CONTENT_LENGTH": str(len(body)),
                    "REMOTE_USER": server_self.username,
                }
                proc = subprocess.run(["git", "http-backend"], input=body, env=env, capture_output=True)
                head, _, payload = proc.stdout.partition(b"\r\n\r\n")
                status = 200
                headers = []
                for line in head.decode("utf-8", errors="replace").splitlines():
                    if line.lower().startswith("status:"):
                        status = int(line.split()[1])
                    elif ":" in line:
                        k, v = line.split(":", 1)
                        headers.append((k.strip(), v.strip()))
                self.send_response(status)
                for k, v in headers:
                    self.send_header(k, v)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def do_GET(self):
                self._handle_git("GET")

            def do_POST(self):
                self._handle_git("POST")

        class ThreadedHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
            daemon_threads = True

        self._httpd = ThreadedHTTPServer(("0.0.0.0", 0), Handler)
        self.port = self._httpd.server_address[1]
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)
        self._thread.start()

    def rotate_token(self, new_token: str):
        with self._lock:
            self._token = new_token

    def close(self):
        self._httpd.shutdown()
        self._httpd.server_close()


def init_private_dep_repo(srv_root: Path, work_dir: Path) -> Path:
    bare = srv_root / "private-math.git"
    bare.parent.mkdir(parents=True, exist_ok=True)
    work_dir.mkdir(parents=True, exist_ok=True)
    subprocess.run(["git", "init", "--bare", "--quiet", str(bare)], check=True)
    subprocess.run(["git", "init", "--quiet", str(work_dir)], check=True)
    (work_dir / "src").mkdir()
    (work_dir / "Cargo.toml").write_text(
        '[package]\nname = "private-math"\nversion = "0.1.0"\nedition = "2021"\n'
    )
    (work_dir / "build.rs").write_text(f'''fn main() {{
    assert!(!std::path::Path::new("/run/secrets/git-credentials").exists(), "git secret mounted in dep build.rs");
    for (k, v) in std::env::vars() {{
        assert!(!k.contains("{TOKEN_PREFIX}") && !v.contains("{TOKEN_PREFIX}"), "secret leaked to dep build.rs env");
    }}
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("base.rs"), "pub const BASE: u32 = 40;\\n").unwrap();
}}
''')
    (work_dir / "src/lib.rs").write_text(
        'include!(concat!(env!("OUT_DIR"), "/base.rs"));\npub fn answer() -> u32 { BASE }\n'
    )
    git_run(work_dir, "add", ".")
    git_run(work_dir, "commit", "--quiet", "-m", "initial private-math")
    git_run(work_dir, "push", "--quiet", str(bare), "HEAD:refs/heads/main")
    subprocess.run(["git", "--git-dir", str(bare), "symbolic-ref", "HEAD", "refs/heads/main"], check=True)
    return bare


def push_remote_commit(work_dir: Path, bare: Path):
    (work_dir / "src/lib.rs").write_text(
        'include!(concat!(env!("OUT_DIR"), "/base.rs"));\npub fn answer() -> u32 { BASE + 100 }\n'
    )
    git_run(work_dir, "add", ".")
    git_run(work_dir, "commit", "--quiet", "-m", "advance remote main")
    git_run(work_dir, "push", "--quiet", str(bare), "HEAD:refs/heads/main")


def assert_no_secret_in_dir(root: Path):
    needle = TOKEN_PREFIX.encode()
    for path in sorted(root.rglob("*")):
        if path.is_file():
            data = path.read_bytes()
            assert needle not in data, f"secret prefix leaked into {path}"


def main():
    parser = common_parser(__doc__)
    parser.add_argument("--git-host", help="host/IP the engine uses to reach the local HTTP git server")
    args = parser.parse_args()
    args.output = args.output.resolve()
    args.output.mkdir(parents=True, exist_ok=False)

    git_host = args.git_host or detect_reachable_host(args.engine)

    with tempfile.TemporaryDirectory(prefix="dagger-rust-git-auth-") as tmp_str:
        tmp = Path(tmp_str)
        srv_root = tmp / "srv"
        dep_work = tmp / "dep-work"
        bare = init_private_dep_repo(srv_root, dep_work)

        tok1 = f"{TOKEN_PREFIX}first-111"
        tok2 = f"{TOKEN_PREFIX}second-222"
        tok3 = f"{TOKEN_PREFIX}third-333"
        tok4 = f"{TOKEN_PREFIX}fourth-444"
        server = AuthGitServer(srv_root, "x-access-token", tok1)
        try:
            dep_url = f"http://{git_host}:{server.port}/private-math.git"
            print(f"Local authenticated git server at {dep_url}", flush=True)

            inspected = args.output / "inspected-module"
            copy_module(MODULE_ROOT, inspected, inject_main='''
  pub gitAuthPlan(ws: Workspace!): Directory! {
    planned(projectSource(ws), "test").built.directory("/rec/actions")
  }
''')

            project = tmp / "project"
            project.mkdir()
            ws = TestWorkspace(project, args.cli, args.engine, args.output, module=inspected, identity="git-auth", timeout=900)
            ws.init_git()
            ws.write_files({
                ".gitignore": "/target\n",
                "Cargo.toml": '[workspace]\nmembers = ["helper", "app"]\nresolver = "2"\n',
                "helper/Cargo.toml": '[package]\nname = "helper"\nversion = "0.1.0"\nedition = "2021"\n',
                "helper/src/lib.rs": 'pub fn two() -> u32 { 2 }\n#[test]\nfn helper_ok() { assert_eq!(two(), 2); }\n',
                "app/Cargo.toml": (
                    '[package]\nname = "app"\nversion = "0.1.0"\nedition = "2021"\n\n'
                    '[dependencies]\n'
                    'helper = { path = "../helper" }\n'
                    f'private-math = {{ git = "{dep_url}", branch = "main" }}\n'
                ),
                "app/build.rs": f'''use std::path::Path;
fn main() {{
    assert!(!Path::new("/run/secrets/git-credentials").exists(), "git secret mounted in workspace build.rs");
    assert!(!Path::new("/tmp/git-auth-home").exists(), "git auth home leaked to workspace build.rs");
    assert!(!Path::new("/tmp/git-credential-dagger").exists(), "git helper symlink leaked to workspace build.rs");
    for (k, v) in std::env::vars() {{
        assert!(!k.contains("{TOKEN_PREFIX}") && !v.contains("{TOKEN_PREFIX}"), "secret leaked to build.rs env");
    }}
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("bonus.rs"), "pub const BONUS: u32 = 0;\\n").unwrap();
}}
''',
                "app/src/main.rs": (
                    'include!(concat!(env!("OUT_DIR"), "/bonus.rs"));\n'
                    'fn main() {\n'
                    '    println!("{}", private_math::answer() + helper::two() + BONUS);\n'
                    '}\n'
                ),
                "app/tests/verify_auth_isolation.rs": f'''use std::path::Path;

#[test]
fn private_git_dep_works_and_credentials_never_leak() {{
    assert_eq!(private_math::answer() + helper::two(), 42);
    assert!(!Path::new("/run/secrets/git-credentials").exists(), "git secret mounted in test");
    assert!(!Path::new("/tmp/git-auth-home").exists(), "git auth home leaked to test");
    assert!(!Path::new("/tmp/git-credential-dagger").exists(), "git helper symlink leaked to test");
    for (k, v) in std::env::vars() {{
        assert!(!k.contains("{TOKEN_PREFIX}") && !v.contains("{TOKEN_PREFIX}"), "secret leaked to test env");
    }}
    if let Ok(cfg) = std::fs::read_to_string("/root/.gitconfig") {{
        assert!(!cfg.contains("{TOKEN_PREFIX}"), "secret leaked to /root/.gitconfig");
    }}
}}
''',
            })
            ws.configure()

            def creds_env(token: str) -> dict[str, str]:
                return {"TEST_GIT_CREDS": f"http://x-access-token:{token}@{git_host}:{server.port}"}

            def call_rust(label: str, rust_args: list[str], *, token: str | None, expect: bool = True):
                cmd = ["--progress=plain", "-vvv", "api", "call", "rust"]
                extra_env = None
                if token is not None:
                    cmd += ["--git-credentials", "env://TEST_GIT_CREDS"]
                    extra_env = creds_env(token)
                cmd += rust_args
                return ws.dagger(label, *cmd, expect=expect, extra_env=extra_env)

            # 1. Generate Cargo.lock using gitCredentials (verify lockfile contains no credentials).
            lock_export = args.output / "lockfile-patch"
            call_rust("generate-lockfile", ["lockfile", "export", "--path", str(lock_export)], token=tok1)
            generated_lock = (lock_export / "Cargo.lock").read_text()
            assert "private-math" in generated_lock, generated_lock
            assert TOKEN_PREFIX not in generated_lock, "secret leaked into Cargo.lock"
            ws.write("Cargo.lock", generated_lock)
            ws.configure("locked = true")
            print("PASS generate-lockfile", flush=True)

            # 2. Without credentials or with an invalid token, authentication fails cleanly.
            call_rust("no-credentials-fails", ["check"], token=None, expect=False)
            call_rust("wrong-token-fails", ["check"], token=f"{TOKEN_PREFIX}wrong-999", expect=False)
            assert server.rejected > 0, "expected server to reject unauthenticated/wrong-token requests"
            print("PASS auth-enforced", flush=True)

            # 3. Default Cargo (libgit2): inspect plan, assert supported=true and zero leaks in /rec/actions.
            plan_dir = args.output / "plan-libgit2"
            call_rust("export-plan-libgit2", ["git-auth-plan", "export", "--path", str(plan_dir)], token=tok1)
            plan_data = json.loads((plan_dir / "plan.json").read_text())
            assert plan_data["supported"] is True, f"expected supported plan, got {plan_data}"
            assert_no_secret_in_dir(plan_dir)
            print("PASS plan-libgit2-supported-and-clean", flush=True)

            # Run per-crate tests and export binary with tok1.
            _, cold_log = call_rust("libgit2-test-tok1", ["test"], token=tok1)
            cold_trace = trace_steps(cold_log)
            assert ("app", "verify_auth_isolation") in cold_trace["planned_tests"], cold_trace
            bin_path = args.output / "app-bin"
            call_rust("libgit2-binary-tok1", ["binary", "--name", "app", "export", "--path", str(bin_path)], token=tok1)
            assert subprocess.check_output([str(bin_path)], text=True).strip() == "42"
            print("PASS libgit2-test-and-binary-tok1", flush=True)

            # 4. Rotate token (tok1 -> tok2) AND push a new commit to remote main:
            #    fetch re-runs with tok2, while ALL downstream stages hit cache!
            server.rotate_token(tok2)
            push_remote_commit(dep_work, bare)
            _, rot_log = call_rust("libgit2-test-tok2-rotated", ["test"], token=tok2)
            assert server.auth_hits[tok2] > 0, "expected fetch to authenticate with rotated token tok2"
            rot_trace = trace_steps(rot_log)
            assert not rot_trace["compiled"], f"token rotation recompiled crates: {rot_trace}"
            assert not rot_trace["tested"], f"token rotation reran tests: {rot_trace}"
            assert not rot_trace["plan_compiled"], f"token rotation recompiled build scripts: {rot_trace}"
            assert not rot_trace["plan_ran"], f"token rotation reran build scripts: {rot_trace}"
            assert not rot_trace["layers"], f"token rotation invalidated planning layers: {rot_trace}"
            assert rot_trace["preparations"] == 0, f"token rotation invalidated CompileWorkspace: {rot_trace}"
            print("PASS libgit2-token-rotation-zero-recompiles", flush=True)

            # 5. CARGO_NET_GIT_FETCH_WITH_CLI=true (.cargo/config.toml [net] git-fetch-with-cli = true):
            ws.write(".cargo/config.toml", "[net]\ngit-fetch-with-cli = true\n")
            plan_cli_dir = args.output / "plan-cli"
            call_rust("export-plan-cli", ["git-auth-plan", "export", "--path", str(plan_cli_dir)], token=tok2)
            assert json.loads((plan_cli_dir / "plan.json").read_text())["supported"] is True
            assert_no_secret_in_dir(plan_cli_dir)

            call_rust("cli-test-tok2", ["test"], token=tok2)
            server.rotate_token(tok3)
            _, cli_rot_log = call_rust("cli-test-tok3-rotated", ["test"], token=tok3)
            assert server.auth_hits[tok3] > 0, "expected git CLI fetch to authenticate with rotated token tok3"
            cli_rot_trace = trace_steps(cli_rot_log)
            assert not cli_rot_trace["compiled"], f"git-cli token rotation recompiled crates: {cli_rot_trace}"
            assert not cli_rot_trace["tested"], f"git-cli token rotation reran tests: {cli_rot_trace}"
            assert not cli_rot_trace["plan_compiled"], f"git-cli token rotation recompiled build scripts: {cli_rot_trace}"
            assert not cli_rot_trace["plan_ran"], f"git-cli token rotation reran build scripts: {cli_rot_trace}"
            assert not cli_rot_trace["layers"], f"git-cli token rotation invalidated planning: {cli_rot_trace}"
            assert cli_rot_trace["preparations"] == 0, f"git-cli token rotation invalidated CompileWorkspace: {cli_rot_trace}"
            print("PASS git-fetch-with-cli-token-rotation-zero-recompiles", flush=True)

            # 6. Fallback oneCommand path (`perCrate = false`): works without leaking secrets & survives rotation.
            ws.configure("locked = true", "perCrate = false")
            call_rust("fallback-test-tok3", ["test"], token=tok3)
            server.rotate_token(tok4)
            _, fb_rot_log = call_rust("fallback-test-tok4-rotated", ["test"], token=tok4)
            assert server.auth_hits[tok4] > 0, "expected fallback fetch to authenticate with tok4"
            fb_trace = trace_steps(fb_rot_log, require_steps=False)
            assert "deps" not in fb_trace["layers"], f"fallback oneCommand cargo test re-ran after token rotation: {fb_trace}"
            print("PASS fallback-one-command-isolated-and-cached", flush=True)

            print("All git-auth E2E invariants verified!", flush=True)
        finally:
            server.close()


if __name__ == "__main__":
    main()
