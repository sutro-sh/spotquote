import asyncio
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from spotquote import CatalogClient, CatalogError, FetchOptions

FAKE = r'''#!/usr/bin/env python3
import json, os, pathlib, sys, time
args = sys.argv[1:]
catalog = pathlib.Path(args[args.index('--output') + 1])
catalog.write_text(json.dumps({'kind':'provider_started','data':{'args':args,'profile':os.environ.get('AWS_PROFILE')}})+'\n')
mode = os.environ.get('SCC_TEST_MODE', 'success')
if mode == 'hang':
    catalog.with_suffix('.pid').write_text(str(os.getpid()))
    time.sleep(60)
if mode == 'fail':
    print('AWS Pricing permission denied', file=sys.stderr)
    sys.exit(2)
if mode != 'incomplete':
    with catalog.open('a') as f:
        f.write(json.dumps({'kind':'run_finished','data':[{'provider':'aws','status':'complete'}]})+'\n')
if '--skypilot-output' in args:
    pathlib.Path(args[args.index('--skypilot-output')+1]).write_text(json.dumps({'ordered':[{'infra':'nebius/eu-north1','instance_type':'gpu-h200-sxm_1gpu-16vcpu-200gb','use_spot':True}]}))
print('Fetch finished', file=sys.stderr)
'''


class ApiTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.binary = self.root / 'fake spotquote'
        self.binary.write_text(FAKE)
        self.binary.chmod(0o755)
        self.client = CatalogClient(executable=self.binary)
        self.env = patch.dict(os.environ, {'AWS_PROFILE':'fixture-profile','SCC_TEST_MODE':'success'})
        self.env.start()

    def tearDown(self):
        self.env.stop()
        self.temp.cleanup()

    def test_fetch_preserves_files_and_inherits_profile(self):
        options = FetchOptions(providers=['aws','nebius'], spot_only=True, max_gpu_hour=3)
        result = self.client.fetch(['H100:1','H200:1'], output_dir=self.root, skypilot=True, options=options)
        self.assertTrue(result.catalog_path.exists())
        self.assertTrue(result.skypilot_path.exists())
        first = next(result.iter_events())['data']
        self.assertEqual(first['profile'], 'fixture-profile')
        args = first['args']
        self.assertEqual(args[args.index('--gpu')+1:args.index('--gpu')+3], ['H100:1','H200:1'])
        self.assertEqual(args[args.index('--providers')+1], 'aws,nebius')
        self.assertIn('--skypilot-spot-only', args)
        self.assertEqual(result.resources()['ordered'][0]['use_spot'], True)
        second = self.client.fetch(output_dir=self.root)
        self.assertNotEqual(result.catalog_path, second.catalog_path)
        self.assertEqual(next(second.iter_events())['data']['args'][1], 'all')
        with self.assertRaises(ValueError):
            second.resources()

    def test_profile_override_and_spaces_are_passed_as_arguments(self):
        client = CatalogClient(executable=self.binary, aws_profile='explicit-profile', config=self.root/'config with spaces.json')
        result = client.fetch(['H100:1'], output_dir=self.root)
        args = next(result.iter_events())['data']['args']
        self.assertEqual(args[args.index('--config')+1], str(self.root/'config with spaces.json'))
        self.assertEqual(args[args.index('--aws-profile')+1], 'explicit-profile')

    def test_failure_retains_raw_output_and_exposes_diagnostic(self):
        with patch.dict(os.environ, {'SCC_TEST_MODE':'fail'}):
            with self.assertRaises(CatalogError) as caught:
                self.client.fetch(['H100:1'], output_dir=self.root, skypilot=True)
        error = caught.exception
        self.assertEqual(error.returncode, 2)
        self.assertIn('permission denied', error.stderr)
        self.assertTrue(error.catalog_path.exists())
        self.assertFalse(error.skypilot_path.exists())

    def test_incomplete_zero_exit_is_not_returned_as_success(self):
        with patch.dict(os.environ, {'SCC_TEST_MODE':'incomplete'}):
            with self.assertRaises(CatalogError):
                self.client.fetch(output_dir=self.root)

    def test_timeout_kills_collector_and_retains_partial_data(self):
        with patch.dict(os.environ, {'SCC_TEST_MODE':'hang'}):
            with self.assertRaises(CatalogError) as caught:
                self.client.fetch(output_dir=self.root, timeout=0.3)
        self.assertTrue(caught.exception.timed_out)
        pid = int(caught.exception.catalog_path.with_suffix('.pid').read_text())
        with self.assertRaises(ProcessLookupError):
            os.kill(pid, 0)

    def test_resources_helper_returns_dict_and_cleans_temporary_files(self):
        recorded = []
        prepare = self.client._prepare
        def capture(*args):
            result = prepare(*args)
            recorded.append(result[1])
            return result
        with patch.object(CatalogClient, '_prepare', side_effect=capture):
            resources = self.client.fetch_resources(['H100:1','H200:1'])
        self.assertEqual(len(resources['ordered']), 1)
        self.assertFalse(recorded[0].parent.exists())

    def test_missing_binary_and_invalid_option_combinations_fail_before_fetch(self):
        with self.assertRaisesRegex(FileNotFoundError, 'cargo install'):
            CatalogClient(executable=self.root/'missing').fetch(output_dir=self.root)
        with self.assertRaises(ValueError):
            self.client.fetch(['H100:1'], options=FetchOptions(selection='all'))
        with self.assertRaises(ValueError):
            self.client.fetch(options=FetchOptions(spot_only=True))
        with self.assertRaises(ValueError):
            self.client.fetch(options=FetchOptions(providers=[]))

    def test_async_success_timeout_and_cancellation(self):
        async def check():
            resources = await self.client.fetch_resources_async(['H100:1'])
            self.assertEqual(len(resources['ordered']), 1)
            with patch.dict(os.environ, {'SCC_TEST_MODE':'hang'}):
                with self.assertRaises(CatalogError) as caught:
                    await self.client.fetch_async(output_dir=self.root/'timeout', timeout=0.3)
                self.assertTrue(caught.exception.timed_out)
                task = asyncio.create_task(self.client.fetch_async(output_dir=self.root/'cancel'))
                for _ in range(200):
                    pids = list((self.root/'cancel').glob('*.pid'))
                    if pids:
                        break
                    await asyncio.sleep(0.01)
                self.assertTrue(pids, 'collector did not start')
                pid = int(pids[0].read_text())
                task.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await task
                with self.assertRaises(ProcessLookupError):
                    os.kill(pid, 0)
        asyncio.run(check())


if __name__ == '__main__':
    unittest.main()
