#!/usr/bin/env python3
"""Fail closed unless the release tag is a merged PR whose checks covered its tree, and has release assets."""
import argparse
import json
import os
import re
import subprocess
import sys

REQUIRED_JOBS = {'rust · fmt · clippy', 'rust · test', 'node · typescript · docs'}


def api(path):
    return json.loads(subprocess.check_output(['gh', 'api', path], text=True))


def pr_checks_passed(repo, sha, get=api):
    # The tagged commit must be one merged PR whose head has the same tree, so the PR's CI tested exactly it.
    prs = [p for p in get(f'repos/{repo}/commits/{sha}/pulls') if p.get('merged_at') and p.get('merge_commit_sha') == sha]
    if len(prs) != 1:
        return False
    head = prs[0]['head']['sha']
    tree = lambda commit: get(f'repos/{repo}/git/commits/{commit}')['tree']['sha']
    if tree(sha) != tree(head):
        return False
    runs = get(f'repos/{repo}/commits/{head}/check-runs?per_page=100')['check_runs']
    # The latest Actions run of each required job decides.
    latest = {}
    for run in sorted((r for r in runs if r['app']['slug'] == 'github-actions'), key=lambda r: r['id']):
        latest[run['name']] = run
    return all(n in latest and latest[n]['conclusion'] == 'success' for n in REQUIRED_JOBS)


def check_assets(release, tag):
    if release['draft'] or release['prerelease'] or release['tag_name'] != tag:
        return False
    v = tag[1:]
    names = {a['name'] for a in release['assets'] if a['state'] == 'uploaded'}
    expected = {f'bobby-browser-{v}-{platform}.{ext}' for platform, ext in [
        ('linux-x64', 'tar.gz'), ('linux-arm64', 'tar.gz'), ('macos-arm64', 'tar.gz'),
        ('macos-x64', 'tar.gz'), ('windows-x64', 'zip')]}
    expected |= {f'bobby-browser-docs-{tag}.tar.gz', f'bobby-browser-docs-{tag}.tar.gz.sha256'}
    return expected <= names


def tag_commit(repo, tag, get=api):
    obj = get(f'repos/{repo}/git/ref/tags/{tag}')['object']
    # Annotated tags may point to another annotated tag. Bound traversal.
    for _ in range(10):
        if obj['type'] == 'commit':
            return obj['sha']
        if obj['type'] != 'tag':
            break
        obj = get(f"repos/{repo}/git/tags/{obj['sha']}")['object']
    raise ValueError(f'{tag} does not resolve to a commit')


def require_checkout(tag, sha, checkout_sha):
    if checkout_sha != sha:
        raise ValueError(f'checkout {checkout_sha} does not match {tag} at {sha}')


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('tag')
    parser.add_argument('--assets', action='store_true')
    parser.add_argument('--output-sha', action='store_true')
    args = parser.parse_args()
    if not re.fullmatch(r'v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)', args.tag):
        sys.exit('invalid release tag')
    repo = os.environ['GITHUB_REPOSITORY']
    sha = tag_commit(repo, args.tag)
    checkout_sha = subprocess.check_output(['git', 'rev-parse', 'HEAD'], text=True).strip()
    require_checkout(args.tag, sha, checkout_sha)
    if not pr_checks_passed(repo, sha):
        sys.exit(f'{args.tag} at {sha} is not a merged pull request whose tree passed {sorted(REQUIRED_JOBS)}')
    if args.assets and not check_assets(api(f'repos/{repo}/releases/tags/{args.tag}'), args.tag):
        sys.exit(f'release assets incomplete for {args.tag}')
    if args.output_sha:
        with open(os.environ['GITHUB_OUTPUT'], 'a', encoding='utf-8') as output:
            output.write(f'sha={sha}\n')
    print(f'pull request checks passed for {args.tag} at {sha}' + ('; release assets present' if args.assets else ''))


if __name__ == '__main__':
    main()
