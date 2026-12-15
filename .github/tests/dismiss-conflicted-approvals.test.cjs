'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { run, buildDismissMutation, graphql } = require('../scripts/dismiss-conflicted-approvals.cjs');

function fakeFetch({ pages, pullRequests, mutationErrors = null }) {
  const calls = [];
  const dismissed = [];
  let activeNumber;
  let activeSnapshot;
  const activeSnapshotIndexes = new Map();

  const fetchImpl = async (_url, options) => {
    const request = JSON.parse(options.body);
    calls.push(request);
    let data;

    if (request.query.includes('query OpenPullRequests')) {
      const cursor = request.variables.cursor ?? 'first';
      const connection = pages[cursor];
      data = {
        repository: {
          pullRequests: connection
            ? {
              ...connection,
              nodes: (connection.nodes ?? []).map((pullRequest) => ({
                ...pullRequest,
                baseRefName: pullRequest.baseRefName ?? 'main',
              })),
            }
            : null,
        },
      };
    } else if (request.query.includes('query PullRequestForReview')) {
      activeNumber = request.variables.number;
      const snapshots = pullRequests[activeNumber];
      const cursor = request.variables.cursor ?? null;
      const snapshotIndex = activeSnapshotIndexes.get(activeNumber) ?? 0;
      const snapshot = snapshots[Math.min(snapshotIndex, snapshots.length - 1)];
      activeSnapshotIndexes.set(activeNumber, snapshotIndex + 1);
      activeSnapshot = snapshot;
      const latestOpinionatedReviews = cursor
        ? snapshot?.reviewPages?.[cursor]
        : snapshot?.latestOpinionatedReviews;
      data = {
        repository: {
          pullRequest: snapshot
            ? {
              state: snapshot.state,
              baseRefName: snapshot.baseRefName ?? 'main',
              mergeable: snapshot.mergeable,
              isInMergeQueue: snapshot.isInMergeQueue ?? false,
              latestOpinionatedReviews,
            }
            : null,
        },
      };
    } else if (request.query.includes('mutation DismissConflictedApprovals')) {
      const mutationFailure = typeof mutationErrors === 'function'
        ? mutationErrors({ request, activeNumber, calls })
        : mutationErrors;
      if (mutationFailure) {
        return {
          ok: true,
          status: 200,
          json: async () => ({ data: mutationFailure.data ?? null, errors: mutationFailure.errors }),
        };
      }
      const reviewIds = Object.keys(request.variables)
        .filter((key) => /^reviewId\d+$/.test(key))
        .sort((a, b) => Number(a.slice(8)) - Number(b.slice(8)))
        .map((key) => request.variables[key]);

      reviewIds.forEach((reviewId, index) => {
        dismissed.push({ reviewId, message: request.variables.message });
        for (const snapshot of new Set([activeSnapshot, ...(pullRequests[activeNumber] ?? [])])) {
          const connections = [
            snapshot?.latestOpinionatedReviews,
            ...Object.values(snapshot?.reviewPages ?? {}),
          ];
          for (const connection of connections) {
            for (const review of connection?.nodes ?? []) {
              if (review.id === reviewId) review.state = 'DISMISSED';
            }
          }
        }
        data ??= {};
        data[`review${index}`] = {
          pullRequestReview: { id: reviewId, state: 'DISMISSED' },
        };
      });
    } else {
      throw new Error('Unexpected GraphQL operation in test.');
    }

    return {
      ok: true,
      status: 200,
      json: async () => ({ data }),
    };
  };

  return { fetchImpl, calls, dismissed };
}

function page(nodes, hasNextPage = false, endCursor = null) {
  return { nodes, pageInfo: { hasNextPage, endCursor } };
}

