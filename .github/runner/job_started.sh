#!/bin/bash
# SPDX-License-Identifier: LGPL-2.1-only
# Copyright The dnglab Authors

# Job-started hook of the self-hosted runner with the label `testdata-avail`.
#
# The repository is public. A pull request from a fork that changes a workflow
# to `runs-on: testdata-avail` would run its code on this machine, next to the
# rawdb cache and the caches of later runs that get the RAWDB_API_KEY secret.
# So the runner takes only the jobs of ci-rawdb.yaml from main, which runs
# fork code only after a maintainer approved it. Every other job fails before
# its first step.
#
# The runner doesn't read this file from the checkout, this copy documents the
# installed one. To install it on the runner host:
#
#   install -o root -g root -m 755 job_started.sh /opt/actions-runner-hooks/
#   echo ACTIONS_RUNNER_HOOK_JOB_STARTED=/opt/actions-runner-hooks/job_started.sh \
#     >> <runner directory>/.env
#
# then restart the runner service. The script must be outside the runner
# directory and not writable by the runner user.

allowed_ref="dnglab/dnglab/.github/workflows/ci-rawdb.yaml@refs/heads/main"
allowed_event="pull_request_target"

echo "Workflow: ${GITHUB_WORKFLOW_REF:-unset}, event: ${GITHUB_EVENT_NAME:-unset}"
if [[ ${GITHUB_WORKFLOW_REF:-} != "$allowed_ref" || ${GITHUB_EVENT_NAME:-} != "$allowed_event" ]]; then
    echo "This runner only runs $allowed_ref on $allowed_event" >&2
    exit 1
fi
