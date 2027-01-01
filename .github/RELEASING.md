# HomePod SoundBridge release administration

The Windows CI workflow runs on branch pushes and pull requests. It builds with the locked Cargo dependencies and pinned Rust and action versions, runs formatting, Clippy and tests, and uploads the Windows x64 ZIP and SHA-256 as an Actions artifact. The hosted runner skips tests that require a native desktop/audio endpoint. Run the full wrapper from a logged-in Windows machine before releasing a tray or audio change.

Set up the repository once:

1. Enable Actions and apply branch protection to the default branch. Require the Windows x64 CI check and review changes to the release workflow.
2. Protect version tags matching `v*` against movement and deletion. Restrict their creation to authorized maintainers.
3. Create the `soundbridge-release` environment and restrict deployments to the default branch without required reviewers so releases publish automatically. Set the repository Actions variable `SOUNDBRIDGE_RELEASE_ENABLED` to `true` once the deployment branch policy is in place.

For a release, put the matching version in the Cargo manifest and lockfile. After CI passes on the intended default-branch head, create the matching remote `vMAJOR.MINOR.PATCH` tag at that commit. Dispatch **Publish HomePod SoundBridge Release** on the default branch with that tag. Supply optional release highlights in the `notes` dispatch input to place them above the GitHub-generated changelog. The build job verifies that it resolves to the dispatched commit and matches the Cargo version. Once the build job succeeds, the publishing job runs automatically through the release environment without manual approval, checks the tag and checksum again, and publishes the ZIP and checksum to GitHub Releases. GitHub hosts the source history and generates the usual source download links.

The ZIP (`HomePod-SoundBridge-windows-x64.zip`) contains exactly `HomePodSoundBridge.exe`, `README.md`, `README.zh-CN.md`, `LICENSE`, `THIRD-PARTY-NOTICES.md`, and generated Cargo dependency notices (`DEPENDENCY-LICENSES.txt`). The publisher attaches only the ZIP and `.sha256` checksum. Keep local agent skills, diagnostic evidence, credentials and verification notes outside source and release artifacts. Signing and hosted workflow verification are separate from local packaging.
