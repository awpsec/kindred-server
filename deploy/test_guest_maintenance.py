"""Offline coverage of independent provider updates in the guest worker."""
import importlib.util
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('maintenance', Path(__file__).with_name('guest-maintenance.py'))
m = importlib.util.module_from_spec(spec); spec.loader.exec_module(m)


class Worker(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(); self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.enterContext(patch.object(m, 'ROOT', self.root))
        self.log = (self.root / 'packages.log').open('wb+'); self.addCleanup(self.log.close)
        self.details = []

    def report(self, detail):
        self.details.append(detail)

    def script(self, name, body):
        path = self.root / name; path.write_text('#!/bin/sh\n' + body + '\n'); path.chmod(0o755)
        return path

    def test_failure_reason_is_the_last_error_line_without_credentials_or_controls(self):
        self.log.write(b'Get:1 https://deb.example/ stable InRelease\n\x1b[31mE: Failed to fetch https://user:secret@repo.example/dists 503\x1b[0m\nHint: retry later\n')
        reason = m.failure_reason(self.log, 0)
        self.assertEqual(reason, 'E: Failed to fetch https://repo.example/dists 503')
        self.log.write(b'x' * 5000 + b' error\n')
        self.assertLessEqual(len(m.failure_reason(self.log, 0)), 240)

    def test_each_step_records_its_own_version_and_failure(self):
        items = []
        state = {'version': '0.171.0'}
        ok = self.script('ok', 'echo installing; exit 0')
        self.assertTrue(m.step(items, 'codex', self.log, self.report, [ok], 5, lambda: state['version']))
        versions = iter(['0.171.0', '0.175.0'])  # before and after this step
        self.assertTrue(m.step(items, 'codex', self.log, self.report, [ok], 5, lambda: next(versions)))
        broken = self.script('broken', 'echo "Traceback"; echo "ValueError: Official Codex asset digest did not match"; exit 1')
        self.assertFalse(m.step(items, 'claude', self.log, self.report, [broken], 5, lambda: '2.1.300'))
        slow = self.script('slow', 'sleep 5')
        self.assertFalse(m.step(items, 'kimi', self.log, self.report, [slow], .3))
        self.assertEqual(items, [
            {'id': 'codex', 'status': 'current', 'version': '0.171.0'},
            {'id': 'codex', 'status': 'updated', 'version': '0.175.0'},
            {'id': 'claude', 'status': 'failed', 'version': '2.1.300', 'error': 'ValueError: Official Codex asset digest did not match'},
            {'id': 'kimi', 'status': 'failed', 'error': 'Kimi did not finish updating in time.'}])
        self.assertIn('Updating Claude Code…', self.details)

    def test_one_provider_failure_does_not_block_the_others(self):
        calls = []
        def step(items, name, log, report, command, timeout, version=lambda: ''):
            calls.append(name); items.append({'id': name, 'status': 'failed' if name == 'codex' else 'updated'})
            return name != 'codex'
        bridge = self.root / 'provider-cli.py'
        with patch.object(m, 'step', step), patch.object(m, 'BRIDGE', bridge), \
             patch.dict(m.__dict__, {'PROVIDER_BRIDGE': 'bridge', 'PROVIDER_LOGIN': 'login', 'PROVIDER_CONNECTORS': 'connectors', 'CODEX_DOWNLOADER': '', 'CODEX_CHECKER': '', 'HARNESS_UPDATER': ''}):
            items = []
            m.update_providers(items, self.log, self.report)
        self.assertEqual(calls, ['codex', 'claude', 'kimi', 'network'])
        self.assertEqual([item['id'] for item in items], ['codex', 'claude', 'kimi'])
        self.assertEqual(bridge.read_text(), 'bridge')
        self.assertEqual((self.root / 'provider-login.py').read_text(), 'login')
        self.assertEqual((self.root / 'provider-login.py').stat().st_mode & 0o777, 0o755)
        self.assertEqual((self.root / 'provider-connectors.py').read_text(), 'connectors')
        self.assertEqual((self.root / 'provider-connectors.py').stat().st_mode & 0o777, 0o644)

    def test_linux_reports_changed_packages_and_a_readable_failure(self):
        outputs = iter([(0, b'Hit:1 stable\n'), (0, b'12 upgraded, 1 newly installed, 0 to remove and 0 not upgraded.\n')])
        def apt(arguments, log):
            code, text = next(outputs); log.write(text); log.flush(); return code
        with patch.object(m, 'apt', apt):
            items = []; m.update_linux(items, self.log, self.report)
        self.assertEqual(items, [{'id': 'linux', 'status': 'updated', 'version': '13 packages'}])
        outputs = iter([(100, b'Err:3 https://user:pw@repo.example stable InRelease\nE: Failed to fetch https://user:pw@repo.example/InRelease 403 Forbidden\n')])
        with patch.object(m, 'apt', apt):
            items = []
            with self.assertRaisesRegex(RuntimeError, 'index update failed: E: Failed to fetch https://repo.example/InRelease 403'):
                m.update_linux(items, self.log, self.report)
        self.assertEqual(items[0]['status'], 'failed')
        self.assertNotIn('pw', items[0]['error'])


if __name__ == '__main__':
    unittest.main()
