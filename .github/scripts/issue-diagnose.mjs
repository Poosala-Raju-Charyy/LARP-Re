#!/usr/bin/env node
// Automated diagnosis of logs attached to GitHub issues.
//
// The workflow is split into two jobs with different trust levels:
//
//   prepare (contents: read, issues: read) -> `prepare` then `analyze`
//     Reads the issue, checks for an existing diagnosis comment, downloads up
//     to two public user attachments without any auth header, builds and runs
//     `bin/larp.exe diagnose <file> --markdown`, extracts a crash fingerprint,
//     and writes a sanitized report artifact.
//
//   post (contents read, issues write)
//     Checks out the trusted repository code, downloads only the data artifact,
//     re-checks the bot marker, and posts one comment. It never downloads or
//     parses an attachment and never starts the parser, so the write token is
//     never exposed to attachment content.
//
// The parser itself is started with an explicit, minimal environment (never
// GITHUB_TOKEN/GH_TOKEN/any token). Treat all parser output as untrusted text:
// it is length-capped, HTML-escaped, and its mentions/code fences are defused.
//
// The workflow is gated off by default with vars.ENABLE_ISSUE_DIAGNOSE and
// depends on the `diagnose` CLI from #1870.

import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import fsp from 'node:fs/promises';
import path from 'node:path';

const MARKER = '<!-- larp-diagnose -->';
const REPORT_VERSION = 1;
const MAX_ATTACHMENTS = 2;
const MAX_RELATED = 5;
const MAX_DOWNLOAD_BYTES = 100 * 1024 * 1024; // 100 MB
const DOWNLOAD_TIMEOUT_MS = 60_000;
const MAX_REDIRECTS = 5;
const DIAGNOSE_TIMEOUT_MS = 180_000;
const MAX_COMMENT_CHARS = 12_000;
const MAX_REPORT_CHARS = 11_000;
const MAX_ARTIFACT_BYTES = 256 * 1024;

const API_ROOT = (process.env.GITHUB_API_URL || 'https://api.github.com').replace(/\/+$/, '');
const USER_AGENT = 'larp-issue-diagnose/1.0';

