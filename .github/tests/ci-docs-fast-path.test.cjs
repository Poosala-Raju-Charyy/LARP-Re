const assert = require('node:assert/strict');
const { execFileSync, spawnSync } = require('node:child_process');
const { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { dirname, join } = require('node:path');
const { test } = require('node:test');

const workflow = '.github/workflows/ci.yml';
const script = execFileSync('ruby', ['-ryaml', '-e',
  'steps = YAML.load_file(ARGV.fetch(0)).fetch("jobs").fetch("windows-build-test").fetch("steps"); print steps.find { |step| step["id"] == "filter" }.fetch("run")',
  workflow,
], { encoding: 'utf8' });

function makeRepo(changedPath) {
  const cwd = mkdtempSync(join(tmpdir(), 'larp-ci-fast-path-repo-'));
  const git = (...args) => execFileSync('git', args, { cwd, stdio: 'pipe' });
  git('init', '--quiet');
  git('config', 'user.name', 'CI regression test');
  git('config', 'user.email', 'ci-regression@example.invalid');
  writeFileSync(join(cwd, 'README.md'), 'before\n');
  git('add', '-A');
  git('commit', '-qm', 'base');
  const baseSha = git('rev-parse', 'HEAD').toString().trim();
  mkdirSync(dirname(join(cwd, changedPath)), { recursive: true });
  writeFileSync(join(cwd, changedPath), 'after\n');
  git('add', '-A');
  git('commit', '-qm', 'change');
  const headSha = git('rev-parse', 'HEAD').toString().trim();
  return { cwd, baseSha, headSha };
}

function runFilter(repo, options = {}) {
  const git = (...args) => execFileSync('git', args, { cwd: repo.cwd, stdio: 'pipe' });
  // Match actions/checkout's default pull_request checkout: base first parent,
  // PR tip second parent. Event SHA overrides only affect the filter inputs.
  git('checkout', '--quiet', '--detach', repo.baseSha);
  if (!options.noMerge) {
    git('merge', '--no-ff', '--no-edit', repo.headSha);
  } else {
    git('checkout', '--quiet', '--detach', repo.headSha);
  }
  if (options.removeBaseTree) {
    const tree = git('rev-parse', repo.baseSha + '^{tree}').toString().trim();
    rmSync(join(repo.cwd, '.git', 'objects', tree.slice(0, 2), tree.slice(2)));
  }
  const eventName = options.eventName || 'pull_request';
  const baseSha = options.baseSha || repo.baseSha;
  const headSha = options.headSha || repo.headSha;
  const output = join(repo.cwd, 'github-output');
  writeFileSync(output, '');
  const eventExpr = '$' + '{{ github.event_name }}';
  const baseExpr = '$' + '{{ github.event.pull_request.base.sha }}';
  const headExpr = '$' + '{{ github.event.pull_request.head.sha }}';
  const rendered = script
    .replaceAll(eventExpr, eventName)
    .replaceAll(baseExpr, baseSha)
    .replaceAll(headExpr, headSha);
  const result = spawnSync('bash', ['--noprofile', '--norc', '-e', '-o', 'pipefail', '-c', rendered], {
    cwd: repo.cwd,
    encoding: 'utf8',
    env: { ...process.env, GITHUB_OUTPUT: output },
  });
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stderr || result.stdout);
  return { output: readFileSync(output, 'utf8'), stdout: result.stdout };
}

test('successful documentation-only diff keeps the fast path', t => {
  const repo = makeRepo('docs/guide.md');
  t.after(() => rmSync(repo.cwd, { recursive: true, force: true }));
  assert.match(runFilter(repo).output, /^code_changed=false\n$/);
});

test('successful source-code diff runs the Windows build and tests', t => {
  const repo = makeRepo('crates/larp/src/lib.rs');
  t.after(() => rmSync(repo.cwd, { recursive: true, force: true }));
  assert.match(runFilter(repo).output, /^code_changed=true\n$/);
});

test('workflow changes run the Windows build and tests', t => {
  const repo = makeRepo('.github/workflows/ci.yml');
  t.after(() => rmSync(repo.cwd, { recursive: true, force: true }));
  assert.match(runFilter(repo).output, /^code_changed=true\n$/);
});

