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
  const values = Object.fromEntries(output.split(/\r?\n/).map(line => line.split('=')));
  assert.deepEqual(Object.keys(values).sort(), ['code_changed', 'run_ci']);
  assert.match(values.run_ci, /^(true|false)$/);
  assert.match(values.code_changed, /^(true|false)$/);
  return values;
}

function assertClassification(t, root, options, runCi, codeChanged) {
  assert.deepEqual(classify(t, root, options), {
    run_ci: runCi,
    code_changed: codeChanged
  });
}

test('skips CI when every changed path is Markdown', t => {
  const root = createRepo(t);
  const base = commitFiles(root, { 'src/main.rs': 'fn main() {}\n' });
  const head = commitFiles(root, { 'docs/guide.md': '# Guide\n' });
  assertClassification(t, root, { base, head }, 'false', 'false');
});

test('runs CI when a Markdown change is mixed with source', t => {
  const root = createRepo(t);
  const base = commitFiles(root, { 'src/main.rs': 'fn main() {}\n' });
  const head = commitFiles(root, {
    'docs/guide.md': '# Guide\n',
    'src/lib.rs': 'pub fn changed() {}\n'
  });
  assertClassification(t, root, { base, head }, 'true', 'true');
});

test('runs CI when a source file is renamed to a Markdown path', t => {
  const root = createRepo(t);
  const base = commitFiles(root, { 'src/main.rs': 'fn main() {}\n' });
  fs.mkdirSync(path.join(root, 'docs'), { recursive: true });
  git(root, 'mv', 'src/main.rs', 'docs/main.md');
  git(root, 'commit', '-m', 'rename source as markdown');
  const head = git(root, 'rev-parse', 'HEAD');
  assertClassification(t, root, { base, head }, 'true', 'true');
});

test('skips CI for Markdown deletions', t => {
  const root = createRepo(t);
  const base = commitFiles(root, { 'README.md': '# Readme\n' });
  fs.rmSync(path.join(root, 'README.md'));
  git(root, 'add', '--all');
  git(root, 'commit', '-m', 'remove Markdown');
  const head = git(root, 'rev-parse', 'HEAD');
  assertClassification(t, root, { base, head }, 'false', 'false');
});

for (const file of ['docs/troubleshooting-and-crashes.md', 'docs/environment-variables.md']) {
  for (const change of ['edit', 'delete', 'rename']) {
    const action = { edit: 'edited', delete: 'deleted', rename: 'renamed' }[change];
    test(`runs full CI when ${file} is ${action}`, t => {
      const root = createRepo(t);
      const base = commitFiles(root, { [file]: '# Original reference\n' });
      const target = path.join(root, file);

      if (change === 'edit') {
        fs.writeFileSync(target, '# Updated reference\n');
        git(root, 'add', '--all');
        git(root, 'commit', '-m', 'edit code-coupled Markdown');
      } else if (change === 'delete') {
        fs.rmSync(target);
        git(root, 'add', '--all');
        git(root, 'commit', '-m', 'delete code-coupled Markdown');
      } else {
        git(root, 'mv', file, 'docs/renamed.md');
        git(root, 'commit', '-m', 'rename code-coupled Markdown');
      }

      const head = git(root, 'rev-parse', 'HEAD');
      assertClassification(t, root, { base, head }, 'true', 'true');
    });
  }
}
test('runs CI when the diff is empty', t => {
  const root = createRepo(t);
  const commit = commitFiles(root, { 'README.md': '# Readme\n' });
  assertClassification(t, root, { base: commit, head: commit }, 'true', 'true');
});

test('runs CI when the base or head cannot be verified', t => {
  const root = createRepo(t);
  const head = commitFiles(root, { 'README.md': '# Readme\n' });
  assertClassification(t, root, { base: 'missing-base', head }, 'true', 'true');
  assertClassification(t, root, { base: head }, 'true', 'true');
});

test('runs CI for non-pull-request events even when files are Markdown', t => {
  const root = createRepo(t);
  const base = commitFiles(root, { 'README.md': '# Old\n' });
  const head = commitFiles(root, { 'README.md': '# New\n' });
  assertClassification(t, root, { event: 'push', base, head }, 'true', 'true');
  assertClassification(t, root, { event: 'merge_group', base, head }, 'true', 'true');
});

test('runs full CI for non-Markdown documentation', t => {
  const root = createRepo(t);
  const base = commitFiles(root, { 'docs/guide.txt': 'old\n' });
  const head = commitFiles(root, { 'docs/guide.txt': 'new\n' });
  assertClassification(t, root, { base, head }, 'true', 'true');
});

test('runs full CI for non-Markdown documentation consumed by Rust', t => {
  for (const path of [
    'docs/launchers/2b-Optional-Defender-Exclusion-RunAsAdmin.bat',
    'docs/controls.example.ini',
  ]) {
    const root = createRepo(t);
    const base = commitFiles(root, { 'README.md': '# old\n' });
    const head = commitFiles(root, { [path]: 'changed\n' });
    assertClassification(t, root, { base, head }, 'true', 'true');
  }
});

test('uses the merge base when main advances after the pull request branch point', t => {
  const root = createRepo(t);
  commitFiles(root, { 'src/main.rs': 'fn main() {}\n' });
  git(root, 'branch', 'pr');
  const base = commitFiles(root, { 'src/main.rs': 'fn main() { /* main changed */ }\n' });
  git(root, 'checkout', 'pr');
  const head = commitFiles(root, { 'docs/guide.md': '# Guide\n' });
  assertClassification(t, root, { base, head }, 'false', 'false');
});

test('runs full CI when the base and head have no merge base', t => {
  const root = createRepo(t);
  commitFiles(root, { 'README.md': '# Base\n' });
  git(root, 'checkout', '--orphan', 'unrelated');
  const head = commitFiles(root, { 'README.md': '# Unrelated\n' });
  const base = git(root, 'rev-parse', 'main');
  assertClassification(t, root, { base, head }, 'true', 'true');
});

test('handles filenames containing newlines without splitting the diff', { skip: process.platform === 'win32' }, t => {
  const root = createRepo(t);
  const base = commitFiles(root, { 'README.md': '# Readme\n' });
  const head = commitFiles(root, { 'src/notes\nsource.rs': 'source\n' });
  assertClassification(t, root, { base, head }, 'true', 'true');
});
test('accepts uppercase Markdown extensions', t => {
  const root = createRepo(t);
  const base = commitFiles(root, { 'src/main.rs': 'fn main() {}\n' });
  const head = commitFiles(root, { 'docs/guide.MD': '# Guide\n' });
  assertClassification(t, root, { base, head }, 'false', 'false');
});

test('handles unusual filenames without splitting the diff', t => {
  const root = createRepo(t);
  const base = commitFiles(root, { 'README.md': '# Readme\n' });
  const head = commitFiles(root, { 'src/notes with spaces;source.rs': 'source\n' });
  assertClassification(t, root, { base, head }, 'true', 'true');
});
