'use strict';

const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');

const FILTER = path.resolve(__dirname, '../scripts/markdown-only-filter.sh');
const BASH = process.platform === 'win32' ? 'C:\\Program Files\\Git\\bin\\bash.exe' : 'bash';

function git(root, ...args) {
  const result = spawnSync('git', args, { cwd: root, encoding: 'utf8' });
  assert.equal(result.status, 0, `git ${args.join(' ')} failed:\n${result.stderr}`);
  return result.stdout.trim();
}

function createRepo(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'larp-markdown-filter-'));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  git(root, 'init', '--initial-branch=main');
  git(root, 'config', 'user.name', 'CI Filter Test');
  git(root, 'config', 'user.email', 'ci-filter@example.invalid');
  const filterPath = path.join(root, '.github', 'scripts', 'markdown-only-filter.sh');
  fs.mkdirSync(path.dirname(filterPath), { recursive: true });
  fs.copyFileSync(FILTER, filterPath);
  return root;
}

function commitFiles(root, files) {
  for (const [name, contents] of Object.entries(files)) {
    const target = path.join(root, name);
    fs.mkdirSync(path.dirname(target), { recursive: true });
    fs.writeFileSync(target, contents);
  }
  git(root, 'add', '--all');
  git(root, 'commit', '-m', 'fixture');
  return git(root, 'rev-parse', 'HEAD');
}

function classify(t, root, { event = 'pull_request', base = '', head = '' } = {}) {
  const outputFile = path.join(root, '.github-output');
  const result = spawnSync(BASH, ['.github/scripts/markdown-only-filter.sh'], {
    cwd: root,
    encoding: 'utf8',
    env: {
      ...process.env,
      EVENT_NAME: event,
      BASE_SHA: base,
      HEAD_SHA: head,
      GITHUB_OUTPUT: '.github-output',
      RUNNER_TEMP: '.'
    }
  });
  assert.equal(result.status, 0, `filter failed:\n${result.stdout}\n${result.stderr}`);
  const output = fs.readFileSync(outputFile, 'utf8').trim();
  fs.rmSync(outputFile, { force: true });
  assert.match(output, /^run_ci=(true|false)$/);
  return output.slice('run_ci='.length);
}

test('skips CI when every changed path is Markdown', t => {
  const root = createRepo(t);
  const base = commitFiles(root, { 'src/main.rs': 'fn main() {}\n' });
  const head = commitFiles(root, { 'docs/guide.md': '# Guide\n' });
  assert.equal(classify(t, root, { base, head }), 'false');
});

test('runs CI when a Markdown change is mixed with source', t => {
  const root = createRepo(t);
  const base = commitFiles(root, { 'src/main.rs': 'fn main() {}\n' });
  const head = commitFiles(root, {
    'docs/guide.md': '# Guide\n',
    'src/lib.rs': 'pub fn changed() {}\n'
  });
  assert.equal(classify(t, root, { base, head }), 'true');
});

test('runs CI when a source file is renamed to a Markdown path', t => {
  const root = createRepo(t);
  const base = commitFiles(root, { 'src/main.rs': 'fn main() {}\n' });
  fs.mkdirSync(path.join(root, 'docs'), { recursive: true });
  git(root, 'mv', 'src/main.rs', 'docs/main.md');
  git(root, 'commit', '-m', 'rename source as markdown');
  const head = git(root, 'rev-parse', 'HEAD');
  assert.equal(classify(t, root, { base, head }), 'true');
});

test('skips CI for Markdown deletions', t => {
  const root = createRepo(t);
  const base = commitFiles(root, { 'README.md': '# Readme\n' });
  fs.rmSync(path.join(root, 'README.md'));
  git(root, 'add', '--all');
  git(root, 'commit', '-m', 'remove Markdown');
  const head = git(root, 'rev-parse', 'HEAD');
  assert.equal(classify(t, root, { base, head }), 'false');
});

test('runs CI when the diff is empty', t => {
  const root = createRepo(t);
  const commit = commitFiles(root, { 'README.md': '# Readme\n' });
  assert.equal(classify(t, root, { base: commit, head: commit }), 'true');
});

test('runs CI when the base or head cannot be verified', t => {
  const root = createRepo(t);
  const head = commitFiles(root, { 'README.md': '# Readme\n' });
  assert.equal(classify(t, root, { base: 'missing-base', head }), 'true');
  assert.equal(classify(t, root, { base: head }), 'true');
});

test('runs CI for non-pull-request events even when files are Markdown', t => {
  const root = createRepo(t);
  const base = commitFiles(root, { 'README.md': '# Old\n' });
  const head = commitFiles(root, { 'README.md': '# New\n' });
  assert.equal(classify(t, root, { event: 'push', base, head }), 'true');
  assert.equal(classify(t, root, { event: 'merge_group', base, head }), 'true');
});

test('accepts uppercase Markdown extensions', t => {
  const root = createRepo(t);
  const base = commitFiles(root, { 'src/main.rs': 'fn main() {}\n' });
  const head = commitFiles(root, { 'docs/guide.MD': '# Guide\n' });
  assert.equal(classify(t, root, { base, head }), 'false');
});

test('handles unusual filenames without splitting the diff', t => {
  const root = createRepo(t);
  const base = commitFiles(root, { 'README.md': '# Readme\n' });
  const head = commitFiles(root, { 'docs/notes with spaces;source.rs': 'source\n' });
  assert.equal(classify(t, root, { base, head }), 'true');
});
