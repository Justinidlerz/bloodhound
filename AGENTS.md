# Repository Agent Guidelines

## Changesets & Release Workflow

- For any change affecting a published package's code, types, exports, or runtime behavior (`@bloodhound-rs/core`, `@bloodhound-rs/manifest`, `@bloodhound-rs/playground`, `@bloodhound-rs/rollup-plugin`), add a Changeset file under `.changeset/<descriptive-name>.md` (or run `pnpm changeset`) in the same PR.
- Docs-only, example-only, or repo-tooling-only changes do not require a changeset.
- Use `patch` for bug fixes, `minor` for backward-compatible features or new exports, and `major` for breaking changes.
- `@bloodhound-rs/core` and its six platform packages (`@bloodhound-rs/core-*`) form a fixed version group in `.changeset/config.json`. `@bloodhound-rs/manifest`, `@bloodhound-rs/playground`, and `@bloodhound-rs/rollup-plugin` are versioned independently (`updateInternalDependencies` is set to `patch`).
- Do not hand-edit package versions or `CHANGELOG.md`; `.github/workflows/release.yml` publishes PR beta releases and `main` stable releases from Changesets.
- Before committing or opening a PR, verify the changeset and formatting:
  - `pnpm changeset:status`
  - `pnpm format:check` (Prettier checks `.changeset/` as well as source and docs)
  - `pnpm typecheck`