function pullRequest(mergeable, reviews = [], state = 'OPEN', nextReviews = null, options = {}) {
  const latestOpinionatedReviews = Object.prototype.hasOwnProperty.call(options, 'latestOpinionatedReviews')
    ? options.latestOpinionatedReviews
    : reviews.filter((review) => review.state !== 'COMMENTED');

  return {
    mergeable,
    state,
    baseRefName: options.baseRefName ?? 'main',
    isInMergeQueue: options.isInMergeQueue ?? false,
    latestOpinionatedReviews: latestOpinionatedReviews === null
      ? null
      : page(latestOpinionatedReviews, Boolean(nextReviews), nextReviews?.cursor ?? null),
    reviewPages: nextReviews ? { [nextReviews.cursor]: page(nextReviews.nodes) } : {},
  };
}

const approved = (id) => ({ id, state: 'APPROVED' });

test('builds dismissal mutations for exactly one review', () => {
  assert.throws(
    () => buildDismissMutation([approved('review-0'), approved('review-1')]),
    /Exactly one review must be dismissed per mutation/,
  );
});

test('checks HTTP status before attempting to parse an error response', async () => {
  const fetchImpl = async () => ({
    ok: false,
    status: 502,
    json: async () => {
      throw new Error('The non-2xx response body must not be parsed as JSON.');
    },
  });

  await assert.rejects(
    graphql('query Test { viewer { login } }', {}, 'test-token', fetchImpl),
    /HTTP 502/,
  );
});

test('dismisses only latest APPROVED reviews on a confirmed conflict', async () => {
  const mock = fakeFetch({
    pages: { first: page([{ number: 41, mergeable: 'CONFLICTING' }]) },
    pullRequests: {
      41: [pullRequest('CONFLICTING', [
        approved('review-approved'),
        { id: 'review-commented', state: 'COMMENTED' },
        { id: 'review-changes', state: 'CHANGES_REQUESTED' },
      ])],
    },
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: () => {},
  });

  assert.deepEqual(result, { conflicted: 1, dismissed: 1 });
  assert.deepEqual(mock.dismissed.map((entry) => entry.reviewId), ['review-approved']);
  assert.match(mock.dismissed[0].message, /merge conflicts/i);
});

test('does not inspect or dismiss approvals on MERGEABLE or UNKNOWN pull requests', async () => {
  const mock = fakeFetch({
    pages: {
      first: page([
        { number: 10, mergeable: 'MERGEABLE' },
        { number: 11, mergeable: 'UNKNOWN' },
      ]),
    },
    pullRequests: {},
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: () => {},
  });

  assert.deepEqual(result, { conflicted: 0, dismissed: 0 });
  assert.equal(mock.calls.length, 1);
  assert.deepEqual(mock.dismissed, []);
});

test('skips conflicts with no approvals and pull requests already in the merge queue', async () => {
  const mock = fakeFetch({
    pages: {
      first: page([
        {
          number: 12,
          mergeable: 'CONFLICTING',
          isInMergeQueue: false,
          approvedReviews: { totalCount: 0 },
        },
        {
          number: 13,
          mergeable: 'CONFLICTING',
          isInMergeQueue: true,
          approvedReviews: { totalCount: 1 },
        },
      ]),
    },
    pullRequests: {},
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: () => {},
  });

  assert.deepEqual(result, { conflicted: 0, dismissed: 0 });
  assert.equal(mock.calls.length, 1);
  assert.deepEqual(mock.dismissed, []);
});

test('does not skip conflicts when the approved-review prefilter is missing or null', async () => {
  const mock = fakeFetch({
    pages: {
      first: page([
        {
          number: 14,
          mergeable: 'CONFLICTING',
          isInMergeQueue: false,
          approvedReviews: null,
        },
        {
          number: 15,
          mergeable: 'CONFLICTING',
          isInMergeQueue: false,
        },
      ]),
    },
    pullRequests: {
      14: [pullRequest('CONFLICTING', [approved('review-14')])],
      15: [pullRequest('CONFLICTING', [approved('review-15')])],
    },
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: () => {},
  });

  assert.deepEqual(result, { conflicted: 2, dismissed: 2 });
  assert.deepEqual(mock.dismissed.map(({ reviewId }) => reviewId), ['review-14', 'review-15']);
});