const ATTACHMENT_URL_RE = /https:\/\/github\.com\/user-attachments\/files\/[^\s<>"'`]+/gi;
const FINGERPRINT_RE = /^[0-9a-fA-F]{8,128}$/;

const ATTACHMENT_HOST = 'github.com';
const ATTACHMENT_PREFIX = '/user-attachments/files/';
// Public user attachments redirect to GitHub's object host. Do not follow any
// other host: arbitrary attachment redirects must never reach the runner.
const ALLOWED_REDIRECT_HOSTS = new Set([ATTACHMENT_HOST, 'objects.githubusercontent.com']);

// The parser gets these variables only. Everything else, including
// GITHUB_TOKEN/GH_TOKEN and any runner credential, is deliberately dropped.
const SAFE_PARSER_ENV_KEYS = [
  'PATH',
  'Path',
  'SystemRoot',
  'SYSTEMROOT',
  'WINDIR',
  'TEMP',
  'TMP',
  'USERPROFILE',
  'HOMEDRIVE',
  'HOMEPATH',
  'COMSPEC',
  'PATHEXT',
  'APPDATA',
  'LOCALAPPDATA',
  'PROGRAMDATA',
  'PROGRAMFILES',
  'PROGRAMFILES(X86)',
  'COMMONPROGRAMFILES',
  'NUMBER_OF_PROCESSORS',
  'PROCESSOR_ARCHITECTURE',
  'OS',
];

const token = process.env.GITHUB_TOKEN || process.env.GH_TOKEN || '';
const configuredBotLogin = (process.env.ISSUE_DIAGNOSE_BOT_LOGIN || '').trim().toLowerCase();

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

function info(message) {
  console.log(message);
}

function warn(message) {
  const oneLine = String(message).replace(/\r?\n/g, ' ');
  console.log(`::warning title=Issue diagnosis skipped::${oneLine}`);
}

function setOutput(name, value) {
  const file = process.env.GITHUB_OUTPUT;
  if (!file) {
    console.log(`[output] ${name}=${value}`);
    return;
  }
  fs.appendFileSync(file, `${name}=${value}\n`);
}

function workDir() {
  return process.env.WORK_DIR || path.join(process.env.RUNNER_TEMP || '.', 'issue-diagnose');
}

function reportDir() {
  return process.env.REPORT_DIR || workDir();
}

function loadEvent() {
  const eventPath = process.env.GITHUB_EVENT_PATH;
  if (!eventPath || !fs.existsSync(eventPath)) {
    throw new Error('GITHUB_EVENT_PATH is not available');
  }
  return JSON.parse(fs.readFileSync(eventPath, 'utf8'));
}

function repoParts() {
  const full = process.env.GITHUB_REPOSITORY || '';
  const slash = full.indexOf('/');
  if (slash <= 0) throw new Error('GITHUB_REPOSITORY is not set');
  return { owner: full.slice(0, slash), repo: full.slice(slash + 1) };
}

function isBot(user) {
  if (!user) return true;
  const login = user.login || '';
  return user.type === 'Bot' || login.endsWith('[bot]') || login === 'github-actions[bot]';
}

function expectedBotLogins() {
  const logins = new Set(['github-actions[bot]']);
  if (configuredBotLogin) logins.add(configuredBotLogin);
  return logins;
}

function isExpectedBot(user, logins) {
  const login = (user?.login || '').toLowerCase();
  return Boolean(login) && logins.has(login);
}

function findBotMarker(comments, logins) {
  return (
    comments.find(
      (comment) => isExpectedBot(comment.user, logins) && (comment.body || '').includes(MARKER),
    ) || null
  );
}

function issueTexts(payload, issue, comments, eventName) {
  const parts = [issue.body || ''];
  if (eventName === 'issue_comment') {
    parts.push(payload.comment?.body || '');
  } else if (eventName === 'workflow_dispatch') {
    for (const comment of comments) parts.push(comment.body || '');
  }
  return parts.join('\n\n');
}

// ---------------------------------------------------------------------------
// Attachment URL validation and download
// ---------------------------------------------------------------------------

function parseSecureUrl(value) {
  let url;
  try {
    url = new URL(String(value));
  } catch {
    return null;
  }
  if (url.protocol !== 'https:') return null;
  if (url.username || url.password) return null;
  if (url.port && url.port !== '443') return null;
  return url;
}

function validateAttachmentUrl(value) {
  const url = parseSecureUrl(value);
  if (!url) return null;
  if (url.hostname !== ATTACHMENT_HOST) return null;
  if (!url.pathname.startsWith(ATTACHMENT_PREFIX)) return null;
  if (url.pathname.length <= ATTACHMENT_PREFIX.length) return null;
  if (!/\.(?:zip|log)$/i.test(url.pathname)) return null;
  return url;
}

function validateRedirectUrl(value) {
  const url = parseSecureUrl(value);
  if (!url) return null;
  if (!ALLOWED_REDIRECT_HOSTS.has(url.hostname)) return null;
  if (url.hostname === ATTACHMENT_HOST) {
    if (url.pathname === '/login' || url.pathname.startsWith('/login/')) return null;
  }
  return url;
}

function extractAttachmentUrls(text) {
  const urls = [];
  const seen = new Set();
  for (const raw of text.match(ATTACHMENT_URL_RE) || []) {
    const cleaned = raw.replace(/[),.;:!?\]]+$/u, '');
    if (!cleaned) continue;
    const url = validateAttachmentUrl(cleaned);
    if (!url) continue;
    const key = `${url.origin}${url.pathname}`;
    if (seen.has(key)) continue;
    seen.add(key);
    urls.push(url.toString());
  }
  return urls;
}

