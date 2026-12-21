import importlib.util
import pathlib
import unittest

spec = importlib.util.spec_from_file_location('release_gate', pathlib.Path(__file__).with_name('release-gate.py'))
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)


class ReleaseGateTest(unittest.TestCase):
    tag = 'a' * 40
    head = 'b' * 40
    tree = 'c' * 40
    pr = dict(number=42, merged_at='now', merge_commit_sha=tag, head=dict(sha=head))
    ci_run = dict(id=1, event='pull_request', head_sha=head, display_title='CI for PR #42', conclusion='success')
    jobs = [dict(name=name, run_attempt=1, conclusion='success') for name in sorted(gate.REQUIRED_JOBS)]
    artifact = dict(name=f'release-tree-{tree}-1', expired=False)

    def gate_passes(self, *, pulls=None, runs=None, jobs=None, artifacts=None):
        actions = 'repos/o/r/actions'
        run_path = f"{actions}/runs/{self.ci_run['id']}"
        responses = {
            (f'repos/o/r/commits/{self.tag}/pulls', None): [self.pr] if pulls is None else pulls,
            (f'{actions}/workflows/ci.yml/runs?event=pull_request&head_sha={self.head}&per_page=100',
             'workflow_runs'): [self.ci_run] if runs is None else runs,
            (f'{run_path}/jobs?filter=all&per_page=100', 'jobs'): self.jobs if jobs is None else jobs,
            (f'repos/o/r/git/commits/{self.tag}', None): {'tree': {'sha': self.tree}},
            (f"{run_path}/artifacts?name={self.artifact['name']}", None): {
                'artifacts': [self.artifact] if artifacts is None else artifacts,
            },
            (f'{run_path}/artifacts?name=release-tree-{self.tree}-2', None): {'artifacts': []},
        }

        def get(path, *, collection=None):
            return responses[path, collection]

        return gate.pr_checks_passed('o/r', self.tag, get)

    def test_tag_requires_a_merged_pr_and_evidence_for_the_tested_tree(self):
        self.assertTrue(self.gate_passes())
        self.assertFalse(self.gate_passes(pulls=[]))
        self.assertFalse(self.gate_passes(pulls=[dict(self.pr, merged_at=None)]))
        self.assertFalse(self.gate_passes(artifacts=[]))
        self.assertFalse(self.gate_passes(artifacts=[dict(self.artifact, expired=True)]))
        self.assertFalse(self.gate_passes(artifacts=[dict(self.artifact, name=f'release-tree-{self.head}-1')]))

    def test_only_the_latest_ci_run_of_the_merged_pr_can_qualify(self):
        manual = dict(self.ci_run, id=2, event='workflow_dispatch')
        other_pr = dict(self.ci_run, id=3, display_title='CI for PR #43')
        newer_failure = dict(self.ci_run, id=4, conclusion='failure')
        self.assertFalse(self.gate_passes(runs=[manual, other_pr]))
        self.assertTrue(self.gate_passes(runs=[self.ci_run, manual, other_pr]))
        self.assertFalse(self.gate_passes(runs=[self.ci_run, newer_failure, manual]))

    def test_latest_job_results_and_checkout_evidence_belong_to_one_run(self):
        self.assertFalse(self.gate_passes(jobs=self.jobs[1:]))
        retried_lint = dict(name='rust · fmt · clippy', run_attempt=2, conclusion='success')
        self.assertTrue(self.gate_passes(jobs=[retried_lint, *self.jobs]))
        self.assertFalse(self.gate_passes(jobs=[dict(retried_lint, conclusion='failure'), *self.jobs]))
        retried_rust = dict(name=gate.RUST_TEST_JOB, run_attempt=2, conclusion='success')
        self.assertFalse(self.gate_passes(jobs=[retried_rust, *self.jobs]))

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