test('failed diff with an unavailable base SHA fails closed', t => {
  const repo = makeRepo('docs/guide.md');
  t.after(() => rmSync(repo.cwd, { recursive: true, force: true }));
  const result = runFilter(repo, { baseSha: 'missing-base-sha' });
  assert.match(result.output, /^code_changed=true\n$/);
  assert.match(result.stdout, /Could not determine changed files/);
});

test('failed diff with an unavailable head SHA fails closed', t => {
  const repo = makeRepo('docs/guide.md');
  t.after(() => rmSync(repo.cwd, { recursive: true, force: true }));
  const result = runFilter(repo, { headSha: 'missing-head-sha' });
  assert.match(result.output, /^code_changed=true\n$/);
  assert.match(result.stdout, /Could not determine changed files/);
});

test('non-pull-request events always run the Windows build and tests', t => {
  const repo = makeRepo('docs/guide.md');
  t.after(() => rmSync(repo.cwd, { recursive: true, force: true }));
  assert.match(runFilter(repo, { eventName: 'push' }).output, /^code_changed=true\n$/);
});

for (const [from, to, expected] of [
  ['crates/larp/src/lib.rs', 'docs/lib.rs', true],
  ['docs/lib.rs', 'crates/larp/src/lib.rs', true],
  ['docs/old.md', 'docs/new.md', false],
]) {
  test(`rename ${from} -> ${to}: code_changed=${expected}`, t => {
    const repo = makeRepo(from);
    t.after(() => rmSync(repo.cwd, { recursive: true, force: true }));
    const git = (...args) => execFileSync('git', args, { cwd: repo.cwd, stdio: 'pipe' });
    git('config', 'diff.renames', 'true');
    mkdirSync(dirname(join(repo.cwd, to)), { recursive: true });
    git('mv', from, to);
    git('commit', '-qm', 'rename');
    const headSha = git('rev-parse', 'HEAD').toString().trim();
    const result = runFilter({ ...repo, baseSha: repo.headSha, headSha });
    assert.equal(result.output, `code_changed=${expected}\n`);
  });
}

for (const [path, expected] of [
  ['LICENSE', false],
  ['LICENSE.rs', true],
  ['LICENSE.d/notes.md', true],
  ['locales/tr.json', true],
  ['locales.rs', true],
  ['docs-site/build.rs', true],
]) {
  test(`classify ${path}: code_changed=${expected}`, t => {
    const repo = makeRepo(path);
    t.after(() => rmSync(repo.cwd, { recursive: true, force: true }));
    assert.equal(runFilter(repo).output, `code_changed=${expected}\n`);
  });
}

for (const [path, expected] of [
  ['docs/guide.md', false],
  ['crates/larp/src/lib.rs', true],
  ['locales/tr.json', true],
]) {
  test(`diverged base with source changes, PR changes ${path}`, t => {
    const repo = makeRepo(path);
    t.after(() => rmSync(repo.cwd, { recursive: true, force: true }));
    const git = (...args) => execFileSync('git', args, { cwd: repo.cwd, stdio: 'pipe' });
    git('checkout', '--quiet', '--detach', repo.baseSha);
    const upstream = 'crates/larp/src/upstream.rs';
    mkdirSync(dirname(join(repo.cwd, upstream)), { recursive: true });
    writeFileSync(join(repo.cwd, upstream), 'upstream change\n');
    git('add', '-A');
    git('commit', '-qm', 'upstream change');
    const baseSha = git('rev-parse', 'HEAD').toString().trim();
    assert.equal(runFilter({ ...repo, baseSha }).output, `code_changed=${expected}\n`);
  });
}

test('standalone PR head checkout is not trusted as a merge result', t => {
  const repo = makeRepo('docs/guide.md');
  t.after(() => rmSync(repo.cwd, { recursive: true, force: true }));
  const result = runFilter(repo, { noMerge: true });
  assert.equal(result.output, 'code_changed=true\n');
  assert.match(result.stdout, /unexpected PR merge checkout/);
});

test('missing base tree fails closed', t => {
  const repo = makeRepo('docs/guide.md');
  t.after(() => rmSync(repo.cwd, { recursive: true, force: true }));
  const result = runFilter(repo, { removeBaseTree: true });
  assert.equal(result.output, 'code_changed=true\n');
  assert.match(result.stdout, /Could not determine changed files/);
});
