#!/usr/bin/env python3
"""Prune superseded GitHub Actions caches to keep repository cache usage within budget."""

import argparse
import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request


def parse_rule(spec):
    if "=" not in spec:
        raise ValueError(f"Expected PREFIX=KEEP_KEY, got: {spec!r}")
    prefix, keep_key = spec.split("=", 1)
    if not prefix:
        raise ValueError(f"Cache rule prefix must be non-empty: {spec!r}")
    return prefix, keep_key


def parse_keep_latest(spec):
    if "=" not in spec:
        raise ValueError(f"Expected PREFIX=COUNT, got: {spec!r}")
    prefix, count_text = spec.split("=", 1)
    if not prefix:
        raise ValueError(f"Keep-latest prefix must be non-empty: {spec!r}")
    count = int(count_text)
    if count < 0:
        raise ValueError(f"Keep-latest count must be non-negative: {spec!r}")
    return prefix, count


def _cache_sort_key(cache):
    return (
        1 if cache.get("ref") == "refs/heads/main" else 0,
        cache.get("created_at") or "",
        int(cache.get("id") or 0),
    )


def select_caches_to_delete(caches, rules=(), keep_latest=()):
    """Return superseded cache entries to delete, deduplicated by cache id."""
    by_id = {}

    for prefix, keep_key in rules:
        matching = [c for c in caches if (c.get("key") or "").startswith(prefix)]
        exact = sorted(
            [c for c in matching if c.get("key") == keep_key],
            key=_cache_sort_key,
            reverse=True,
        )
        # Keep at most one copy of keep_key (preferring refs/heads/main, newest).
        kept_ids = {exact[0]["id"]} if exact else set()
        for cache in matching:
            if cache["id"] not in kept_ids:
                by_id[cache["id"]] = cache

    for prefix, count in keep_latest:
        matching = sorted(
            [c for c in caches if (c.get("key") or "").startswith(prefix)],
            key=_cache_sort_key,
            reverse=True,
        )
        for cache in matching[count:]:
            by_id[cache["id"]] = cache

    return sorted(by_id.values(), key=_cache_sort_key)


class GitHubCacheClient:
    def __init__(self, repo, token, api_url="https://api.github.com"):
        self.repo = repo
        self.token = token
        self.api_url = api_url.rstrip("/")

    def _request(self, method, path):
        url = f"{self.api_url}{path}"
        request = urllib.request.Request(
            url,
            method=method,
            headers={
                "Accept": "application/vnd.github+json",
                "Authorization": f"Bearer {self.token}",
                "X-GitHub-Api-Version": "2022-11-28",
                "User-Agent": "miniflow-ci-cache-gc",
            },
        )
        with urllib.request.urlopen(request, timeout=30) as response:
            body = response.read()
            return response.status, json.loads(body.decode("utf-8")) if body else None

    def list_caches(self):
        caches = []
        page = 1
        while True:
            query = urllib.parse.urlencode({"per_page": 100, "page": page})
            _, payload = self._request("GET", f"/repos/{self.repo}/actions/caches?{query}")
            batch = (payload or {}).get("actions_caches") or []
            caches.extend(batch)
            total_count = int((payload or {}).get("total_count") or 0)
            if len(batch) < 100 or (total_count and len(caches) >= total_count):
                break
            page += 1
        return caches

    def delete_cache(self, cache_id):
        self._request("DELETE", f"/repos/{self.repo}/actions/caches/{cache_id}")


def prune_remote_caches(client, rules=(), keep_latest=(), dry_run=False, stream=None, err_stream=None):
    stream = stream or sys.stdout
    err_stream = err_stream or sys.stderr
    try:
        caches = client.list_caches()
    except (urllib.error.URLError, OSError, ValueError) as exc:
        print(f"Warning: unable to list remote Actions caches: {exc}", file=err_stream)
        return 0, 0

    victims = select_caches_to_delete(caches, rules=rules, keep_latest=keep_latest)
    if not victims:
        print("No superseded remote caches to prune.", file=stream)
        return 0, 0

    deleted = 0
    freed_bytes = 0
    for cache in victims:
        cache_id = cache["id"]
        size_bytes = int(cache.get("size_in_bytes") or 0)
        key = cache.get("key") or "<unknown>"
        ref = cache.get("ref") or "<unknown>"
        if dry_run:
            print(
                f"[dry-run] Would delete cache {cache_id} ({size_bytes / 1048576:.1f} MiB, {ref}): {key}",
                file=stream,
            )
            deleted += 1
            freed_bytes += size_bytes
            continue
        try:
            client.delete_cache(cache_id)
            print(
                f"Deleted superseded cache {cache_id} ({size_bytes / 1048576:.1f} MiB, {ref}): {key}",
                file=stream,
            )
            deleted += 1
            freed_bytes += size_bytes
        except urllib.error.HTTPError as exc:
            code = exc.code
            exc.close()
            if code == 404:
                continue
            if code in (401, 403):
                print(
                    f"Warning: skipping remaining remote cache pruning (HTTP {code}).",
                    file=err_stream,
                )
                break
            print(f"Warning: failed to delete cache {cache_id} (HTTP {code}).", file=err_stream)
        except (urllib.error.URLError, OSError) as exc:
            print(f"Warning: failed to delete cache {cache_id}: {exc}", file=err_stream)

    print(
        f"Pruned {deleted} superseded remote caches ({freed_bytes / 1048576:.1f} MiB freed).",
        file=stream,
    )
    return deleted, freed_bytes


def main(argv=None):
    parser = argparse.ArgumentParser(description="Prune superseded GitHub Actions caches.")
    parser.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", ""))
    parser.add_argument("--api-url", default=os.environ.get("GITHUB_API_URL", "https://api.github.com"))
    parser.add_argument(
        "--rule",
        action="append",
        default=[],
        help="PREFIX=KEEP_KEY: delete all caches starting with PREFIX except one copy of KEEP_KEY.",
    )
    parser.add_argument(
        "--keep-latest",
        action="append",
        default=[],
        help="PREFIX=COUNT: keep only the newest COUNT caches starting with PREFIX.",
    )
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args(argv)

    rules = [parse_rule(item) for item in args.rule]
    keep_latest = [parse_keep_latest(item) for item in args.keep_latest]
    if not rules and not keep_latest:
        return 0

    token = os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN") or ""
    if not token or not args.repo:
        print("Skipping remote cache pruning: missing GH_TOKEN/GITHUB_TOKEN or repository.", file=sys.stderr)
        return 0

    client = GitHubCacheClient(args.repo, token, api_url=args.api_url)
    prune_remote_caches(client, rules=rules, keep_latest=keep_latest, dry_run=args.dry_run)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
