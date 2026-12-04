"""Read-only HTTP client. Requests never start local or remote collection."""
from __future__ import annotations

import json
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode, urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener


class RemoteCatalogError(RuntimeError):
    pass


class _NoRedirects(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


class RemoteCatalogClient:
    def __init__(self, url: str, token: str, scope: str, *, timeout: float = 10):
        parsed = urlsplit(url)
        if parsed.scheme not in {"http", "https"} or not parsed.hostname or parsed.username or parsed.password or parsed.query or parsed.fragment or parsed.path not in {"", "/"}:
            raise ValueError("Catalog URL must be an HTTP(S) origin without credentials")
        self.url = url.rstrip("/")
        self.token = token
        self.scope = scope
        self.timeout = timeout
        self._opener = build_opener(_NoRedirects())

    def _request(self, path: str, body: dict | None = None) -> dict:
        request = Request(self.url + path,
                          data=json.dumps(body).encode() if body is not None else None,
                          headers={"Authorization": "Bearer " + self.token, "Content-Type": "application/json"})
        try:
            with self._opener.open(request, timeout=self.timeout) as response:
                payload = response.read(8 * 1024 * 1024 + 1)
                if len(payload) > 8 * 1024 * 1024:
                    raise RemoteCatalogError("Catalog response exceeds size limit")
                return json.loads(payload)
        except (HTTPError, URLError, TimeoutError, ValueError):
            raise RemoteCatalogError("Catalog request failed") from None

    def offerings(self, *, provider: str | None = None, gpu_model: str | None = None,
                  gpu_count: int | None = None, region: str | None = None,
                  spot: bool | None = None, include_stale: bool = False,
                  offset: int = 0, limit: int = 500) -> dict:
        query = {"scope": self.scope, "include_stale": str(include_stale).lower(),
                 "offset": offset, "limit": limit}
        query.update({k: v for k, v in {"provider": provider, "gpu_model": gpu_model,
                      "gpu_count": gpu_count, "region": region}.items() if v is not None})
        if spot is not None:
            query["spot"] = str(spot).lower()
        return self._request("/v1/offerings?" + urlencode(query))

    def quotes(self, offerings: list[dict]) -> dict:
        return self._request("/v1/quotes", {"scope": self.scope, "offerings": offerings})

    def status(self) -> dict:
        return self._request("/v1/status?" + urlencode({"scope": self.scope}))
