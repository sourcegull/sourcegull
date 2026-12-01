# Contributing to Sourcegull

Bug reports and pull requests are welcome. For a bug, include steps to reproduce it, what
you expected and what happened. For setup, commands and project conventions, see the
[development guide](docs/development.md).

## Preparing a pull request

Keep each PR focused on one reviewable change. Describe the problem, the intended behavior
and how a reviewer can verify it. Link the issue or design decision when one exists. If an
agent helped, the author is responsible for reading the full diff, explaining the choices
and verifying the evidence in the PR.

## Reporting test runs

Every PR needs a test report. Run `scripts/dev check` before submitting. For Rust behavior
changes, run `scripts/dev test`. For browser flows, run the relevant browser checks with
`scripts/dev e2e`. The [test guide](docs/development.md#tests) covers specialized suites.

For each check, give the exact command (including filters), where it ran and the observed
result. Include pass, fail and skip counts when the runner reports them. For a failure, name
the failing test or step and include the relevant error or a link to the log. List applicable
checks you skipped or couldn't finish and explain why. After a fix, rerun affected checks
and update the report so reviewers can tell which results apply to the current diff.

## Changing tests

When a test fails, establish the expected behavior first. If the test describes the intended
behavior, fix the implementation. Never weaken an assertion, skip or delete a case, or
regenerate fixtures or snapshots just to make a failing implementation pass.

If you change an existing test, identify the affected cases in the PR. Explain what they
checked before, what they check now and why the change is justified. For example, cite the
requirement that changed, or show how a timing-dependent test could fail for correct code.
If you remove coverage, say what still catches the regression or why that behavior no longer
applies. For a bug fix, show the regression test failing before the fix and passing after it
when practical.

## Reviewing UI changes

Attach screenshots from the running UI to the PR and label each with the page and state
shown. Include before and after views when changing an existing screen. Give the reviewer
the route, any required setup, the actions to take and what they should see. Use the
[browser setup](docs/development.md#seeing-a-ui-change) to open the change locally.

Before merge, a human must open the running UI, exercise the changed flow and confirm
the result in a PR comment or review. Leave that review pending until the person who
performed it records what they checked. If subsequent edits change the flow or appearance,
refresh the screenshots and have the affected part checked again.
