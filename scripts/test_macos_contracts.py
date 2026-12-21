"""macOS power-mode contract tests with a fake pmset; opt in with PLOW_TEST_BIN_DIR.

`PLOWS_PMSET` points plows-ctl at a fake that keeps its state in a file and
records every write, so these run on any Unix host (CI runs them on Linux and
both macOS runners). The fake never touches the real power settings.
On macOS, a smoke test also runs the real read-only commands.
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

FAKE_PMSET = r'''#!/bin/sh
state="$PLOW_FAKE_STATE"
if [ "$1" = "-g" ] && [ -z "$2" ]; then
  echo "System-wide power settings:"
  echo "Currently in use:"
  echo " standby              1"
  echo " lowpowermode         0"
  echo " powermode            $(cat "$state")"
  exit 0
fi
if [ "$1" = "-g" ] && [ "$2" = "cap" ]; then
  echo "Capabilities for AC Power:"
  echo " displaysleep"
  [ -n "$PLOW_FAKE_HIGH" ] && echo " highpowermode"
  exit 0
fi
echo "$*" >> "$PLOW_FAKE_WRITES"
if [ -n "$PLOW_FAKE_DENY" ]; then echo "pmset: must be run as root" >&2; exit 1; fi
if [ "$1" = "-a" ] && [ "$2" = "powermode" ]; then echo "$3" > "$state"; exit 0; fi
exit 2
'''


@unittest.skipUnless(os.name == 'posix' and os.environ.get('PLOW_TEST_BIN_DIR'),
                     'requires a Unix host and PLOW_TEST_BIN_DIR')
class PowerModeContractTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='plow-pmset-contract-')
        root = Path(self.temp.name)
        self.state, self.writes = root / 'state', root / 'writes'
        self.state.write_text('0\n')
        fake = root / 'pmset'
        fake.write_text(FAKE_PMSET)
        fake.chmod(0o755)
        self.ctl = str(Path(os.environ['PLOW_TEST_BIN_DIR']).resolve() / 'plows-ctl')
        self.env = {**os.environ, 'PLOWS_PMSET': str(fake), 'PLOW_FAKE_STATE': str(self.state),
                    'PLOW_FAKE_WRITES': str(self.writes)}

    def tearDown(self):
        self.temp.cleanup()

    def run_ctl(self, *args, request=None, env=None):
        return subprocess.run([self.ctl, *args], input=json.dumps(request) if request else None,
                              capture_output=True, text=True, env={**self.env, **(env or {})},
                              timeout=60)

    def test_capabilities_report_the_power_mode_and_profiles(self):
        result = self.run_ctl('capabilities', '--format', 'json')
        self.assertEqual(result.returncode, 0, result.stderr)
        caps = json.loads(result.stdout)
        self.assertEqual(caps['contract_version'], 3)
        self.assertEqual(caps['system'], {'mechanism': 'pmset', 'power_mode': 'automatic',
                                          'power_modes': ['automatic', 'low'], 'settable': True})
        self.assertEqual(caps['profiles']['power-saving']['settings']['system'], {'power_mode': 'low'})
        self.assertEqual(caps['profiles']['performance']['settings']['system'],
                         {'power_mode': 'automatic'})
        self.assertFalse(self.writes.exists())

    def test_high_power_macs_resolve_performance_to_high(self):
        result = self.run_ctl('capabilities', '--format', 'json', env={'PLOW_FAKE_HIGH': '1'})
        caps = json.loads(result.stdout)
        self.assertIn('high', caps['system']['power_modes'])
        self.assertEqual(caps['profiles']['performance']['settings']['system'], {'power_mode': 'high'})

    def test_dry_run_never_writes(self):
        result = self.run_ctl('apply', '--dry-run', '--format', 'json',
                              request={'profile': 'power-saving'})
        self.assertIn(result.returncode, (0, 2), result.stderr)
        report = json.loads(result.stdout)
        planned = [o for o in report['applied'] if o['target'] == 'system']
        self.assertEqual(planned[0]['status'], 'planned')
        self.assertFalse(self.writes.exists())

    def test_apply_writes_once_and_reads_back(self):
        result = self.run_ctl('apply', '--format', 'json', request={'profile': 'power-saving'})
        report = json.loads(result.stdout)
        [applied] = [o for o in report['applied'] if o['target'] == 'system']
        self.assertEqual((applied['status'], applied['actual']), ('applied', 'low'))
        self.assertEqual(self.writes.read_text(), '-a powermode 1\n')
        self.assertEqual(report['actual']['system']['power_mode'], 'low')
        # Re-asserting the same state writes nothing.
        again = json.loads(self.run_ctl('apply', '--format', 'json',
                                        request={'profile': 'power-saving'}).stdout)
        self.assertTrue(any(o['target'] == 'system' for o in again['unchanged']))
        self.assertEqual(self.writes.read_text(), '-a powermode 1\n')

    def test_unoffered_mode_is_refused_without_writing(self):
        result = self.run_ctl('apply', '--format', 'json',
                              request={'settings': {'system': {'power_mode': 'high'}}})
        self.assertEqual(result.returncode, 1)
        self.assertEqual(json.loads(result.stdout)['refused'][0]['target'], 'system')
        self.assertFalse(self.writes.exists())

    def test_permission_failure_is_reported(self):
        result = self.run_ctl('macos', 'set-power-mode', 'low', '--format', 'json',
                              env={'PLOW_FAKE_DENY': '1'})
        self.assertNotEqual(result.returncode, 0)
        [failed] = json.loads(result.stdout)['failed']
        self.assertIn('must be run as root', failed['reason'])
        self.assertEqual(self.state.read_text().strip(), '0')

    def test_power_mode_command(self):
        result = self.run_ctl('macos', 'power-mode', '--format', 'json')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout)['power_mode'], 'automatic')


@unittest.skipUnless(sys.platform == 'darwin' and os.environ.get('PLOW_TEST_BIN_DIR'),
                     'requires macOS and PLOW_TEST_BIN_DIR')
class MacosSmokeTests(unittest.TestCase):
    """Real read-only commands on the runner: no crash, valid JSON, no writes."""

    def setUp(self):
        self.bins = Path(os.environ['PLOW_TEST_BIN_DIR']).resolve()

    def run_bin(self, *args):
        result = subprocess.run([str(self.bins / args[0]), *args[1:]], capture_output=True,
                                text=True, timeout=120)
        self.assertGreaterEqual(result.returncode, 0, f'killed by a signal: {result.stderr}')
        self.assertNotIn('panicked', result.stderr)
        return result

    def test_capabilities_and_power_mode_read(self):
        result = self.run_bin('plows-ctl', 'capabilities', '--format', 'json')
        self.assertEqual(result.returncode, 0, result.stderr)
        caps = json.loads(result.stdout)
        self.assertEqual(caps['contract_version'], 3)
        self.assertIn('system', caps)
        for gpu in caps['gpus']:
            self.assertFalse(gpu['power_limit_settable'])

    def test_list_and_vendor_info(self):
        result = self.run_bin('plows-ctl', 'list', '--format', 'json')
        if result.returncode == 0:
            for gpu in json.loads(result.stdout):
                if gpu['vendor'] == 'apple':
                    self.assertEqual(gpu['memory_total'], 'N/A', 'unified RAM is not VRAM')
        if os.uname().machine == 'arm64':
            info = self.run_bin('plows-ctl', 'apple', 'info', '--format', 'json')
            if info.returncode == 0:
                data = json.loads(info.stdout)
                self.assertIn('gpu_processes', data)
                self.assertIn('shared_memory_in_use_bytes', data['gpu'])
                self.assertTrue(data['driver_version'])


if __name__ == '__main__':
    unittest.main()
