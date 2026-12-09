#!/usr/bin/env python3
"""Offline Codex package check. No account, model or bot data.

Checks only what Codex publishes as stable: the package manifest and layout,
that each executable starts on this filesystem, and (before a new runtime is
switched in) the app-server initialize handshake Kindred itself speaks.
Codex's private helper wire protocol is deliberately not probed: it changes
between releases (gRPC since 0.172) and is internal to one verified package.
"""
import json
import os
import re
from pathlib import Path
import select
import shutil
import stat
import subprocess
import sys
import tempfile
import time

FILES = ('bin/codex', 'bin/codex-code-mode-host', 'codex-package.json',
         'codex-path/rg', 'codex-resources/bwrap', 'codex-resources/zsh/bin/zsh')


def optional_zsh_present(root):
    """Absence is optional; links or non-directory ancestors are never absence."""
    leaf = root / FILES[-1]
    path = root
    for part in Path(FILES[-1]).parts:
        path = path / part
        try:
            mode = path.lstat().st_mode
        except FileNotFoundError:
            return False
        if stat.S_ISLNK(mode) or (path != leaf and not stat.S_ISDIR(mode)):
            raise ValueError('Codex runtime has an unsafe optional shell path')
    return True


def validate(root):
    metadata = json.loads((root / 'codex-package.json').read_text())
    version=metadata.get('version','')
    if not re.fullmatch(r'[0-9]+\.[0-9]+\.[0-9]+',version):
        raise ValueError('Unexpected Codex package version')
    # Official 0.163 removed bundled zsh. Older packages must still contain it;
    # validate it when present in newer packages as well.
    zsh_present = optional_zsh_present(root)
    names=FILES if tuple(map(int,version.split('.'))) < (0,163,0) or zsh_present else FILES[:-1]
    exec_server = 'bin/codex-exec-server'
    if 'execServer' in metadata or (root / exec_server).exists() or (root / exec_server).is_symlink():
        if metadata.get('execServer') != exec_server:
            raise ValueError('Unexpected Codex package execServer')
        names = (*names, exec_server)
    for name in names:
        path = root / name
        if not path.is_file() or path.is_symlink():
            raise ValueError('Codex runtime is missing a regular file: ' + name)
        if name != 'codex-package.json':
            with path.open('rb') as stream:
                header = stream.read(64)
            if len(header) != 64 or header[:6] != b'\x7fELF\x02\x01' or header[18:20] != b'\x3e\x00':
                raise ValueError('Expected an x86_64 Linux executable: ' + name)
            if not os.access(path, os.X_OK):
                raise ValueError('Codex runtime file is not executable: ' + name)
    for key, value in {'layoutVersion': 1, 'target': 'x86_64-unknown-linux-musl',
                       'entrypoint': 'bin/codex', 'resourcesDir': 'codex-resources',
                       'pathDir': 'codex-path'}.items():
        if metadata.get(key) != value:
            raise ValueError('Unexpected Codex package ' + key)
    return metadata


def starts(path, timeout=5):
    """The executable loads and exits cleanly here: catches noexec mounts,
    damaged binaries and missing loaders without speaking any private protocol."""
    try:
        result = subprocess.run([str(path), '--help'], stdin=subprocess.DEVNULL,
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                env={'PATH': '/usr/bin:/bin', 'NO_COLOR': '1'}, timeout=timeout)
    except subprocess.TimeoutExpired:
        raise ValueError('Codex helper did not start in time: ' + path.name) from None
    except OSError:
        raise ValueError('Codex helper cannot run on this computer: ' + path.name) from None
    if result.returncode:
        raise ValueError('Codex helper failed to start: ' + path.name)


def initialize_app_server(entry, timeout=15):
    """Complete app-server initialize in a throwaway home: the interface Kindred uses."""
    deadline = time.monotonic() + timeout
    with tempfile.TemporaryDirectory(prefix='kindred-codex-check-') as home:
        environment = {'PATH': '/usr/bin:/bin', 'HOME': home, 'CODEX_HOME': home, 'NO_COLOR': '1'}
        with subprocess.Popen([str(entry), 'app-server'], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.DEVNULL, env=environment, cwd=home, bufsize=0) as child:
            try:
                request = {'id': 1, 'method': 'initialize', 'params': {
                    'clientInfo': {'name': 'kindred-check', 'title': 'Kindred', 'version': '0'},
                    'capabilities': {'experimentalApi': True}}}
                child.stdin.write(json.dumps(request).encode() + b'\n')
                child.stdin.flush()
                buffer = bytearray()
                while True:
                    while b'\n' not in buffer:
                        remaining = deadline - time.monotonic()
                        if remaining <= 0 or not select.select([child.stdout], [], [], remaining)[0]:
                            raise ValueError('Codex app-server did not answer initialize')
                        block = os.read(child.stdout.fileno(), 65536)
                        if not block:
                            raise ValueError('Codex app-server stopped before initialize completed')
                        buffer.extend(block)
                        if len(buffer) > 1024 * 1024:
                            raise ValueError('Codex app-server sent an oversized frame')
                    line, _, rest = bytes(buffer).partition(b'\n')
                    buffer = bytearray(rest)
                    try:
                        frame = json.loads(line)
                    except ValueError:
                        raise ValueError('Codex app-server sent an invalid frame') from None
                    if frame.get('id') != 1:
                        continue  # Notifications may precede the response.
                    if not isinstance(frame.get('result', {}).get('userAgent'), str):
                        raise ValueError('Codex app-server rejected initialize')
                    return
            finally:
                child.kill()
                child.wait()


def check(entry, execute=True, handshake=False):
    entry = Path(shutil.which(str(entry)) or entry).resolve(strict=True)
    root = entry.parent.parent
    metadata = validate(root)
    if entry != root / 'bin/codex':
        raise ValueError('Codex entrypoint is outside its complete runtime package')
    if execute:
        result = subprocess.run([str(entry), '--version'], stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=3, check=True)
        if result.stdout.decode().strip() != 'codex-cli ' + metadata.get('version', ''):
            raise ValueError('Codex executable and package versions differ')
        starts(root / 'bin/codex-code-mode-host')
        if metadata.get('execServer'):
            starts(root / metadata['execServer'])
        if handshake:
            initialize_app_server(entry)


if __name__ == '__main__':
    try:
        check(sys.argv[1], execute='--files-only' not in sys.argv[2:])
    except Exception:
        # Never expose provider output, environment values or private paths.
        print('Codex tool runtime is incomplete or failed its offline check. Repair the complete guest Codex package; sign-in alone cannot fix this.', file=sys.stderr)
        sys.exit(78)
