---
name: local-review-loop
description: Review a local CDK branch against its intended base and requirements, verify findings, and iterate before opening a pull request.
---

# Local CDK review loop

Use the contributor's intended target branch and a local commit containing the proposed change. Include the acceptance criteria, applicable Cashu NUTs, affected storage or FFI contracts, and relevant check results in the review context. Tell the contributor which uncommitted changes fall outside the snapshot.

1. Resolve the full base and head commit IDs. Create a clean detached worktree at the local head so the reviewer can inspect callers as well as the diff. Follow the contributor's worktree convention. Load the launcher and [review policy](../../../docs/code-review.md) from a trusted checkout.
2. With `umask 077`, create a temporary directory outside both checkouts. Save the requirements and evidence as `context.md`. Include only material suitable for the selected reviewer. Keep reports and review iterations local.
3. Choose Codex or Claude Code according to the contributor's preference. Run one review from the trusted skill directory, using a fresh output directory for each round.

```sh
python3 scripts/review_round.py \
  --reviewer "$reviewer" --repo "$review_checkout" \
  --base "$base_sha" --head "$head_sha" --round 1 \
  --context "$private/context.md" --output-dir "$private/round-1"
```

The launcher prepares a three-dot diff and the [reviewer prompt](references/reviewer-prompt.md). Use `--dry-run` to inspect the inputs. The offline launcher tests run with `python3 scripts/test_review_round.py`.

Read the private report, verify findings against the implementation, and apply scoped fixes in the contributor's checkout. Run checks for the affected behavior. For a follow-up, review the new local head and include the previous findings, their disposition and test evidence in the context. Stop when the current snapshot has no actionable findings or when a decision or validation gap needs the contributor's attention. Use up to five rounds by default.

Report the reviewed commits, changes, checks and remaining questions to the contributor. Remove temporary review worktrees and private artifacts once the contributor has the outcome. The contributor can then open a PR for independent review.
