# About this fork

> 2026-11-25: Restored the `thd` (fork default) and `master` (pure upstream mirror) branch split, gated
> `fork-release.yml` on CI, removed upstream-only release/store workflows, and fixed `sync-upstream.yml` to fast-forward
> `master` cleanly.

This is my build of [Seelen UI](https://github.com/eythaann/Seelen-UI) with fixes and features upstream doesn't have
yet, or doesn't want.

## Branches

- `master` mirrors upstream's `master` and carries nothing of mine. Branches meant for an upstream pull request start
  from here.
- `thd` is what I run: upstream plus my branches merged in, plus the fork-only changes below. It is the default branch.
- `feat/...` and `fix/...` hold one change each, based on `master`, so each can go upstream as its own pull request.

## Fork-only changes on `thd`

- The fork has its own updater signing key. Its public half replaces upstream's in `src/background/utils/updater.rs` and
  `src/background/utils/integrity/checksums.rs`, and the private half is in the repository secrets
  `TAURI_SIGNING_PRIVATE_KEY` and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`. A release build checks its own files against
  this key, so a build signed with upstream's key, or one without a key, won't start.
- The updater reads this fork's latest release instead of upstream's, so upstream releases never replace this build.
- Workflows on `thd` are trimmed to the three this fork uses:
  - `.github/workflows/ci.yml` runs JS/TS/Deno and Rust format, lint, type-check, and unit tests on PRs and on demand.
  - `.github/workflows/fork-release.yml` runs `ci.yml`, then builds the x64 NSIS installer on every non-doc/non-extras
    push to `thd` and publishes it as the latest release, versioned as upstream's version plus `-thd.<run number>`.
    Installed copies update from there.
  - `.github/workflows/sync-upstream.yml` fast-forwards `master` to `upstream/master` daily at 06:00 UTC (and on manual
    dispatch), then merges `master` into `thd` with `[skip ci]` so automated syncs don't trigger a new release every
    time. Deleted upstream workflows are kept removed automatically, and any real merge conflicts are tracked in a
    single `upstream-sync` GitHub Issue (auto-closed once `thd` catches up). It pushes with a write-enabled repository
    SSH deploy key stored in `UPSTREAM_SYNC_DEPLOY_KEY` because `GITHUB_TOKEN` cannot push upstream commits that modify
    `.github/workflows/*`.

## Extras

- `extras/notification-center/README.md` describes how Seelen restyles Windows 10's own notification center as a compact
  card under the top bar when notifications are left to Windows (`src/hook_dll/src/notification_center/` and
  `src/background/system_modules/native_notification_center/`).
- `extras/theme-glass-bars/` is the Seelen theme used with this fork, including the line-icon set for small icons.

## Taking in upstream changes

```bash
git fetch upstream
git switch master && git merge --ff-only upstream/master && git push origin master
git switch thd && git merge master && git push origin thd
```

The push to `thd` starts a new release.