function attachmentFileName(url, index) {
  let base = `attachment-${index}`;
  try {
    const parsed = new URL(url);
    base = path.basename(decodeURIComponent(parsed.pathname)) || base;
  } catch {
    // Keep the fallback name.
  }
  const cleaned = base.replace(/[^A-Za-z0-9._-]+/g, '_').replace(/^_+|_+$/g, '').slice(0, 90);
  return `${index}-${cleaned || 'attachment'}`;
}

async function downloadAttachment(url, destination) {
  const initial = validateAttachmentUrl(url);
  if (!initial) throw new Error('attachment URL is not an allowed GitHub user-attachment URL');

  // No Authorization header, ever: attachments are public and this code runs
  // in the job that must not touch a write credential.
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), DOWNLOAD_TIMEOUT_MS);
  let current = initial;
  let response;

  try {
    for (let hop = 0; ; hop += 1) {
      response = await fetch(current.toString(), {
        headers: { Accept: '*/*', 'User-Agent': USER_AGENT },
        redirect: 'manual',
        signal: controller.signal,
      });

      if (![301, 302, 303, 307, 308].includes(response.status)) break;
      if (response.body) await response.body.cancel().catch(() => {});
      if (hop >= MAX_REDIRECTS) throw new Error(`too many redirects (limit ${MAX_REDIRECTS})`);

      const location = response.headers.get('location');
      if (!location) throw new Error(`redirect ${response.status} had no Location header`);

      let next;
      try {
        next = new URL(location, current);
      } catch {
        throw new Error('redirect Location was not a valid URL');
      }
      const validated = validateRedirectUrl(next.toString());
      if (!validated) throw new Error(`redirect host/path not allowed: ${next.hostname}`);
      current = validated;
    }

    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    if (/text\/html/i.test(response.headers.get('content-type') || '')) {
      throw new Error('attachment response was HTML, not a log archive');
    }

    const declared = Number(response.headers.get('content-length') || 0);
    if (declared > MAX_DOWNLOAD_BYTES) {
      throw new Error(`attachment is ${declared} bytes (limit ${MAX_DOWNLOAD_BYTES})`);
    }
    if (!response.body) throw new Error('response had no body');

    const reader = response.body.getReader();
    const handle = await fsp.open(destination, 'w');
    let total = 0;
    try {
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        total += value.byteLength;
        if (total > MAX_DOWNLOAD_BYTES) {
          throw new Error(`attachment exceeds ${MAX_DOWNLOAD_BYTES} bytes`);
        }
        await handle.write(value);
      }
    } catch (error) {
      await handle.close().catch(() => {});
      await fsp.unlink(destination).catch(() => {});
      throw error;
    }
    await handle.close();
    if (total === 0) {
      await fsp.unlink(destination).catch(() => {});
      throw new Error('attachment was empty');
    }
    return total;
  } catch (error) {
    await fsp.unlink(destination).catch(() => {});
    if (controller.signal.aborted) {
      throw new Error(`download timed out after ${DOWNLOAD_TIMEOUT_MS / 1000}s`);
    }
    throw error;
  } finally {
    clearTimeout(timer);
  }
}

// ---------------------------------------------------------------------------
// GitHub API
// ---------------------------------------------------------------------------

async function api(pathname, options = {}) {
  const headers = {
    Accept: 'application/vnd.github+json',
    'X-GitHub-Api-Version': '2022-11-28',
    'User-Agent': USER_AGENT,
    ...(options.headers || {}),
  };
  if (token) headers.Authorization = `Bearer ${token}`;
  const response = await fetch(`${API_ROOT}${pathname}`, { ...options, headers });
  if (!response.ok) {
    const body = await response.text().catch(() => '');
    throw new Error(
      `GitHub API ${options.method || 'GET'} ${pathname} -> ${response.status}: ${body.slice(0, 300)}`,
    );
  }
  return response;
}

async function getIssue(owner, repo, issueNumber) {
  const response = await api(`/repos/${owner}/${repo}/issues/${issueNumber}`);
  return response.json();
}

