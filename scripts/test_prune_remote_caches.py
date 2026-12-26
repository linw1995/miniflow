import io
import unittest
import urllib.error

import prune_remote_caches as prc


class FakeClient:
    def __init__(self, caches, errors=None):
        self.caches = caches
        self.errors = errors or {}
        self.deleted = []

    def list_caches(self):
        if "list" in self.errors:
            raise self.errors["list"]
        return list(self.caches)

    def delete_cache(self, cache_id):
        if cache_id in self.errors:
            raise self.errors[cache_id]
        self.deleted.append(cache_id)


class PruneRemoteCachesTests(unittest.TestCase):
    def test_rule_deletes_superseded_and_duplicate_keys(self):
        caches = [
            {
                "id": 1,
                "key": "coverage-packaged-v6-Linux-X64-old",
                "ref": "refs/heads/main",
                "created_at": "2026-12-25T00:00:00Z",
                "size_in_bytes": 1000,
            },
            {
                "id": 2,
                "key": "coverage-packaged-v6-Linux-X64-new",
                "ref": "refs/pull/410/merge",
                "created_at": "2026-12-26T02:00:00Z",
                "size_in_bytes": 1000,
            },
            {
                "id": 3,
                "key": "coverage-packaged-v6-Linux-X64-new",
                "ref": "refs/heads/main",
                "created_at": "2026-12-26T01:00:00Z",
                "size_in_bytes": 1000,
            },
            {
                "id": 4,
                "key": "nix-store-Linux-X64-environment-abc",
                "ref": "refs/heads/main",
                "created_at": "2026-12-24T00:00:00Z",
                "size_in_bytes": 2000,
            },
        ]
        victims = prc.select_caches_to_delete(
            caches,
            rules=[("coverage-packaged-v6-Linux-X64-", "coverage-packaged-v6-Linux-X64-new")],
        )
        # Keep id=3 (refs/heads/main exact match), delete PR duplicate id=2 then old main id=1, ignore nix id=4.
        self.assertEqual([c["id"] for c in victims], [2, 1])

    def test_rule_deletes_all_matching_when_new_key_not_saved_yet(self):
        caches = [
            {
                "id": 10,
                "key": "chat-web-cargo-v1-Linux-X64-old",
                "ref": "refs/heads/main",
                "created_at": "2026-12-25T00:00:00Z",
                "size_in_bytes": 1048576,
            },
            {
                "id": 11,
                "key": "chat-web-cargo-v1-Linux-X64-older",
                "ref": "refs/heads/main",
                "created_at": "2026-12-24T00:00:00Z",
                "size_in_bytes": 2097152,
            },
        ]
        victims = prc.select_caches_to_delete(
            caches,
            rules=[("chat-web-cargo-v1-Linux-X64-", "chat-web-cargo-v1-Linux-X64-brand-new")],
        )
        self.assertEqual([c["id"] for c in victims], [11, 10])

    def test_keep_latest_retains_newest_main_entries(self):
        caches = [
            {
                "id": 1,
                "key": "nix-store-Linux-X64-environment-old",
                "ref": "refs/heads/main",
                "created_at": "2026-12-20T00:00:00Z",
                "size_in_bytes": 100,
            },
            {
                "id": 2,
                "key": "nix-store-Linux-X64-environment-new",
                "ref": "refs/heads/main",
                "created_at": "2026-12-25T00:00:00Z",
                "size_in_bytes": 100,
            },
            {
                "id": 3,
                "key": "nix-store-Linux-X64-environment-pr",
                "ref": "refs/pull/99/merge",
                "created_at": "2026-12-26T00:00:00Z",
                "size_in_bytes": 100,
            },
        ]
        victims = prc.select_caches_to_delete(
            caches,
            keep_latest=[("nix-store-Linux-X64-environment-", 1)],
        )
        # Prefers main newest (id=2); deletes PR copy (id=3) and older main copy (id=1).
        self.assertEqual({c["id"] for c in victims}, {1, 3})

    def test_prune_handles_404_and_stops_on_403_without_failing(self):
        caches = [
            {
                "id": 1,
                "key": "planning-v3-Linux-X64-a",
                "ref": "refs/heads/main",
                "created_at": "2026-12-24T00:00:00Z",
                "size_in_bytes": 1048576,
            },
            {
                "id": 2,
                "key": "planning-v3-Linux-X64-b",
                "ref": "refs/heads/main",
                "created_at": "2026-12-25T00:00:00Z",
                "size_in_bytes": 1048576,
            },
            {
                "id": 3,
                "key": "planning-v3-Linux-X64-c",
                "ref": "refs/heads/main",
                "created_at": "2026-12-26T00:00:00Z",
                "size_in_bytes": 1048576,
            },
        ]
        client = FakeClient(
            caches,
            errors={
                1: urllib.error.HTTPError("http://x", 404, "Not Found", {}, None),
                2: urllib.error.HTTPError("http://x", 403, "Forbidden", {}, None),
            },
        )
        out, err = io.StringIO(), io.StringIO()
        deleted, freed = prc.prune_remote_caches(
            client,
            rules=[("planning-v3-Linux-X64-", "planning-v3-Linux-X64-new")],
            stream=out,
            err_stream=err,
        )
        self.assertEqual((deleted, freed), (0, 0))
        self.assertEqual(client.deleted, [])
        self.assertIn("HTTP 403", err.getvalue())

    def test_parse_helpers_reject_invalid_specs(self):
        self.assertEqual(prc.parse_rule("a-=a-1"), ("a-", "a-1"))
        self.assertEqual(prc.parse_keep_latest("a-=1"), ("a-", 1))
        with self.assertRaises(ValueError):
            prc.parse_rule("missing-equals")
        with self.assertRaises(ValueError):
            prc.parse_rule("=empty-prefix")
        with self.assertRaises(ValueError):
            prc.parse_keep_latest("a-=-1")


if __name__ == "__main__":
    unittest.main()
