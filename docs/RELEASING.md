# Releasing turaes

All crates share one version, set in the root `Cargo.toml`. A published version
can be yanked but never replaced or deleted.

The next release and its date are in [RELEASE-PLAN.md](RELEASE-PLAN.md).

## Once

1. Sign in to [crates.io](https://crates.io) with GitHub and verify your email
   address.
2. Create an API token with the scopes `publish-new` and `publish-update`, and
   run `cargo login`.

## Every release

1. Set the version in the root `Cargo.toml`, in `[workspace.package]` and on the
   four `turaes-*` lines in `[workspace.dependencies]`. Run `cargo check` to
   update `Cargo.lock`.
2. In `CHANGELOG.md`, rename "Unreleased" to the version and date, and start a
   new empty "Unreleased".
3. Run `make verify` and `make package-check`, then merge the pull request.
4. From an up-to-date `main` with no local changes, publish the crates. Cargo
   puts them in the right order:

   ```bash
   CARGO_TARGET_DIR="$(mktemp -d)" cargo publish --workspace --locked
   ```

   The fresh target directory matters: cargo would otherwise check against the
   crates it packaged last time under the same version.

   crates.io limits how many new crates one account can publish at once. If the
   first release stops halfway, wait and publish the rest with
   `cargo publish --locked -p <crate>`.
5. Tag the same commit. CI builds the Linux binary and creates the GitHub
   release:

   ```bash
   git tag v0.2.0 && git push origin v0.2.0
   ```

6. Set `turaes_release_tag` and `turaes_release_sha256` in
   `deploy/ansible/playbooks/group_vars/all/config.yml`. The checksum is attached
   to the release.