test('skips a conflict that resolved before the review state is re-checked', async () => {
  const mock = fakeFetch({
    pages: { first: page([{ number: 42, mergeable: 'CONFLICTING' }]) },
    pullRequests: {
      42: [pullRequest('MERGEABLE', [approved('review-old')])],
    },
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: () => {},
  });

  assert.deepEqual(result, { conflicted: 1, dismissed: 0 });
  assert.deepEqual(mock.dismissed, []);
});

test('does nothing when a conflicted pull request has no current approvals', async () => {
  const mock = fakeFetch({
    pages: { first: page([{ number: 43, mergeable: 'CONFLICTING' }]) },
    pullRequests: {
      43: [pullRequest('CONFLICTING', [])],
    },
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: () => {},
  });

  assert.deepEqual(result, { conflicted: 1, dismissed: 0 });
  assert.deepEqual(mock.dismissed, []);
});

test('paginates the open pull request list', async () => {
  const mock = fakeFetch({
    pages: {
      first: page([{ number: 44, mergeable: 'MERGEABLE' }], true, 'cursor-2'),
      'cursor-2': page([{ number: 45, mergeable: 'UNKNOWN' }]),
    },
    pullRequests: {},
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: () => {},
  });

  assert.deepEqual(result, { conflicted: 0, dismissed: 0 });
  assert.equal(mock.calls.length, 2);
  assert.equal(mock.calls[1].variables.cursor, 'cursor-2');
});

test('paginates latest reviews and dismisses an approval beyond the first page', async () => {
  const firstPage = Array.from({ length: 100 }, (_, index) => ({
    id: `review-changes-requested-${index}`,
    state: 'CHANGES_REQUESTED',
  }));
  const mock = fakeFetch({
    pages: { first: page([{ number: 47, mergeable: 'CONFLICTING' }]) },
    pullRequests: {
      47: [pullRequest('CONFLICTING', firstPage, 'OPEN', {
        cursor: 'reviews-page-2',
        nodes: [approved('review-100')],
      })],
    },
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: () => {},
  });

  assert.deepEqual(result, { conflicted: 1, dismissed: 1 });
  assert.deepEqual(mock.dismissed.map((entry) => entry.reviewId), ['review-100']);
  const reviewQueries = mock.calls.filter((call) => call.query.includes('query PullRequestForReview'));
  assert.equal(reviewQueries.length, 4);
  assert.equal(reviewQueries[1].variables.cursor, 'reviews-page-2');
  assert.equal(reviewQueries[2].variables.cursor, null);
  assert.equal(reviewQueries[3].variables.cursor, 'reviews-page-2');
});

test('logs a no-op when GitHub disables review dismissal', async () => {
  const logs = [];
  const mock = fakeFetch({
    pages: { first: page([{ number: 48, mergeable: 'CONFLICTING' }]) },
    pullRequests: {
      48: [pullRequest('CONFLICTING', [approved('review-approved')])],
    },
    mutationErrors: {
      errors: [{
        type: 'FORBIDDEN',
        message: 'Resource not accessible by integration',
      }],
    },
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: (message) => logs.push(message),
  });

  assert.deepEqual(result, { conflicted: 1, dismissed: 0 });
  assert.deepEqual(mock.dismissed, []);
  assert.ok(logs.some((message) => /no-op/i.test(message)));
  assert.ok(logs.some((message) => /pull-requests:write/i.test(message)));
});

test('does not swallow unrelated GraphQL errors during dismissal', async () => {
  const mock = fakeFetch({
    pages: { first: page([{ number: 49, mergeable: 'CONFLICTING' }]) },
    pullRequests: {
      49: [pullRequest('CONFLICTING', [approved('review-approved')])],
    },
    mutationErrors: {
      errors: [{
        type: 'RATE_LIMITED',
        message: 'API rate limit exceeded.',
      }],
    },
  });

  await assert.rejects(
    run({
      token: 'test-token',
      owner: 'larpcity',
      repo: 'larp',
      fetchImpl: mock.fetchImpl,
      log: () => {},
    }),
    /Failed to process conflicted PR\(s\): #49: GitHub GraphQL returned errors: API rate limit exceeded/,
  );
});

