#!/usr/bin/env bash
# Run in the repository containing the base and head commits.
set -euo pipefail

base=$1
head=$2
merges=$(git rev-list --merges "$base..$head")
if [[ -z "$merges" ]]; then
    exit 0
fi

printf 'PR history must be linear. Remove these merge commits and rebase onto upstream/main:\n%s\n' "$merges" >&2
exit 1
