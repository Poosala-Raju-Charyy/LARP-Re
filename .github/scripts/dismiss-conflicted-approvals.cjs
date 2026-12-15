#!/usr/bin/env node
'use strict';

const GRAPHQL_URL = 'https://api.github.com/graphql';
const DISMISSAL_MESSAGE =
  'Dismissed automatically because GitHub reports this pull request has merge conflicts. Resolve the conflicts and request a fresh review.';
const OPEN_PULL_REQUESTS_QUERY = `
query OpenPullRequests($owner: String!, $name: String!, $cursor: String) {
  repository(owner: $owner, name: $name) {
    pullRequests(first: 100, states: [OPEN], after: $cursor) {
      nodes {
        number
        baseRefName
        mergeable
        isInMergeQueue
        approvedReviews: reviews(first: 1, states: [APPROVED]) {
          totalCount
        }
      }
      pageInfo {
        hasNextPage
        endCursor
      }
    }
  }
}`;

const PULL_REQUEST_QUERY = `
query PullRequestForReview($owner: String!, $name: String!, $number: Int!, $cursor: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      state
      baseRefName
      mergeable
      isInMergeQueue
      latestOpinionatedReviews(first: 100, after: $cursor) {
        nodes {
          id
          state
        }
        pageInfo {
          hasNextPage
          endCursor
        }
      }
    }
  }
}`;

function buildDismissMutation(approvals) {
  if (!Array.isArray(approvals) || approvals.length !== 1) {
    throw new Error('Exactly one review must be dismissed per mutation.');
  }

  const reviewVariables = approvals.map((_, index) => `$reviewId${index}: ID!`);
  const reviewFields = approvals.map((_, index) => `
  review${index}: dismissPullRequestReview(input: {
    pullRequestReviewId: $reviewId${index}
    message: $message
  }) {
    pullRequestReview {
      id
      state
    }
  }`).join('');

  return `
mutation DismissConflictedApprovals(${['$message: String!', ...reviewVariables].join(', ')}) {
  ${reviewFields}
}`;
}

async function graphql(query, variables, token, fetchImpl) {
  const response = await fetchImpl(GRAPHQL_URL, {
    method: 'POST',
    headers: {
      authorization: `Bearer ${token}`,
      'content-type': 'application/json',
      accept: 'application/vnd.github+json',
    },
    body: JSON.stringify({ query, variables }),
  });

  if (!response.ok) {
    throw new Error(`GitHub GraphQL request failed (HTTP ${response.status}).`);
  }
  const payload = await response.json();
  if (payload.errors?.length) {
    const messages = payload.errors.map((error) => error.message).join('; ');
    const error = new Error('GitHub GraphQL returned errors: ' + messages);
    error.graphqlErrors = payload.errors;
    error.graphqlData = payload.data;
    throw error;
  }
  return payload.data;
}

function isDismissalUnavailable(error) {
  return (error.graphqlErrors ?? []).some((graphqlError) => {
    const message = String(graphqlError.message ?? '');
    const type = graphqlError.type ?? graphqlError.extensions?.code;
    return type === 'FORBIDDEN'
      || type === 'UNAUTHORIZED'
      || /resource not accessible by integration|not permitted|permission/i.test(message);
  });
}

function countConfirmedDismissals(data, approvals) {
  return approvals.reduce((count, approval, index) => {
    const review = data?.['review' + index]?.pullRequestReview;
    return count + (review?.id === approval.id && review.state === 'DISMISSED' ? 1 : 0);
  }, 0);
}

async function getPullRequest(owner, repo, number, token, fetchImpl) {
  const latestOpinionatedReviews = [];
  let cursor = null;
  let pullRequest = null;

  do {
    const data = await graphql(
      PULL_REQUEST_QUERY,
      { owner, name: repo, number, cursor },
      token,
      fetchImpl,
    );
    pullRequest = data.repository?.pullRequest ?? null;
    if (!pullRequest) return null;

    // PR state, target branch, or queue membership may change while review pages are read.
    if (
      pullRequest.state !== 'OPEN'
      || pullRequest.baseRefName !== 'main'
      || pullRequest.mergeable !== 'CONFLICTING'
      || pullRequest.isInMergeQueue === true
    ) {
      return { ...pullRequest, latestOpinionatedReviews: { nodes: latestOpinionatedReviews } };
    }

    const connection = pullRequest.latestOpinionatedReviews;
    if (!connection) throw new Error(`GitHub did not return latest opinionated reviews for #${number}.`);
    latestOpinionatedReviews.push(...(connection.nodes ?? []));

    if (!connection.pageInfo?.hasNextPage) {
      cursor = null;
    } else {
      cursor = connection.pageInfo.endCursor;
      if (!cursor) throw new Error(`GitHub indicated another review page without an end cursor on #${number}.`);
    }
  } while (cursor);

  return { ...pullRequest, latestOpinionatedReviews: { nodes: latestOpinionatedReviews } };
}