async function listComments(owner, repo, issueNumber) {
  const comments = [];
  for (let page = 1; page <= 10; page += 1) {
    const response = await api(
      `/repos/${owner}/${repo}/issues/${issueNumber}/comments?per_page=100&page=${page}`,
    );
    const batch = await response.json();
    comments.push(...batch);
    if (batch.length < 100) break;
  }
  return comments;
}

async function searchRelatedIssues(owner, repo, fingerprints, currentIssue) {
  const matches = [];
  const seen = new Set([currentIssue]);

  for (const fingerprint of fingerprints) {
    const query = `"${fingerprint}" repo:${owner}/${repo} is:issue`;
    const response = await api(
      `/search/issues?q=${encodeURIComponent(query)}&per_page=20&sort=updated&order=desc`,
    );
    const data = await response.json();
    for (const item of data.items || []) {
      if (!item || item.pull_request || !Number.isInteger(item.number)) continue;
      if (item.number <= 0 || seen.has(item.number)) continue;
      seen.add(item.number);
      matches.push(item);
      if (matches.length >= MAX_RELATED) return matches;
    }
  }
  return matches;
}

// ---------------------------------------------------------------------------
// Untrusted text handling
// ---------------------------------------------------------------------------

// Everything that comes out of the parser (or is derived from an attachment)
// must pass through here before it is written into a comment.
function sanitizeUntrustedMarkdown(value) {
  let text = String(value ?? '')
    .replace(/\r\n?/g, '\n')
    .replace(/[\u0000-\u0008\u000B\u000C\u000E-\u001F\u007F]/g, '')
    .replace(/[\u202A-\u202E\u2066-\u2069]/g, '')
    .replaceAll(MARKER, '');

  // No raw HTML in the report. This also removes any forged hidden markers.
  text = text.replace(/</g, '&lt;').replace(/>/g, '&gt;');
  // Defuse entity-encoded @ signs too, then break ordinary @user mentions so
  // an attachment cannot ping people. The zero-width space is idempotent.
  text = text.replace(/&#(?:0*64|x0*40);(?!\u200B)/gi, (match) => `${match}\u200B`);
  text = text.replace(/&#(?:0*64|x0*40)(?!;)(?!\u200B)/gi, (match) => `${match}\u200B`);
  text = text.replace(/&commat;(?!\u200B)/gi, (match) => `${match}\u200B`);
  text = text.replace(/@(?=[A-Za-z0-9_-])/g, '@\u200B');
  // Neutralize code fences (backticks and tildes) that could restructure the
  // generated comment.
  text = text.replace(/`{3,}/g, (run) => run.replace(/`/g, '\\`'));
  text = text.replace(/~{3,}/g, (run) => run.replace(/~/g, '\\~'));
  // Do not let the parser embed remote images/trackers. Normal links are okay.
  text = text.replace(/!\[/g, '!\\[');

  return text.trim();
}

function sanitizeInline(value, maxLength = 160) {
  return sanitizeUntrustedMarkdown(String(value ?? '').replace(/\s+/g, ' ')).slice(0, maxLength);
}

function truncateReport(text) {
  if (text.length <= MAX_REPORT_CHARS) return text;
  return `${text.slice(0, MAX_REPORT_CHARS)}\n\n_… output truncated …_`;
}

function displayName(name) {
  return String(name).replace(/[`<>\r\n]/g, '_').slice(0, 120);
}

function normalizeState(value) {
  return value === 'open' || value === 'closed' ? value : 'unknown';
}

// ---------------------------------------------------------------------------
// Parser invocation
// ---------------------------------------------------------------------------

function parserEnvironment() {
  const env = {};
  for (const key of SAFE_PARSER_ENV_KEYS) {
    if (process.env[key] !== undefined) env[key] = process.env[key];
  }
  // Belt and braces: even if a future whitelist entry looks credential-ish,
  // drop it. GITHUB_TOKEN/GH_TOKEN are never in the whitelist to begin with.
  for (const key of Object.keys(env)) {
    if (/(TOKEN|SECRET|CREDENTIAL|PASSWORD|AUTH|GITHUB|GH_)/i.test(key)) delete env[key];
  }
  return env;
}

function diagnoseAvailable(exe) {
  const result = spawnSync(exe, ['diagnose', '--help'], {
    encoding: 'utf8',
    timeout: 30_000,
    maxBuffer: 2 * 1024 * 1024,
    windowsHide: true,
    env: parserEnvironment(),
  });
  if (result.error || result.status !== 0) return false;
  const output = `${result.stdout || ''}\n${result.stderr || ''}`;
  return !/unrecognized subcommand|unexpected argument|invalid subcommand/i.test(output);
}

function runDiagnose(exe, file, format = '--markdown') {
  const result = spawnSync(exe, ['diagnose', file, format], {
    encoding: 'utf8',
    timeout: DIAGNOSE_TIMEOUT_MS,
    maxBuffer: 32 * 1024 * 1024,
    windowsHide: true,
    env: parserEnvironment(),
  });
  if (result.error) {
    return { status: null, stdout: '', stderr: result.error.message };
  }
  return {
    status: result.status,
    stdout: result.stdout || '',
    stderr: result.stderr || '',
  };
}

function normalizeFingerprint(value) {
  if (typeof value !== 'string') return null;
  const trimmed = value.trim();
  return FINGERPRINT_RE.test(trimmed) ? trimmed : null;
}

function fingerprintFromMarkdown(markdown) {
  const match = String(markdown || '').match(
    /(?:^|\n)\s*(?:[-*]\s*)?fingerprint\s*[:=]?\s*([0-9a-fA-F]{8,128})\b/i,
  );
  return match ? normalizeFingerprint(match[1]) : null;
}

function getFingerprint(exe, file, markdown) {
  const json = runDiagnose(exe, file, '--json');
  if (json.status === 0) {
    try {
      const parsed = JSON.parse(json.stdout.replace(/^\uFEFF/, ''));
      const fingerprint = normalizeFingerprint(parsed?.fingerprint);
      if (fingerprint) return fingerprint;
      info('diagnose --json did not contain a valid fingerprint; checking Markdown.');
    } catch (error) {
      info(`Could not parse diagnose --json output (${error.message}); checking Markdown.`);
    }
  } else {
    info(
      `diagnose --json exited ${json.status ?? 'without a status'}; ` +
        'falling back to the Markdown fingerprint.',
    );
  }
  return fingerprintFromMarkdown(markdown);
}

function formatReport(result) {
  const stdout = sanitizeUntrustedMarkdown(result.stdout);
  const stderr = sanitizeUntrustedMarkdown(result.stderr);
  const parts = [];
  if (stdout) parts.push(stdout);
  if (stderr) parts.push(`**diagnose stderr**\n\n${stderr}`);
  else if (!stdout && result.status !== 0) {
    parts.push(`Diagnosis failed (exit ${result.status ?? 'unknown'}).`);
  }
  return parts.join('\n\n');
}

// ---------------------------------------------------------------------------
// Comment assembly
// ---------------------------------------------------------------------------

function relatedLinkLabel(item) {
  const title = String(item.title || '(untitled)').replace(/[\[\]]/g, '\\$&');
  return `#${item.number} ${title}`;
}

function formatRelatedSection(matches, owner, repo) {
  if (!matches.length) return '';
  const lines = matches.map((item) => {
    const url = `https://github.com/${owner}/${repo}/issues/${item.number}`;
    return `- [${relatedLinkLabel(item)}](${url}) (${normalizeState(item.state)})`;
  });
  return `### Possibly related reports\n\n${lines.join('\n')}`;
}

function buildComment(sections, relatedMatches, owner, repo) {
  const header = `${MARKER}\n### Automated log diagnosis\n\n`;
  const footer =
    '\n\n---\n' +
    '_This diagnosis was generated automatically by the LARP issue triage workflow and may be ' +
    'incomplete or wrong. If the report is missing data, attach the archive from ' +
    '`bin\\larp.exe zip-logs` (`larp-logs-*.zip`)._\n';
  const relatedText = formatRelatedSection(relatedMatches, owner, repo);
  const relatedPart = relatedText ? `\n\n${relatedText}` : '';

  let budget = MAX_COMMENT_CHARS - header.length - footer.length - relatedPart.length;
  let body = '';
  for (const section of sections) {
    const block = `**\`${displayName(section.name)}\`**\n\n${section.report}\n\n`;
    if (block.length <= budget) {
      body += block;
      budget -= block.length;
      continue;
    }
    if (budget > 200) {
      body += `${block.slice(0, Math.max(0, budget - 80)).trimEnd()}\n\n_… comment truncated …_\n\n`;
    }
    break;
  }

  const comment = `${header}${body.trimEnd()}${relatedPart}${footer}`;
  if (comment.length <= MAX_COMMENT_CHARS) return comment;

  const notice = '\n\n_… comment truncated …_';
  const room = Math.max(
    0,
    MAX_COMMENT_CHARS - header.length - footer.length - relatedPart.length - notice.length,
  );
  return `${header}${body.slice(0, room).trimEnd()}${notice}${relatedPart}${footer}`;
}

// ---------------------------------------------------------------------------
// prepare: find the issue, enforce the bot marker, download attachments
// ---------------------------------------------------------------------------

async function prepare() {
  const payload = loadEvent();
  const eventName = process.env.GITHUB_EVENT_NAME || payload.action || '';

  const issueNumber = Number(
    process.env.ISSUE_NUMBER || payload.issue?.number || payload.inputs?.issue_number || '',
  );
  if (!Number.isInteger(issueNumber) || issueNumber <= 0) {
    info('No issue number in the event payload; nothing to do.');
    setOutput('run', 'false');
    return;
  }

  const { owner, repo } = repoParts();

  let issue = payload.issue;
  if (!issue || issueNumber !== payload.issue?.number) {
    issue = await getIssue(owner, repo, issueNumber);
  }

  if (issue.pull_request) {
    info('Pull requests are not diagnosed by this workflow.');
    setOutput('run', 'false');
    return;
  }

  const actor = eventName === 'issue_comment' ? payload.comment?.user : issue.user;
  if (isBot(actor)) {
    info(`Skipping bot author ${actor?.login || '(unknown)'}.`);
    setOutput('run', 'false');
    return;
  }

  const comments = await listComments(owner, repo, issueNumber);
  const logins = expectedBotLogins();
  const marker = findBotMarker(comments, logins);
  if (marker) {
    info(`A diagnosis comment from ${marker.user?.login || 'the expected bot'} already exists; skipping.`);
    setOutput('run', 'false');
    return;
  }
  if (comments.some((comment) => (comment.body || '').includes(MARKER))) {
    info('Ignoring a diagnosis marker from a non-bot commenter.');
  }

  const text = issueTexts(payload, issue, comments, eventName);
  const urls = extractAttachmentUrls(text);
  if (!urls.length) {
    info('No downloadable log attachment links found; skipping.');
    setOutput('run', 'false');
    return;
  }

  const dir = workDir();
  const attachmentsDir = path.join(dir, 'attachments');
  await fsp.rm(dir, { recursive: true, force: true });
  await fsp.mkdir(attachmentsDir, { recursive: true });

  const downloaded = [];
  for (const [index, url] of urls.slice(0, MAX_ATTACHMENTS).entries()) {
    const file = path.join(attachmentsDir, attachmentFileName(url, index + 1));
    try {
      const bytes = await downloadAttachment(url, file);
      info(`Downloaded ${path.basename(file)} (${bytes} bytes).`);
      downloaded.push({ url, file, name: path.basename(file) });
    } catch (error) {
      info(`Could not download ${url}: ${error.message}`);
    }
  }

  if (!downloaded.length) {
    info('No attachment could be downloaded; skipping.');
    setOutput('run', 'false');
    return;
  }

  await fsp.writeFile(
    path.join(dir, 'plan.json'),
    JSON.stringify({ issue: issueNumber, event: eventName, attachments: downloaded }, null, 2),
    'utf8',
  );
  setOutput('run', 'true');
  setOutput('issue', String(issueNumber));
  info(`Prepared ${downloaded.length} attachment(s) for issue #${issueNumber}.`);
}

// ---------------------------------------------------------------------------
// analyze: run the parser and write a sanitized artifact
// ---------------------------------------------------------------------------

async function analyze() {
  const dir = workDir();
  const planPath = path.join(dir, 'plan.json');
  if (!fs.existsSync(planPath)) {
    info('No plan.json from the prepare step; nothing to diagnose.');
    setOutput('report', 'false');
    return;
  }

  const plan = JSON.parse(fs.readFileSync(planPath, 'utf8'));
  const issueNumber = Number(plan.issue);
  if (!Number.isInteger(issueNumber) || issueNumber <= 0) {
    info('Plan has no issue number; nothing to do.');
    setOutput('report', 'false');
    return;
  }

  const exe = process.env.LARP_EXE || path.join(process.env.GITHUB_WORKSPACE || '.', 'bin', 'larp.exe');
  if (!fs.existsSync(exe)) {
    info(`larp.exe was not built (${exe}); skipping diagnosis.`);
    setOutput('report', 'false');
    return;
  }
  if (!diagnoseAvailable(exe)) {
    info('`larp.exe diagnose` is not available in this build yet; skipping diagnosis.');
    setOutput('report', 'false');
    return;
  }

  const { owner, repo } = repoParts();
  const sections = [];
  const fingerprints = new Set();
  for (const attachment of plan.attachments || []) {
    if (!attachment.file || !fs.existsSync(attachment.file)) continue;
    const name = sanitizeInline(attachment.name || path.basename(attachment.file), 120);
    info(`Diagnosing ${name}…`);
    const result = runDiagnose(exe, attachment.file);
    if (result.status !== 0) {
      info(`diagnose exited ${result.status ?? 'without a status'} for ${name}`);
    }
    const report = formatReport(result);
    if (!report) {
      info(`No diagnosis output for ${name}; dropping it.`);
      continue;
    }
    let fingerprint = null;
    if (result.status === 0) {
      fingerprint = getFingerprint(exe, attachment.file, result.stdout);
      if (fingerprint) {
        fingerprints.add(fingerprint);
        info(`Crash fingerprint: ${fingerprint}`);
      } else {
        info(`No crash fingerprint for ${name}; skipping fingerprint dedup.`);
      }
    }
    sections.push({ name, report: truncateReport(report), fingerprint });
  }

  if (!sections.length) {
    info('No usable diagnosis output; not commenting.');
    setOutput('report', 'false');
    return;
  }

  let related = [];
  if (fingerprints.size) {
    try {
      related = await searchRelatedIssues(owner, repo, [...fingerprints], issueNumber);
      info(`Fingerprint search matched ${related.length} related issue(s).`);
    } catch (error) {
      info(`Fingerprint search failed (${error.message}); continuing without related reports.`);
    }
  }

  const report = {
    version: REPORT_VERSION,
    issue: issueNumber,
    event: plan.event || process.env.GITHUB_EVENT_NAME || '',
    generated_at: new Date().toISOString(),
    sections: sections.map((section) => ({
      name: section.name,
      report: section.report,
      fingerprint: section.fingerprint,
    })),
    related: related.map((item) => ({
      number: item.number,
      title: sanitizeInline(item.title || '(untitled)', 160),
      state: normalizeState(item.state),
    })),
  };

  const reportFile = path.join(dir, 'report.json');
  await fsp.writeFile(reportFile, JSON.stringify(report, null, 2), 'utf8');
  setOutput('report', 'true');
  setOutput('report_file', reportFile);
  info(
    `Wrote sanitized report (${sections.length} attachment(s), ` +
      `${report.related.length} related issue(s)) to ${reportFile}.`,
  );
}

// ---------------------------------------------------------------------------
// post: validate the artifact, re-check the bot marker, build the comment
// ---------------------------------------------------------------------------

function loadArtifactSections(value) {
  if (!value || typeof value !== 'object' || value.version !== REPORT_VERSION) return null;
  const sections = [];
  for (const section of Array.isArray(value.sections) ? value.sections.slice(0, MAX_ATTACHMENTS) : []) {
    if (!section || typeof section.name !== 'string' || typeof section.report !== 'string') continue;
    const name = sanitizeInline(section.name, 120);
    const report = truncateReport(sanitizeUntrustedMarkdown(section.report));
    if (!name || !report) continue;
    sections.push({ name, report });
  }
  return sections.length ? sections : null;
}

function loadArtifactRelated(value, currentIssue) {
  if (!Array.isArray(value)) return [];
  const related = [];
  const seen = new Set([currentIssue]);
  for (const item of value.slice(0, MAX_RELATED * 4)) {
    const number = Number(item?.number);
    if (!Number.isInteger(number) || number <= 0 || seen.has(number)) continue;
    seen.add(number);
    related.push({
      number,
      title: sanitizeInline(item.title || '(untitled)', 160),
      state: normalizeState(item.state),
    });
    if (related.length >= MAX_RELATED) break;
  }
  return related;
}

async function post() {
  const dir = reportDir();
  const reportPath = path.join(dir, 'report.json');
  if (!fs.existsSync(reportPath)) {
    info('No report artifact; nothing to post.');
    setOutput('post', 'false');
    return;
  }

  let artifact;
  try {
    const stats = fs.statSync(reportPath);
    if (stats.size > MAX_ARTIFACT_BYTES) {
      info(`Report artifact is too large (${stats.size} bytes); not posting.`);
      setOutput('post', 'false');
      return;
    }
    artifact = JSON.parse(fs.readFileSync(reportPath, 'utf8'));
  } catch (error) {
    info(`Could not read report artifact (${error.message}); not posting.`);
    setOutput('post', 'false');
    return;
  }

  const expectedIssue = Number(process.env.ISSUE_NUMBER || '');
  if (!Number.isInteger(expectedIssue) || expectedIssue <= 0) {
    info('No issue number for posting; nothing to do.');
    setOutput('post', 'false');
    return;
  }
  if (Number(artifact.issue) !== expectedIssue) {
    info('Report artifact does not belong to this issue; not posting.');
    setOutput('post', 'false');
    return;
  }

  const sections = loadArtifactSections(artifact);
  if (!sections) {
    info('Report artifact has no usable sections; not posting.');
    setOutput('post', 'false');
    return;
  }
  const related = loadArtifactRelated(artifact.related, expectedIssue);

  const { owner, repo } = repoParts();
  const comments = await listComments(owner, repo, expectedIssue);
  const marker = findBotMarker(comments, expectedBotLogins());
  if (marker) {
    info(`A diagnosis comment from ${marker.user?.login || 'the expected bot'} already exists; not posting again.`);
    setOutput('post', 'false');
    return;
  }

  const commentFile = path.join(dir, 'comment.md');
  await fsp.writeFile(commentFile, buildComment(sections, related, owner, repo), 'utf8');
  setOutput('post', 'true');
  setOutput('comment_file', commentFile);
  info(`Wrote diagnosis comment (${sections.length} attachment(s), ${related.length} related issue(s)).`);
}

// ---------------------------------------------------------------------------

async function main() {
  const mode = process.argv[2];
  if (mode === 'prepare') await prepare();
  else if (mode === 'analyze') await analyze();
  else if (mode === 'post') await post();
  else throw new Error(`unknown mode: ${mode || '(none)'}; expected prepare, analyze, or post`);
}

main().catch((error) => {
  warn(error?.stack || error?.message || String(error));
  const mode = process.argv[2];
  if (mode === 'prepare') setOutput('run', 'false');
  if (mode === 'analyze') setOutput('report', 'false');
  if (mode === 'post') setOutput('post', 'false');
});
