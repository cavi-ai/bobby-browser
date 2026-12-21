import importlib.util
import pathlib
import unittest

spec = importlib.util.spec_from_file_location('release_gate', pathlib.Path(__file__).with_name('release-gate.py'))
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)


class ReleaseGateTest(unittest.TestCase):
    def test_tag_needs_merged_pull_request_with_same_tree_and_passing_checks(self):
        tag, head = 'a' * 40, 'h' * 40
        def api(pulls=None, head_tree='t', checks=None):
            runs = checks if checks is not None else [dict(id=1, name=n, conclusion='success', app=dict(slug='github-actions')) for n in gate.REQUIRED_JOBS]
            paths = {
                f'repos/o/r/commits/{tag}/pulls': pulls if pulls is not None else [dict(merged_at='now', merge_commit_sha=tag, head=dict(sha=head))],
                f'repos/o/r/git/commits/{tag}': {'tree': {'sha': 't'}},
                f'repos/o/r/git/commits/{head}': {'tree': {'sha': head_tree}},
                f'repos/o/r/commits/{head}/check-runs?per_page=100': {'check_runs': runs},
            }
            return paths.__getitem__
        self.assertTrue(gate.pr_checks_passed('o/r', tag, api()))
        self.assertFalse(gate.pr_checks_passed('o/r', tag, api(pulls=[])))
        self.assertFalse(gate.pr_checks_passed('o/r', tag, api(pulls=[dict(merged_at=None, merge_commit_sha=tag, head=dict(sha=head))])))
        self.assertFalse(gate.pr_checks_passed('o/r', tag, api(head_tree='other')))
        passing = [dict(id=1, name=n, conclusion='success', app=dict(slug='github-actions')) for n in gate.REQUIRED_JOBS]
        self.assertFalse(gate.pr_checks_passed('o/r', tag, api(checks=passing[1:])))
        self.assertFalse(gate.pr_checks_passed('o/r', tag, api(checks=[dict(r, app=dict(slug='other')) for r in passing])))
        rerun_failed = passing + [dict(passing[0], id=2, conclusion='failure')]
        self.assertFalse(gate.pr_checks_passed('o/r', tag, api(checks=rerun_failed)))

    def test_qualified_tag_peeling_and_checkout_identity(self):
        paths = {
            'repos/owner/repo/git/ref/tags/v0.27.0': {'object': {'type': 'tag', 'sha': 'tag-object'}},
            'repos/owner/repo/git/tags/tag-object': {'object': {'type': 'commit', 'sha': 'a' * 40}},
        }
        sha = gate.tag_commit('owner/repo', 'v0.27.0', paths.__getitem__)
        gate.require_checkout('v0.27.0', sha, 'a' * 40)
        with self.assertRaises(ValueError):
            gate.require_checkout('v0.27.0', sha, 'b' * 40)

    def test_assets_must_be_complete_and_published(self):
        tag = 'v0.27.0'
        names = [f'bobby-browser-0.27.0-{p}.{e}' for p, e in [('linux-x64', 'tar.gz'), ('linux-arm64', 'tar.gz'), ('macos-arm64', 'tar.gz'), ('macos-x64', 'tar.gz'), ('windows-x64', 'zip')]]
        names += [f'bobby-browser-docs-{tag}.tar.gz', f'bobby-browser-docs-{tag}.tar.gz.sha256']
        release = dict(draft=False, prerelease=False, tag_name=tag, assets=[dict(name=n, state='uploaded') for n in names])
        self.assertTrue(gate.check_assets(release, tag))
        self.assertFalse(gate.check_assets(dict(release, draft=True), tag))
        self.assertFalse(gate.check_assets(dict(release, assets=release['assets'][:-1]), tag))


if __name__ == '__main__':
    unittest.main()