test('fails closed when the write token is missing', async () => {
  await assert.rejects(
    run({ owner: 'larpcity', repo: 'larp', fetchImpl: async () => assert.fail('must not call API') }),
    /GITHUB_TOKEN is required/,
  );
});

test('stops review pagination when a conflict resolves between pages', async () => {
  const firstPage = Array.from({ length: 100 }, (_, index) => ({
    id: `review-changes-requested-${index}`,
    state: 'CHANGES_REQUESTED',
  }));
  const mock = fakeFetch({
    pages: { first: page([{ number: 50, mergeable: 'CONFLICTING' }]) },
    pullRequests: {
      50: [
        pullRequest('CONFLICTING', firstPage, 'OPEN', {
          cursor: 'reviews-page-2',
          nodes: [approved('review-after-conflict-resolves')],
        }),
        pullRequest('MERGEABLE', [approved('review-after-conflict-resolves')]),
      ],
    },
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: () => {},
  });

  assert.deepEqual(result, { conflicted: 1, dismissed: 0 });
  assert.deepEqual(mock.dismissed, []);
  const reviewQueries = mock.calls.filter((call) => call.query.includes('query PullRequestForReview'));
  assert.equal(reviewQueries.length, 2);
  assert.equal(reviewQueries[1].variables.cursor, 'reviews-page-2');
});

test('re-checks mergeability before each individual dismissal and stops when the conflict resolves', async () => {
  const approvals = [approved('review-0'), approved('review-1')];
  const mock = fakeFetch({
    pages: { first: page([{ number: 46, mergeable: 'CONFLICTING' }]) },
    pullRequests: {
      46: [
        pullRequest('CONFLICTING', approvals),
        pullRequest('CONFLICTING', approvals),
        pullRequest('MERGEABLE', [approved('review-1')]),
      ],
    },
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: () => {},
  });

  assert.deepEqual(result, { conflicted: 1, dismissed: 1 });
  assert.deepEqual(mock.dismissed.map(({ reviewId }) => reviewId), ['review-0']);
  const reviewQueries = mock.calls.filter((call) => call.query.includes('query PullRequestForReview'));
  assert.equal(reviewQueries.length, 3);
  const mutations = mock.calls.filter((call) => call.query.includes('mutation DismissConflictedApprovals'));
  assert.equal(mutations.length, 1);
  assert.deepEqual(
    Object.keys(mutations[0].variables).filter((key) => /^reviewId\d+$/.test(key)),
    ['reviewId0'],
  );
});

test('keeps an active approval when a later COMMENTED review is posted', async () => {
  const mock = fakeFetch({
    pages: {
      first: page([{
        number: 47,
        mergeable: 'CONFLICTING',
        isInMergeQueue: false,
        approvedReviews: { totalCount: 1 },
      }]),
    },
    pullRequests: {
      47: [
        pullRequest('CONFLICTING', [approved('active-approval')]),
        pullRequest('CONFLICTING', [{ id: 'later-comment', state: 'COMMENTED' }], 'OPEN', null, {
          latestOpinionatedReviews: [approved('active-approval')],
        }),
      ],
    },
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: () => {},
  });

  assert.deepEqual(result, { conflicted: 1, dismissed: 1 });
  assert.deepEqual(mock.dismissed.map(({ reviewId }) => reviewId), ['active-approval']);
});

