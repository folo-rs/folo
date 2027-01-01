# Upgrade tools, actions and skills

Upgrade the skill with GitHub CLI:

```text
gh skill update increment-versions
```

If an update cannot replace the installation, reinstall with
`gh skill install folo-rs/folo increment-versions --force`. If GitHub CLI is
unavailable, manually re-copy the complete `skills/increment-versions` directory
from `folo-rs/folo`.

## Pin and upgrade automation

Replace `ACTION_REVISION` in workflow examples with an immutable commit from a
tested published action release. Use the same commit for the root composite,
check, release and identity-probe workflows. A floating major reference can
resolve to different source on later invocations.

When upgrading automation, select the new action and tool pins together. Confirm
that the selected published application, promised native archives and API
compatibility checker are available. Exercise the action revision in read-only
checks on a representative consumer workspace before changing production
workflows.

Upgrade external tools and their required runtime together where applicable. For
example, update `cargo-check-external-types` and its rustdoc nightly as one
change.

## Preserve release evidence

- Regenerate stale local preparation, report and preview evidence instead of
  editing generated files by hand.
- Verify published packages and promised archives as well as source behavior.
  Source-only installation tests do not establish that a release artifact is
  available.
- For an incomplete publication, inspect the retained publication runs and use
  their original source, evidence and request before changing tools for a retry.
  Follow the [recovery guide](recovery.md) when the original attempt cannot be
  restored.
- Verify OIDC exchange and revocation with the identity probe when the caller or
  publishing environment changes. Confirm package-specific grants separately.

After verifying the selected installation and action revision, review and merge
the coordinated configuration and pin changes.
