import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

HELPER = Path(__file__).resolve().parents[2] / "deploy/host-bootstrap.py"


class HostBootstrapTests(unittest.TestCase):
    def test_host_bundle_files_are_private_and_paths_cannot_escape(self):
        spec = importlib.util.spec_from_file_location("host_bootstrap", HELPER)
        helper = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(helper)
        bundle = {"config": {"database": "/var/lib/scc/catalog.sqlite", "listen": "0.0.0.0:8080"},
                  "files": {"auth/client.token": "private-token"}, "environment": {"AWS_CONFIG_FILE": "/run/catalog/aws-config"}}
        with tempfile.TemporaryDirectory() as temporary, patch.object(helper.os, "chown"), patch.object(helper.os, "fchown"):
            root = Path(temporary) / "runtime"
            helper.materialize(bundle, root)
            self.assertEqual((root / "auth/client.token").stat().st_mode & 0o777, 0o640)
            self.assertEqual((root / "container.env").stat().st_mode & 0o777, 0o600)
            self.assertEqual(json.loads((root / "service.json").read_text()), bundle["config"])
            for name in ["../outside", "/absolute"]:
                with self.assertRaises(ValueError):
                    helper.materialize({**bundle, "files": {name: "secret"}}, root)
            self.assertFalse((Path(temporary) / "outside").exists())