test('does not dismiss an approval replaced by a newer CHANGES_REQUESTED review', async () => {
  const mock = fakeFetch({
    pages: {
      first: page([{
        number: 48,
        mergeable: 'CONFLICTING',
        isInMergeQueue: false,
        approvedReviews: { totalCount: 1 },
      }]),
    },
    pullRequests: {
      48: [
        pullRequest('CONFLICTING', [approved('old-approval')]),
        pullRequest('CONFLICTING', [{ id: 'new-changes-requested', state: 'CHANGES_REQUESTED' }], 'OPEN', null, {
          latestOpinionatedReviews: [{ id: 'new-changes-requested', state: 'CHANGES_REQUESTED' }],
        }),
      ],
    },
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: () => {},
  });

  assert.deepEqual(result, { conflicted: 1, dismissed: 0 });
  assert.deepEqual(mock.dismissed, []);
});

test('continues after an UNPROCESSABLE dismissal race and preserves the failure', async () => {
  let mutationAttempt = 0;
  const mock = fakeFetch({
    pages: {
      first: page([
        { number: 72, mergeable: 'CONFLICTING', isInMergeQueue: false, approvedReviews: { totalCount: 1 } },
        { number: 73, mergeable: 'CONFLICTING', isInMergeQueue: false, approvedReviews: { totalCount: 1 } },
      ]),
    },
    pullRequests: {
      72: [pullRequest('CONFLICTING', [approved('review-72')])],
      73: [pullRequest('CONFLICTING', [approved('review-73')])],
    },
    mutationErrors: () => {
      mutationAttempt += 1;
      return mutationAttempt === 1
        ? {
          errors: [{
            type: 'UNPROCESSABLE',
            message: 'Could not dismiss pull request review',
          }],
        }
        : null;
    },
  });

  await assert.rejects(
    run({
      token: 'test-token',
      owner: 'larpcity',
      repo: 'larp',
      fetchImpl: mock.fetchImpl,
      log: () => {},
    }),
    /Failed to process conflicted PR\(s\): #72: GitHub GraphQL returned errors/,
  );

  assert.equal(mutationAttempt, 2);
  assert.deepEqual(mock.dismissed.map(({ reviewId }) => reviewId), ['review-73']);
});

test('continues processing other conflicted PRs after one PR review query fails', async () => {
  const mock = fakeFetch({
    pages: {
      first: page([
        {
          number: 70,
          mergeable: 'CONFLICTING',
          isInMergeQueue: false,
          approvedReviews: { totalCount: 1 },
        },
        {
          number: 71,
          mergeable: 'CONFLICTING',
          isInMergeQueue: false,
          approvedReviews: { totalCount: 1 },
        },
      ]),
    },
    pullRequests: {
      70: [
        pullRequest('CONFLICTING', [], 'OPEN', null, {
          latestOpinionatedReviews: null,
        }),
      ],
      71: [pullRequest('CONFLICTING', [approved('review-71')])],
    },
  });

  await assert.rejects(
    run({
      token: 'test-token',
      owner: 'larpcity',
      repo: 'larp',
      fetchImpl: mock.fetchImpl,
      log: () => {},
    }),
    /Failed to process conflicted PR\(s\): #70: GitHub did not return latest opinionated reviews for #70/,
  );

  assert.deepEqual(mock.dismissed.map(({ reviewId }) => reviewId), ['review-71']);
});


test('fails closed when the open-PR page has no cursor for a requested next page', async () => {
  const mock = fakeFetch({
    pages: {
      first: page([{ number: 80, mergeable: 'MERGEABLE' }], true, null),
    },
    pullRequests: {},
  });

  await assert.rejects(
    run({
      token: 'test-token',
      owner: 'larpcity',
      repo: 'larp',
      fetchImpl: mock.fetchImpl,
      log: () => {},
    }),
    /GitHub indicated another page without an end cursor/,
  );
  assert.deepEqual(mock.dismissed, []);
});

test('fails closed when latest-review pagination has no cursor for a requested next page', async () => {
  const mock = fakeFetch({
    pages: { first: page([{ number: 81, mergeable: 'CONFLICTING' }]) },
    pullRequests: {
      81: [pullRequest('CONFLICTING', [], 'OPEN', { cursor: null, nodes: [approved('review-81')] })],
    },
  });

  await assert.rejects(
    run({
      token: 'test-token',
      owner: 'larpcity',
      repo: 'larp',
      fetchImpl: mock.fetchImpl,
      log: () => {},
    }),
    /GitHub indicated another review page without an end cursor on #81/,
  );
  assert.deepEqual(mock.dismissed, []);
});

