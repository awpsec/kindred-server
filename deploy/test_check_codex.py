"""Readiness must reject damaged packages and helpers that cannot start."""
from pathlib import Path
import runpy
import tempfile
import time
import unittest
import test_download_codex as fixture

checker = runpy.run_path(str(Path(__file__).with_name('check-codex.py')))


class RuntimeCheck(unittest.TestCase):
    def test_every_component_must_be_present_executable_and_correct_architecture(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary); archive = root / 'package.tar.gz'
            fixture.CodexPackage().archive(archive)
            fixture.package.extract(archive, root / 'runtime')
            for name in checker['FILES']:
                path = root / 'runtime' / name; saved = path.read_bytes()
                path.unlink()
                with self.assertRaises((ValueError, FileNotFoundError)): checker['check'](root / 'runtime/bin/codex', execute=False)
                path.write_bytes(saved); path.chmod(0o755)
                if name != 'codex-package.json':
                    path.chmod(0o644)
                    with self.assertRaisesRegex(ValueError, 'not executable'): checker['validate'](root / 'runtime')
                    path.chmod(0o755)
                    path.write_bytes(saved[:18] + b'\xb7\x00' + saved[20:])  # ARM64, not this guest.
                    with self.assertRaisesRegex(ValueError, 'x86_64'): checker['validate'](root / 'runtime')
                    path.write_bytes(saved)

    def test_helpers_must_start_but_their_private_protocol_is_not_probed(self):
        # Codex 0.172 moved its code-mode helper to gRPC; Kindred must not pin it.
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            for name, body in (('ok', 'exit 0'), ('fails', 'exit 3'), ('hangs', 'sleep 10')):
                path = root / name; path.write_text('#!/bin/sh\n' + body + '\n'); path.chmod(0o755)
            checker['starts'](root / 'ok')
            with self.assertRaisesRegex(ValueError, 'failed to start'): checker['starts'](root / 'fails')
            start = time.monotonic()
            with self.assertRaisesRegex(ValueError, 'in time'): checker['starts'](root / 'hangs', timeout=.3)
            self.assertLess(time.monotonic() - start, 3)
            (root / 'noexec').write_text('#!/bin/sh\nexit 0\n')
            with self.assertRaisesRegex(ValueError, 'cannot run'): checker['starts'](root / 'noexec')

    def test_app_server_initialize_is_the_install_time_compatibility_check(self):
        script = r'''#!/usr/bin/env python3
import json,os,sys,time
mode=os.path.basename(sys.argv[0])
assert sys.argv[1:]==['app-server'] and os.environ['CODEX_HOME']==os.getcwd()
request=json.loads(sys.stdin.readline())
assert request['method']=='initialize' and request['params']['capabilities']=={'experimentalApi':True}
if mode=='hang':time.sleep(10)
if mode=='eof':sys.exit(0)
if mode=='garbage':print('not json',flush=True);time.sleep(10)
print(json.dumps({'method':'remoteControl/status/changed','params':{}}),flush=True)
if mode=='error':print(json.dumps({'id':1,'error':{'code':-32600,'message':'unsupported'}}),flush=True)
else:print(json.dumps({'id':1,'result':{'userAgent':'kindred-check/9.9.9'}}),flush=True)
time.sleep(10)
'''
        with tempfile.TemporaryDirectory() as temporary:
            for mode in ('success', 'error', 'garbage', 'eof', 'hang'):
                entry = Path(temporary) / mode; entry.write_text(script); entry.chmod(0o755)
                start = time.monotonic()
                if mode == 'success':
                    checker['initialize_app_server'](entry, timeout=5)
                else:
                    with self.assertRaises(ValueError): checker['initialize_app_server'](entry, timeout=.5)
                self.assertLess(time.monotonic() - start, 3)


if __name__ == '__main__': unittest.main()
