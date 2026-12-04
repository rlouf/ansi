---
name: PR Triage
description: Classifies non-draft pull requests and emits a structured pr.triaged event.
model: claude
subscribes:
  - event: github.pull_request
    where:
      pull_request.draft: false
      action: [opened, synchronize]
output:
  event: pr.triaged
  schema:
    type: object
    properties:
      pr_number:
        type: integer
      risk:
        enum: [low, medium, high]
      needs_review:
        type: boolean
      summary:
        type: string
    required: [pr_number, risk, needs_review, summary]
    additionalProperties: false
---
Read the triggering pull request payload from `/events/trigger.json` and inspect
the repository context in `/workspace`.

Classify the pull request's risk (`low`, `medium`, or `high`) and decide whether
it needs a full code review (`needs_review`). Return only a JSON object matching
the declared output schema; ansi validates the object and publishes `pr.triaged`
automatically.
