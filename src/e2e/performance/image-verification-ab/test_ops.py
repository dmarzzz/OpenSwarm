"""Cloud configuration forwarding without creating resources or reading credentials."""
import importlib.util
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest import mock

spec = importlib.util.spec_from_file_location('region_ops', Path(__file__).with_name('ops.py'))
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)


class ProvisionRegion(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def args(self, extra):
        return m.parser().parse_args(['--cloud-root', str(self.root), 'provision', 'imgabregiontest',
                                     '--openswarm', str(self.root), '--ttl', '21600', *extra])

    def test_selected_region_reaches_owned_provisioning_with_same_machine_and_lease(self):
        for extra, expected in (([], 'sfo2'), (['--region', 'lon1'], 'lon1')):
            with self.subTest(region=expected):
                run = SimpleNamespace(id='imgabregiontest')
                cli = mock.Mock()
                cli.lease_and_provision.return_value = run
                cloud = mock.Mock()
                cloud.public_cidr.return_value = '203.0.113.1/32'
                with mock.patch.object(m, 'modules', return_value=(None, cli, cloud, None)):
                    result = m.cmd_provision(self.args(extra))
                self.assertEqual(result['lease'], run.id)
                args = cli.lease_and_provision.call_args.args
                self.assertEqual(args[:2], (self.root.resolve(), run.id))
                self.assertEqual((args[2].region, args[2].size, args[2].ttl),
                                 (expected, 'g-16vcpu-64gb', 21600))
                self.assertEqual(args[2].ssh_cidr, '203.0.113.1/32')

    def test_invalid_region_refuses_before_provider_or_address_lookup(self):
        for value in ('lon1;id', '../lon1', '', 'LON1', 'lon0'):
            with self.subTest(region=value), mock.patch.object(m, 'modules') as modules:
                with self.assertRaisesRegex(m.Refused, '^invalid region identifier$'):
                    m.cmd_provision(self.args(['--region', value]))
                modules.assert_not_called()


if __name__ == '__main__':
    unittest.main()