test('does not dismiss an approval when the PR closes before the mutation', async () => {
  const mock = fakeFetch({
    pages: { first: page([{ number: 82, mergeable: 'CONFLICTING' }]) },
    pullRequests: {
      82: [
        pullRequest('CONFLICTING', [approved('review-82')]),
        pullRequest('CONFLICTING', [approved('review-82')], 'CLOSED'),
      ],
    },
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: () => {},
  });

  assert.deepEqual(result, { conflicted: 1, dismissed: 0 });
  assert.deepEqual(mock.dismissed, []);
});

test('does not dismiss an approval when the PR is merged before the mutation', async () => {
  const mock = fakeFetch({
    pages: { first: page([{ number: 83, mergeable: 'CONFLICTING' }]) },
    pullRequests: {
      83: [
        pullRequest('CONFLICTING', [approved('review-83')]),
        pullRequest('CONFLICTING', [approved('review-83')], 'MERGED'),
      ],
    },
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: () => {},
  });

  assert.deepEqual(result, { conflicted: 1, dismissed: 0 });
  assert.deepEqual(mock.dismissed, []);
});

test('does not dismiss an approval when the PR enters the merge queue before the mutation', async () => {
  const mock = fakeFetch({
    pages: { first: page([{ number: 84, mergeable: 'CONFLICTING' }]) },
    pullRequests: {
      84: [
        pullRequest('CONFLICTING', [approved('review-84')]),
        pullRequest('CONFLICTING', [approved('review-84')], 'OPEN', null, { isInMergeQueue: true }),
      ],
    },
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: () => {},
  });

  assert.deepEqual(result, { conflicted: 1, dismissed: 0 });
  assert.deepEqual(mock.dismissed, []);
});

test('does not inspect or dismiss conflicts targeting non-main branches', async () => {
  const mock = fakeFetch({
    pages: {
      first: page([{
        number: 85,
        baseRefName: 'release/1.3',
        mergeable: 'CONFLICTING',
        isInMergeQueue: false,
        approvedReviews: { totalCount: 1 },
      }]),
    },
    pullRequests: {
      85: [pullRequest('CONFLICTING', [approved('review-85')], 'OPEN', null, { baseRefName: 'release/1.3' })],
    },
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: () => {},
  });

  assert.deepEqual(result, { conflicted: 0, dismissed: 0 });
  assert.equal(mock.calls.length, 1);
  assert.deepEqual(mock.dismissed, []);
});

test('stops review pagination if the PR is retargeted away from main between detail pages', async () => {
  const firstPage = Array.from({ length: 100 }, (_, index) => ({
    id: 'review-changes-requested-' + index,
    state: 'CHANGES_REQUESTED',
  }));
  const mock = fakeFetch({
    pages: {
      first: page([{
        number: 86,
        baseRefName: 'main',
        mergeable: 'CONFLICTING',
        isInMergeQueue: false,
        approvedReviews: { totalCount: 1 },
      }]),
    },
    pullRequests: {
      86: [
        pullRequest('CONFLICTING', firstPage, 'OPEN', {
          cursor: 'review-page-2',
          nodes: [approved('review-86')],
        }, { baseRefName: 'main' }),
        pullRequest('CONFLICTING', [approved('review-86')], 'OPEN', null, { baseRefName: 'release/1.3' }),
      ],
    },
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: () => {},
  });

  assert.deepEqual(result, { conflicted: 1, dismissed: 0 });
  assert.deepEqual(mock.dismissed, []);
  const reviewQueries = mock.calls.filter((call) => call.query.includes('query PullRequestForReview'));
  assert.equal(reviewQueries.length, 2);
  assert.equal(reviewQueries[1].variables.cursor, 'review-page-2');
});

