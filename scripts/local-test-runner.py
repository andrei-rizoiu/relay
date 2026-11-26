"""Isolate each Cargo test executable from installed services and agent profiles."""
import os
from pathlib import Path
import sys
import tempfile

os.umask(0o077)
root = Path(os.environ["RELAY_BUILD_ROOT"]).resolve(strict=True)
executable = Path(sys.argv[1]).resolve(strict=True)
assert executable.is_relative_to(root / "test-target")
assert executable.stat().st_uid == os.getuid()
executable.chmod(0o700)
profile = Path(tempfile.mkdtemp(dir=root / "test-homes"))
env = os.environ.copy()
for key in list(env):
    if key.startswith(("CODEX_", "CLAUDE_", "AGENT_RELAY_", "RELAY_", "XDG_", "DBUS_")) or key.upper() in (
        "SSL_CERT_DIR", "SSL_CERT_FILE", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"
    ):
        env.pop(key, None)
env.update(
    HOME=str(profile), RUST_MIN_STACK="16777216", TMPDIR=str(root / "temp"),
    XDG_CONFIG_HOME=str(profile / ".config"), XDG_DATA_HOME=str(profile / ".local/share"),
    XDG_CACHE_HOME=str(profile / ".cache"), XDG_RUNTIME_DIR=str(profile / "runtime")
)
(profile / "runtime").mkdir(mode=0o700)
os.execve(executable, sys.argv[1:], env)