async function run({ token, owner, repo, dryRun = false, fetchImpl = fetch, log = console.log }) {
  if (!token) throw new Error('GITHUB_TOKEN is required.');
  if (!owner || !repo) throw new Error('A GitHub owner and repository are required.');

  const conflicted = [];
  let cursor = null;

  do {
    const data = await graphql(
      OPEN_PULL_REQUESTS_QUERY,
      { owner, name: repo, cursor },
      token,
      fetchImpl,
    );
    const connection = data.repository?.pullRequests;
    if (!connection) throw new Error('GitHub did not return the open pull request connection.');

    for (const pullRequest of connection.nodes ?? []) {
      // A missing/null prefilter is not proof that there are no approvals; fetch
      // the PR in that case. Only main-targeted PRs are eligible for this workflow.
      if (
        pullRequest.baseRefName === 'main'
        && pullRequest.mergeable === 'CONFLICTING'
        && pullRequest.isInMergeQueue !== true
        && pullRequest.approvedReviews?.totalCount !== 0
      ) {
        conflicted.push(pullRequest.number);
      }
    }

    if (!connection.pageInfo?.hasNextPage) {
      cursor = null;
    } else {
      cursor = connection.pageInfo.endCursor;
      if (!cursor) throw new Error('GitHub indicated another page without an end cursor.');
    }
  } while (cursor);

  let dismissed = 0;
  let processed = 0;
  const failures = [];
  prLoop: for (const number of conflicted) {
    try {
      // Re-fetch before every individual mutation so conflict and review state
      // cannot silently change between a snapshot and the dismissal.
      const initial = await getPullRequest(owner, repo, number, token, fetchImpl);
      processed += 1;
      if (
        !initial
        || initial.state !== 'OPEN'
        || initial.baseRefName !== 'main'
        || initial.mergeable !== 'CONFLICTING'
        || initial.isInMergeQueue === true
      ) {
        log(`#${number}: skipped; PR is no longer an open conflict outside the merge queue.`);
        continue;
      }

      const approvals = (initial.latestOpinionatedReviews?.nodes ?? [])
        .filter((review) => review.state === 'APPROVED' && review.id);

      for (const approval of approvals) {
        const current = await getPullRequest(owner, repo, number, token, fetchImpl);
        if (
          !current
          || current.state !== 'OPEN'
          || current.baseRefName !== 'main'
          || current.mergeable !== 'CONFLICTING'
          || current.isInMergeQueue === true
        ) {
          log(`#${number}: stopped; PR is no longer an open conflict outside the merge queue.`);
          break;
        }

        const stillLatest = (current.latestOpinionatedReviews?.nodes ?? []).some(
          (review) => review.id === approval.id && review.state === 'APPROVED',
        );
        if (!stillLatest) {
          log(`#${number}: skipped review ${approval.id}; it is no longer the latest opinionated APPROVED review.`);
          continue;
        }

        if (dryRun) {
          log('#' + number + ': dry run; would dismiss review ' + approval.id + '.');
          continue;
        }

        const variables = { message: DISMISSAL_MESSAGE, reviewId0: approval.id };
        let data;
        try {
          data = await graphql(
            buildDismissMutation([approval]),
            variables,
            token,
            fetchImpl,
          );
        } catch (error) {
          if (!isDismissalUnavailable(error)) throw error;

          const confirmed = countConfirmedDismissals(error.graphqlData, [approval]);
          dismissed += confirmed;
          if (confirmed > 0) {
            log(`#${number}: GitHub confirmed one dismissal before refusing the next dismissal.`);
          }
          log(
            `#${number}: no-op; GitHub denied review dismissal. Verify the workflow token has pull-requests:write and repository rules/settings permit review dismissal.`,
          );
          break prLoop;
        }

        const review = data.review0?.pullRequestReview;
        if (!review || review.id !== approval.id || review.state !== 'DISMISSED') {
          throw new Error(`GitHub did not confirm dismissal of review ${approval.id} on #${number}.`);
        }

        dismissed += 1;
        log(`#${number}: dismissed one stale approval.`);
      }
    } catch (error) {
      failures.push({ number, error });
      log(`#${number}: failed while checking/dismissing reviews: ${error.message}`);
    }
  }

  const remaining = conflicted.length - processed;
  const summary = 'Finished: ' + processed + '/' + conflicted.length
    + ' conflicted PR(s) processed; ' + remaining + ' remaining; '
    + dismissed + ' approval(s) dismissed' + (dryRun ? ' (dry run).' : '.');
  log(summary);
  if (failures.length) {
    const details = failures.map(({ number, error }) => `#${number}: ${error.message}`).join('; ');
    throw new Error(`Failed to process conflicted PR(s): ${details}`);
  }
  return { conflicted: conflicted.length, dismissed };
}

if (require.main === module) {
  const [owner, repo] = (process.env.GITHUB_REPOSITORY ?? '').split('/');
  run({ token: process.env.GITHUB_TOKEN, owner, repo, dryRun: process.env.DRY_RUN === 'true' }).catch((error) => {
    console.error(error.message);
    process.exitCode = 1;
  });
}

module.exports = {
  DISMISSAL_MESSAGE,
  OPEN_PULL_REQUESTS_QUERY,
  PULL_REQUEST_QUERY,
  buildDismissMutation,
  graphql,
  run,
};
