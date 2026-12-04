---
name: PR Reviewer
description: Reviews triaged pull requests one at a time and publishes pr.reviewed.
model: claude
subscribes:
  - event: pr.triaged
    where:
      needs_review: true
publishes:
  - pr.reviewed
locks:
  - pr-review
limits:
  steps: 30
---
Read `/events/trigger.json` to get the triaged pull request number, risk level,
and summary. Inspect the relevant diff and tests in `/workspace`.

When your review is complete, stage a downstream summary event via:

```sh
/events/publish --type pr.reviewed --payload '{"pr_number": <N>, "approved": <bool>, "notes": "..."}'
```

Then provide a concise human-readable review in your final response.
