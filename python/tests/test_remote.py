import io
import json
import unittest
from unittest.mock import MagicMock
from urllib.error import HTTPError

from spotquote import RemoteCatalogClient, RemoteCatalogError


class RemoteTests(unittest.TestCase):
    def test_batch_read_sends_scope_and_never_invokes_collector(self):
        client = RemoteCatalogClient("http://catalog:8080", "test-token", "sutro")
        client._opener = MagicMock()
        client._opener.open.return_value.__enter__.return_value.read.return_value = b'{"results":[]}'
        self.assertEqual(client.quotes([{"provider": "aws"}]), {"results": []})
        request = client._opener.open.call_args.args[0]
        self.assertEqual(request.full_url, "http://catalog:8080/v1/quotes")
        self.assertEqual(json.loads(request.data), {"scope": "sutro", "offerings": [{"provider": "aws"}]})

    def test_failed_request_redacts_provider_body(self):
        client = RemoteCatalogClient("http://catalog:8080", "test-token", "sutro")
        client._opener = MagicMock()
        client._opener.open.side_effect = HTTPError("http://catalog", 503, "secret", {}, io.BytesIO(b"secret"))
        with self.assertRaisesRegex(RemoteCatalogError, "Catalog request failed") as error:
            client.status()
        self.assertNotIn("secret", str(error.exception))

    def test_url_cannot_include_credentials_or_redirect_targets(self):
        for url in ["https://token@catalog", "file:///etc/passwd", "https://catalog/path", "https://catalog?token=secret"]:
            with self.assertRaises(ValueError):
                RemoteCatalogClient(url, "test-token", "sutro")