test('does not dismiss if the PR is retargeted away from main before the final re-check', async () => {
  const mock = fakeFetch({
    pages: {
      first: page([{
        number: 87,
        baseRefName: 'main',
        mergeable: 'CONFLICTING',
        isInMergeQueue: false,
        approvedReviews: { totalCount: 1 },
      }]),
    },
    pullRequests: {
      87: [
        pullRequest('CONFLICTING', [approved('review-87')], 'OPEN', null, { baseRefName: 'main' }),
        pullRequest('CONFLICTING', [approved('review-87')], 'OPEN', null, { baseRefName: 'release/1.3' }),
      ],
    },
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: () => {},
  });

  assert.deepEqual(result, { conflicted: 1, dismissed: 0 });
  assert.deepEqual(mock.dismissed, []);
});

test('dry run reports eligible approvals without issuing mutation requests', async () => {
  const logs = [];
  const mock = fakeFetch({
    pages: {
      first: page([{
        number: 88,
        baseRefName: 'main',
        mergeable: 'CONFLICTING',
        isInMergeQueue: false,
        approvedReviews: { totalCount: 1 },
      }]),
    },
    pullRequests: {
      88: [pullRequest('CONFLICTING', [approved('review-88')])],
    },
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    dryRun: true,
    fetchImpl: mock.fetchImpl,
    log: (message) => logs.push(message),
  });

  assert.deepEqual(result, { conflicted: 1, dismissed: 0 });
  assert.deepEqual(mock.dismissed, []);
  assert.equal(mock.calls.filter((call) => call.query.includes('mutation DismissConflictedApprovals')).length, 0);
  assert.ok(logs.some((message) => /dry run; would dismiss review review-88/.test(message)));
  assert.ok(logs.some((message) => message.includes('1/1 conflicted PR(s) processed; 0 remaining')));
});

test('reports processed and remaining PR counts when dismissal is denied mid-sweep', async () => {
  const logs = [];
  const mock = fakeFetch({
    pages: {
      first: page([
        { number: 89, baseRefName: 'main', mergeable: 'CONFLICTING', approvedReviews: { totalCount: 1 } },
        { number: 90, baseRefName: 'main', mergeable: 'CONFLICTING', approvedReviews: { totalCount: 1 } },
      ]),
    },
    pullRequests: {
      89: [pullRequest('CONFLICTING', [approved('review-89')])],
      90: [pullRequest('CONFLICTING', [approved('review-90')])],
    },
    mutationErrors: {
      errors: [{
        type: 'FORBIDDEN',
        message: 'Resource not accessible by integration',
      }],
    },
  });

  const result = await run({
    token: 'test-token',
    owner: 'larpcity',
    repo: 'larp',
    fetchImpl: mock.fetchImpl,
    log: (message) => logs.push(message),
  });

  assert.deepEqual(result, { conflicted: 2, dismissed: 0 });
  assert.deepEqual(mock.dismissed, []);
  assert.equal(mock.calls.filter((call) => call.query.includes('mutation DismissConflictedApprovals')).length, 1);
  const summaries = logs.filter((message) => message.startsWith('Finished:'));
  assert.deepEqual(summaries, [
    'Finished: 1/2 conflicted PR(s) processed; 1 remaining; 0 approval(s) dismissed.',
  ]);
});

test('manual workflow dispatch defaults to a non-mutating dry run', () => {
  const workflow = fs.readFileSync(path.join(__dirname, '../workflows/dismiss-conflicted-approvals.yml'), 'utf8');
  assert.match(workflow, /workflow_dispatch:\s+inputs:\s+dry_run:\s+description:[^\r\n]+\s+required: false\s+default: true\s+type: boolean/);
  assert.match(workflow, /DRY_RUN:\s+\$\{\{\s*github\.event_name\s*==\s*'workflow_dispatch'\s*&&\s*inputs\.dry_run\s*\|\|\s*'false'\s*\}\}/);
});
